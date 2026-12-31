//! foliod: Folio 服务端二进制（P6）。
//!
//! 同时启动：WebDAV（`listen_addr`）、Admin API（`admin_addr`，仅回环）、同步 API
//! （`sync_addr`）、Prometheus（`metrics_addr`）、后台维护任务（GC / 过期清理 / 指标）。

mod admin;
mod authz;
mod directory;
#[cfg(feature = "ldap")]
mod directory_ldap;
mod maintenance;
mod sync_http;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use dav_server::DavHandler;
use folio_domain::{AuthMode, BlockStore, Config, FolioError, MetadataStore};
use folio_protocol::{
    AuthProvider, Credentials, DirectoryBackend, FolioFs, LdapAuth, SessionAuth, SqliteLockSystem,
    SyncService, TokenAuth,
};
use folio_store::{FsBlockStore, SqliteMetadataStore};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use metrics_exporter_prometheus::PrometheusBuilder;
use tokio::net::TcpListener;

/// 认证器句柄（None = 不启用认证）。
type Auth = Option<Arc<dyn AuthProvider>>;

use admin::AdminState;
use authz::Authz;
use maintenance::MaintenanceConfig;
use sync_http::SyncHttp;

fn init_tracing() {
    let _ = tracing_subscriber::fmt().with_target(false).try_init();
}

fn load_config() -> Result<Config, FolioError> {
    match std::env::var("FOLIO_CONFIG") {
        Ok(path) => Config::load(path),
        Err(_) => Config::from_env(),
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn env_bool(key: &str, default: bool) -> bool {
    std::env::var(key)
        .map(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(default)
}

fn load_server_config(
    cert: &str,
    key: &str,
) -> anyhow::Result<std::sync::Arc<rustls::ServerConfig>> {
    use std::io::BufReader;
    let certs = rustls_pemfile::certs(&mut BufReader::new(std::fs::File::open(cert)?))
        .collect::<Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(std::fs::File::open(key)?))?
        .ok_or_else(|| anyhow::anyhow!("no private key in {key}"))?;
    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    Ok(std::sync::Arc::new(cfg))
}

fn build_auth(
    config: &Config,
    meta: std::sync::Arc<folio_store::SqliteMetadataStore>,
) -> (Auth, Auth, Option<Arc<SessionAuth>>) {
    match config.auth_mode {
        AuthMode::Ldap => {
            let dir: Arc<dyn DirectoryBackend> = directory::build(config.ldap.as_ref());
            let ldap = Arc::new(LdapAuth::new(dir.clone())) as Arc<dyn AuthProvider>;
            // 会话认证：登录（Basic→LDAP bind）换进程内 session token，之后 Bearer 直接命中会话表。
            let ttl = Duration::from_secs(config.session_ttl_secs.max(60));
            let sessions = Arc::new(SessionAuth::new(ldap.clone(), ttl));
            let sync_auth = sessions.clone() as Arc<dyn AuthProvider>;
            let webdav_auth = sessions.clone() as Arc<dyn AuthProvider>;
            // 周期 AD 同步：写 users_cache（失败写 audit + 指标，见 maintenance::sync_directory）
            let secs = env_u64("FOLIO_AD_SYNC_SECS", 3600).max(1);
            let meta2 = meta;
            let dir2 = dir;
            tokio::spawn(async move {
                loop {
                    if let Err(e) = maintenance::sync_directory(&meta2, &*dir2).await {
                        tracing::warn!(error = %e, "AD sync failed");
                    }
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
            });
            (Some(sync_auth), Some(webdav_auth), Some(sessions))
        }
        _ => {
            let t = config
                .sync_token
                .as_ref()
                .map(|t| Arc::new(TokenAuth::new(t.clone(), "sync")) as Arc<dyn AuthProvider>);
            (t, None, None)
        }
    }
}

/// 从 `Destination` 头（绝对 URL 或路径）取路径部分。
fn destination_path(dest: &str) -> String {
    match dest.parse::<http::Uri>() {
        Ok(u) if u.path().starts_with('/') => u.path().to_string(),
        _ => {
            // 兜底：去掉 scheme://host 前缀
            let p = dest
                .find("://")
                .and_then(|i| dest[i + 3..].find('/').map(|j| &dest[i + 3 + j..]))
                .unwrap_or(dest);
            p.split('?').next().unwrap_or(p).to_string()
        }
    }
}

/// 确保用户根目录 `/<username>` 存在（隔离模式用）。
async fn ensure_user_dir(meta: &Arc<dyn MetadataStore>, username: &str) {
    if let Ok(children) = meta.list_children(None).await {
        if children
            .iter()
            .any(|c| c.is_dir && c.name.eq_ignore_ascii_case(username))
        {
            return;
        }
    }
    let _ = meta.create_file(username, None, true).await;
}

async fn dav_handle(
    dav: &DavHandler,
    auth: &Option<Arc<dyn AuthProvider>>,
    authz: &Authz,
    meta: &Arc<dyn MetadataStore>,
    req: http::Request<hyper::body::Incoming>,
) -> http::Response<dav_server::body::Body> {
    if let Some(a) = auth {
        let creds = Credentials::from_authorization(
            req.headers()
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
        );
        let principal = match a.authenticate(&creds) {
            Ok(p) => p,
            Err(_) => return unauthorized(),
        };
        // 每用户隔离：路径（及 MOVE/COPY 的 Destination）必须在 /<username>/ 下。
        if !authz.allows(&principal, req.uri().path()) {
            return forbidden();
        }
        if let Some(dest) = req
            .headers()
            .get("destination")
            .and_then(|v| v.to_str().ok())
        {
            if !authz.allows(&principal, &destination_path(dest)) {
                return forbidden();
            }
        }
        if authz.isolate && !authz.is_admin(&principal.username) {
            ensure_user_dir(meta, &principal.username).await;
        }
    }
    dav.handle(req).await
}

fn forbidden() -> http::Response<dav_server::body::Body> {
    let mut r = http::Response::new(dav_server::body::Body::empty());
    *r.status_mut() = http::StatusCode::FORBIDDEN;
    r
}

fn unauthorized() -> http::Response<dav_server::body::Body> {
    let mut r = http::Response::new(dav_server::body::Body::empty());
    *r.status_mut() = http::StatusCode::UNAUTHORIZED;
    r.headers_mut().insert(
        http::header::WWW_AUTHENTICATE,
        http::HeaderValue::from_static("Basic realm=\"folio\""),
    );
    r
}

async fn serve_dav(
    dav: DavHandler,
    listener: TcpListener,
    tls: Option<std::sync::Arc<rustls::ServerConfig>>,
    auth: Option<Arc<dyn AuthProvider>>,
    authz: Authz,
    meta: Arc<dyn MetadataStore>,
) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        let dav = dav.clone();
        let tls = tls.clone();
        let auth = auth.clone();
        let authz = authz.clone();
        let meta = meta.clone();
        tokio::task::spawn(async move {
            if let Some(sc) = tls {
                if let Ok(tls_stream) = tokio_rustls::TlsAcceptor::from(sc).accept(stream).await {
                    let io = TokioIo::new(tls_stream);
                    let _ = http1::Builder::new()
                        .serve_connection(
                            io,
                            service_fn(move |req| {
                                let dav = dav.clone();
                                let auth = auth.clone();
                                let authz = authz.clone();
                                let meta = meta.clone();
                                async move {
                                    Ok::<_, Infallible>(
                                        dav_handle(&dav, &auth, &authz, &meta, req).await,
                                    )
                                }
                            }),
                        )
                        .await;
                }
            } else {
                let io = TokioIo::new(stream);
                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req| {
                            let dav = dav.clone();
                            let auth = auth.clone();
                            let authz = authz.clone();
                            let meta = meta.clone();
                            async move {
                                Ok::<_, Infallible>(
                                    dav_handle(&dav, &auth, &authz, &meta, req).await,
                                )
                            }
                        }),
                    )
                    .await;
            }
        });
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    init_tracing();
    let config = load_config().context("load folio config")?;

    // 指标
    let metrics_addr: SocketAddr = config.metrics_addr.parse().context("metrics_addr")?;
    PrometheusBuilder::new()
        .with_http_listener(metrics_addr)
        .install()
        .context("install prometheus exporter")?;
    metrics::gauge!("folio_server_up").set(1.0);

    // 路径
    let db_path = admin::folio_db_path(&config);
    let lock_db = admin::lock_db_path(&config);
    tokio::fs::create_dir_all(&config.block_root).await.ok();
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
    }

    // 存储（保留具体类型供维护任务；同时提供 trait 对象给 WebDAV / 同步）
    let fs_store = Arc::new(FsBlockStore::new(config.block_root.clone())?);
    let meta_store = Arc::new(SqliteMetadataStore::open(&db_path).await?);
    let locks = Arc::new(SqliteLockSystem::open(&lock_db).await?);
    let blocks: Arc<dyn BlockStore> = fs_store.clone();
    let meta: Arc<dyn MetadataStore> = meta_store.clone();
    let (sync_auth, webdav_auth, sessions): (Auth, Auth, Option<Arc<SessionAuth>>) =
        build_auth(&config, meta_store.clone());
    let authz = Authz::new(config.isolate_users, config.admin_users.clone());
    if authz.isolate {
        tracing::info!(
            admin_users = ?authz.admin_users,
            "per-user isolation enabled: each user limited to /<username>/**"
        );
    }

    let fs = FolioFs::new(blocks.clone(), meta.clone());
    let dav = DavHandler::builder()
        .filesystem(Box::new(fs))
        .locksystem(Box::new((*locks).clone()))
        .build_handler();

    let tls = match (&config.tls_cert, &config.tls_key) {
        (Some(c), Some(k)) => Some(load_server_config(c, k).context("load TLS cert/key")?),
        _ => {
            tracing::warn!("TLS 未启用（未配置 FOLIO_TLS_CERT/FOLIO_TLS_KEY），仅限可信网络");
            None
        }
    };
    let scheme = if tls.is_some() { "https" } else { "http" };

    let listen: SocketAddr = config.listen_addr.parse().context("listen_addr")?;
    let dav_listener = TcpListener::bind(listen).await.context("bind webdav")?;
    tokio::spawn(serve_dav(
        dav,
        dav_listener,
        tls.clone(),
        webdav_auth.clone(),
        authz.clone(),
        meta_store.clone(),
    ));

    // Admin API —— 仅允许回环地址。
    let admin_addr: SocketAddr = config.admin_addr.parse().context("admin_addr")?;
    if !admin_addr.ip().is_loopback() {
        anyhow::bail!("admin_addr must be loopback (127.0.0.1 / ::1), got {admin_addr}");
    }
    let admin_state = AdminState::connect(&config)
        .await
        .context("admin connect")?;
    if !admin_state.has_token() {
        tracing::warn!("FOLIO_ADMIN_TOKEN not set; admin API will reject all requests");
    } else if let Some(t) = &config.admin_token {
        if t.len() < 32 {
            tracing::warn!(
                len = t.len(),
                "admin_token 长度 < 32，强度不足；建议使用 ≥32 字符的强随机 token（上线前必须整改）"
            );
        }
    }
    let admin_listener = TcpListener::bind(admin_addr).await.context("bind admin")?;
    tokio::spawn(admin::serve(admin_state, admin_listener, tls.clone()));

    // 同步协议 API（认证：TokenAuth；auth_mode=ldap 时由 P6 注入 LdapAuth 后端）。
    let sync_addr: SocketAddr = config.sync_addr.parse().context("sync_addr")?;
    let sync_service = SyncService::new(blocks.clone(), meta.clone());
    if sync_auth.is_none() {
        tracing::warn!("FOLIO_SYNC_TOKEN not set; sync API will reject all requests");
    }
    let sync_listener = TcpListener::bind(sync_addr).await.context("bind sync")?;
    tokio::spawn(sync_http::serve(
        SyncHttp::new(sync_service, sync_auth, sessions, authz.clone()),
        sync_listener,
        tls.clone(),
    ));

    // 后台维护任务（GC / 过期清理 / 指标）。
    let maint = MaintenanceConfig {
        interval: Duration::from_secs(env_u64("FOLIO_MAINTENANCE_SECS", 3600)),
        gc_window: Duration::from_secs(env_u64("FOLIO_GC_WINDOW_HOURS", 72) * 3600),
        gc_dry_run: env_bool("FOLIO_GC_DRY_RUN", true),
        trash_retention: Duration::from_secs(config.trash_retention_days * 86_400),
    };
    tracing::info!(
        interval_secs = maint.interval.as_secs(),
        gc_window_hours = maint.gc_window.as_secs() / 3600,
        gc_dry_run = maint.gc_dry_run,
        "maintenance scheduled"
    );
    // 单实例保护：只有抢到 maintenance.lock 的实例才跑后台任务（多实例部署不重复 GC）。
    let maint_lock = {
        let mut p = db_path.clone();
        p.set_file_name("maintenance.lock.sqlite");
        p
    };
    match maintenance::try_acquire(&maint_lock).await {
        Some(guard) => {
            tracing::info!("this instance owns the maintenance lock; background tasks enabled");
            maintenance::spawn(
                fs_store.clone(),
                meta_store.clone(),
                locks.clone(),
                maint,
                guard,
            );
        }
        None => tracing::warn!(
            "another instance holds the maintenance lock; background tasks disabled on this instance"
        ),
    }

    tracing::info!(webdav = %listen, admin = %admin_addr, sync = %sync_addr, "foliod started");
    println!(
        "foliod {} — webdav {scheme}://{listen}/  admin {scheme}://{admin_addr}/admin/*  sync {scheme}://{sync_addr}/  (Ctrl-C to stop)",
        env!("CARGO_PKG_VERSION")
    );

    tokio::signal::ctrl_c().await.context("wait Ctrl-C")?;
    tracing::info!("foliod shutting down");
    Ok(())
}
