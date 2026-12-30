//! Admin HTTP API（仅绑定回环地址；所有端点需 admin token）。
//!
//! 内部持有两个 SQLite 连接池：`folio.db`（files/versions/users_cache/audit_log）与
//! `locks.sqlite`（locks）。CLI 只通过本 HTTP 接口访问，不直连数据库。
//!
//! 端点：
//! - GET  /admin/users
//! - GET  /admin/storage
//! - GET  /admin/locks
//! - POST /admin/locks/{token}/release
//! - GET  /admin/audit           （支持 ?q= 搜索、?limit=）
//!
//! 无用户登录系统：仅 admin token。

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use tokio::net::TcpListener;

use folio_domain::{Config, FolioError};

const ADMIN_DDL: &str = "CREATE TABLE IF NOT EXISTS users_cache (\
        username TEXT PRIMARY KEY, display_name TEXT, quota_bytes INTEGER, synced_at INTEGER NOT NULL, \
        groups TEXT, last_synced_at INTEGER);\
    CREATE TABLE IF NOT EXISTS trash (\
        file_id INTEGER PRIMARY KEY, path TEXT NOT NULL, deleted_at INTEGER NOT NULL, version_id INTEGER NOT NULL);\
    CREATE TABLE IF NOT EXISTS audit_log (\
        id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, actor TEXT NOT NULL, \
        action TEXT NOT NULL, target TEXT, detail TEXT);\
    CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_log(ts);";

const LOCKS_DDL: &str = "CREATE TABLE IF NOT EXISTS locks (\
        token TEXT PRIMARY KEY, path TEXT NOT NULL, principal TEXT, \
        timeout_at INTEGER, shared INTEGER NOT NULL DEFAULT 0, deep INTEGER NOT NULL DEFAULT 0);\
    CREATE UNIQUE INDEX IF NOT EXISTS ux_locks_exclusive ON locks(path) WHERE shared = 0;";

/// 由 `database_url` 解析出 folio.db 文件路径（支持 `sqlite://path` 或裸路径）。
pub fn folio_db_path(cfg: &Config) -> PathBuf {
    let url = &cfg.database_url;
    let p = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))
        .unwrap_or(url);
    let p = p.split('?').next().unwrap_or(p);
    PathBuf::from(p)
}

/// locks.sqlite 与 folio.db 同目录。
pub fn lock_db_path(cfg: &Config) -> PathBuf {
    let db = folio_db_path(cfg);
    let dir = match db.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    dir.join("locks.sqlite")
}

fn map_err(e: impl std::fmt::Display) -> FolioError {
    FolioError::Metadata(e.to_string())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

async fn open_pool(path: &Path) -> Result<SqlitePool, FolioError> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await
        .map_err(map_err)
}

/// Admin API 状态：两个 SQLite 连接池 + 块根目录 + admin token。
#[derive(Clone)]
pub struct AdminState {
    folio: SqlitePool,
    locks: SqlitePool,
    block_root: PathBuf,
    token: Option<String>,
}

/// 端点结果：HTTP 状态 + JSON。
type AdminResult = (StatusCode, Value);

impl AdminState {
    /// 按配置打开 folio.db / locks.sqlite 并确保表存在。
    pub async fn connect(cfg: &Config) -> Result<Self, FolioError> {
        let folio_path = folio_db_path(cfg);
        let lock_path = lock_db_path(cfg);
        for p in [&folio_path, &lock_path] {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let folio = open_pool(&folio_path).await?;
        let locks = open_pool(&lock_path).await?;
        sqlx::raw_sql(ADMIN_DDL)
            .execute(&folio)
            .await
            .map_err(map_err)?;
        sqlx::raw_sql(LOCKS_DDL)
            .execute(&locks)
            .await
            .map_err(map_err)?;
        Ok(Self {
            folio,
            locks,
            block_root: cfg.block_root.clone(),
            token: cfg.admin_token.clone(),
        })
    }

    /// 是否配置了 admin token。
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    fn authorized(&self, provided: Option<&str>) -> bool {
        match (&self.token, provided) {
            (Some(expect), Some(got)) => expect == got,
            _ => false,
        }
    }

    async fn list_users(&self) -> Result<Value, FolioError> {
        let rows = sqlx::query(
            "SELECT username, display_name, quota_bytes, synced_at, groups, last_synced_at \
             FROM users_cache ORDER BY username",
        )
        .fetch_all(&self.folio)
        .await
        .map_err(map_err)?;
        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let groups_raw = row
                .try_get::<Option<String>, _>("groups")
                .map_err(map_err)?;
            let groups: Vec<String> = groups_raw
                .as_deref()
                .and_then(|g| serde_json::from_str::<Vec<String>>(g).ok())
                .unwrap_or_default();
            users.push(json!({
                "username": row.try_get::<String, _>("username").map_err(map_err)?,
                "display_name": row.try_get::<Option<String>, _>("display_name").map_err(map_err)?,
                "quota_bytes": row.try_get::<Option<i64>, _>("quota_bytes").map_err(map_err)?,
                "synced_at": row.try_get::<i64, _>("synced_at").map_err(map_err)?,
                "groups": groups,
                "last_synced_at": row.try_get::<Option<i64>, _>("last_synced_at").map_err(map_err)?,
            }));
        }
        Ok(json!({ "users": users }))
    }

    async fn storage(&self) -> Result<Value, FolioError> {
        let file_count =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM files WHERE is_dir = 0")
                .fetch_one(&self.folio)
                .await
                .map_err(map_err)?;
        let version_count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM versions")
            .fetch_one(&self.folio)
            .await
            .map_err(map_err)?;
        let dir_count = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM files WHERE is_dir = 1")
            .fetch_one(&self.folio)
            .await
            .map_err(map_err)?;
        let (block_count, block_bytes) = scan_blocks(&self.block_root);
        Ok(json!({
            "block_count": block_count,
            "block_bytes": block_bytes,
            "file_count": file_count,
            "dir_count": dir_count,
            "version_count": version_count,
        }))
    }

    async fn list_locks(&self) -> Result<Value, FolioError> {
        let now = now();
        let rows = sqlx::query(
            "SELECT token, path, principal, timeout_at, shared, deep FROM locks ORDER BY path",
        )
        .fetch_all(&self.locks)
        .await
        .map_err(map_err)?;
        let mut locks = Vec::with_capacity(rows.len());
        for row in rows {
            let timeout_at = row
                .try_get::<Option<i64>, _>("timeout_at")
                .map_err(map_err)?;
            locks.push(json!({
                "token": row.try_get::<String, _>("token").map_err(map_err)?,
                "path": row.try_get::<String, _>("path").map_err(map_err)?,
                "principal": row.try_get::<Option<String>, _>("principal").map_err(map_err)?,
                "timeout_at": timeout_at,
                "expired": timeout_at.map(|t| t < now).unwrap_or(false),
                "shared": row.try_get::<i64, _>("shared").map(|v| v != 0).unwrap_or(false),
                "deep": row.try_get::<i64, _>("deep").map(|v| v != 0).unwrap_or(false),
            }));
        }
        Ok(json!({ "locks": locks }))
    }

    async fn release_lock(&self, token: &str) -> Result<Value, FolioError> {
        let res = sqlx::query("DELETE FROM locks WHERE token = ?")
            .bind(token)
            .execute(&self.locks)
            .await
            .map_err(map_err)?;
        let released = res.rows_affected() > 0;
        if released {
            metrics::counter!("folio_lock_release_total").increment(1);
        }
        self.audit(
            "admin",
            "lock_release",
            Some(token),
            Some(if released { "released" } else { "not_found" }),
        )
        .await?;
        Ok(json!({ "token": token, "released": released }))
    }

    async fn audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(), FolioError> {
        sqlx::query(
            "INSERT INTO audit_log(ts, actor, action, target, detail) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(now())
        .bind(actor)
        .bind(action)
        .bind(target)
        .bind(detail)
        .execute(&self.folio)
        .await
        .map_err(map_err)?;
        Ok(())
    }

    /// 列出回收站（墓碑版本）。
    async fn list_trash(&self) -> Result<Value, FolioError> {
        let rows = sqlx::query(
            "SELECT file_id, path, deleted_at, version_id FROM trash ORDER BY deleted_at DESC",
        )
        .fetch_all(&self.folio)
        .await
        .map_err(map_err)?;
        let mut items = Vec::with_capacity(rows.len());
        for r in rows {
            items.push(json!({
                "file_id": r.try_get::<i64, _>("file_id").map_err(map_err)?,
                "path": r.try_get::<String, _>("path").map_err(map_err)?,
                "deleted_at": r.try_get::<i64, _>("deleted_at").map_err(map_err)?,
                "version_id": r.try_get::<i64, _>("version_id").map_err(map_err)?,
            }));
        }
        Ok(json!({ "trash": items }))
    }

    async fn list_audit(&self, query: &BTreeMap<String, String>) -> Result<Value, FolioError> {
        let limit: i64 = query
            .get("limit")
            .and_then(|s| s.parse().ok())
            .unwrap_or(100)
            .clamp(1, 1000);
        let q = query.get("q").cloned();
        let rows = if let Some(q) = q {
            let pat = format!("%{q}%");
            sqlx::query(
                "SELECT id, ts, actor, action, target, detail FROM audit_log \
                 WHERE action LIKE ? OR target LIKE ? OR detail LIKE ? \
                 ORDER BY ts DESC, id DESC LIMIT ?",
            )
            .bind(&pat)
            .bind(&pat)
            .bind(&pat)
            .bind(limit)
            .fetch_all(&self.folio)
            .await
        } else {
            sqlx::query(
                "SELECT id, ts, actor, action, target, detail FROM audit_log \
                 ORDER BY ts DESC, id DESC LIMIT ?",
            )
            .bind(limit)
            .fetch_all(&self.folio)
            .await
        }
        .map_err(map_err)?;
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            entries.push(json!({
                "id": row.try_get::<i64, _>("id").map_err(map_err)?,
                "ts": row.try_get::<i64, _>("ts").map_err(map_err)?,
                "actor": row.try_get::<String, _>("actor").map_err(map_err)?,
                "action": row.try_get::<String, _>("action").map_err(map_err)?,
                "target": row.try_get::<Option<String>, _>("target").map_err(map_err)?,
                "detail": row.try_get::<Option<String>, _>("detail").map_err(map_err)?,
            }));
        }
        Ok(json!({ "audit": entries }))
    }

    /// 路由 + 鉴权，返回 (status, json)。
    async fn route(
        &self,
        method: &Method,
        path: &str,
        provided_token: Option<&str>,
        query: &BTreeMap<String, String>,
    ) -> AdminResult {
        if !self.authorized(provided_token) {
            return (
                StatusCode::UNAUTHORIZED,
                json!({ "error": "unauthorized: admin token missing or invalid" }),
            );
        }
        let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
        match (method, segs.as_slice()) {
            (&Method::GET, ["admin", "users"]) => match self.list_users().await {
                Ok(v) => (StatusCode::OK, v),
                Err(e) => server_err(e),
            },
            (&Method::GET, ["admin", "storage"]) => match self.storage().await {
                Ok(v) => (StatusCode::OK, v),
                Err(e) => server_err(e),
            },
            (&Method::GET, ["admin", "locks"]) => match self.list_locks().await {
                Ok(v) => (StatusCode::OK, v),
                Err(e) => server_err(e),
            },
            (&Method::POST, ["admin", "locks", token, "release"]) => {
                let token = (*token).to_string();
                match self.release_lock(&token).await {
                    Ok(v) => (StatusCode::OK, v),
                    Err(e) => server_err(e),
                }
            }
            (&Method::GET, ["admin", "trash"]) => match self.list_trash().await {
                Ok(v) => (StatusCode::OK, v),
                Err(e) => server_err(e),
            },
            (&Method::GET, ["admin", "audit"]) => match self.list_audit(query).await {
                Ok(v) => (StatusCode::OK, v),
                Err(e) => server_err(e),
            },
            _ => (StatusCode::NOT_FOUND, json!({ "error": "not found" })),
        }
    }
}

fn server_err(e: FolioError) -> AdminResult {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": e.to_string() }),
    )
}

/// 统计块目录下的块数量与总字节（跳过隐藏/临时文件）。
fn scan_blocks(root: &Path) -> (u64, u64) {
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for entry in rd.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(ft) if ft.is_dir() => stack.push(path),
                Ok(ft) if ft.is_file() => {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with('.') {
                        continue;
                    }
                    count += 1;
                    if let Ok(meta) = entry.metadata() {
                        bytes += meta.len();
                    }
                }
                _ => {}
            }
        }
    }
    (count, bytes)
}

fn parse_query(path: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some((_, qs)) = path.split_once('?') {
        for pair in qs.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

fn bearer(headers: &http::HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(rest) = v.strip_prefix("Bearer ") {
            return Some(rest.to_string());
        }
        return Some(v.to_string());
    }
    headers
        .get("x-admin-token")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

async fn handle_request(state: &AdminState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let start = std::time::Instant::now();
    let (parts, body) = req.into_parts();
    // 读取并丢弃请求体（保持连接健康）。
    let _ = body.collect().await;
    let path_only = parts.uri.path().to_string();
    let query = parse_query(parts.uri.path_and_query().map(|p| p.as_str()).unwrap_or(""));
    let token = bearer(&parts.headers);
    let (status, value) = state
        .route(&parts.method, &path_only, token.as_deref(), &query)
        .await;
    metrics::counter!("folio_admin_requests_total", "status" => status.as_u16().to_string())
        .increment(1);
    metrics::histogram!("folio_admin_request_seconds").record(start.elapsed().as_secs_f64());
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::from_static(b"{}"))))
}

/// 启动 Admin HTTP 监听（调用方须确保地址为回环）。
pub async fn serve(
    state: AdminState,
    listener: TcpListener,
    tls: Option<std::sync::Arc<rustls::ServerConfig>>,
) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => continue,
        };
        let st = state.clone();
        let tls = tls.clone();
        tokio::task::spawn(async move {
            let mk = || {
                service_fn(move |req| {
                    let st = st.clone();
                    async move { Ok::<_, Infallible>(handle_request(&st, req).await) }
                })
            };
            if let Some(sc) = tls {
                if let Ok(tls_stream) = tokio_rustls::TlsAcceptor::from(sc).accept(stream).await {
                    let io = TokioIo::new(tls_stream);
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, mk())
                        .await;
                }
            } else {
                let io = TokioIo::new(stream);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, mk())
                    .await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn state() -> (AdminState, tempdir::TempDirLike) {
        let dir = tempdir::TempDirLike::new();
        let cfg = Config {
            database_url: format!("sqlite://{}/folio.db", dir.path().display()),
            block_root: dir.path().join("blocks"),
            admin_token: Some("secret".to_string()),
            ..Config::default()
        };
        // 生产里 main 会先打开 SqliteMetadataStore（跑 files/versions/users/audit 迁移）；
        // 测试里同样先迁移，再开 Admin。
        let db = folio_db_path(&cfg);
        folio_store::SqliteMetadataStore::open(&db)
            .await
            .expect("migrate metadata");
        let st = AdminState::connect(&cfg).await.expect("admin connect");
        (st, dir)
    }

    #[tokio::test]
    async fn auth_required() {
        let (st, _d) = state().await;
        let (code, _) = st
            .route(&Method::GET, "/admin/users", None, &BTreeMap::new())
            .await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
        let (code, _) = st
            .route(
                &Method::GET,
                "/admin/users",
                Some("secret"),
                &BTreeMap::new(),
            )
            .await;
        assert_eq!(code, StatusCode::OK);
    }

    #[tokio::test]
    async fn storage_and_users() {
        let (st, _d) = state().await;
        // 造数据：1 目录 + 2 文件 + 3 版本 + 1 用户。
        sqlx::query("INSERT INTO files(name,parent_id,is_dir,created_at) VALUES ('f1',NULL,0,1),('f2',NULL,0,1),('d',NULL,1,1)")
            .execute(&st.folio).await.unwrap();
        sqlx::query("INSERT INTO versions(file_id,size,created_at,comment) VALUES (1,10,1,NULL),(1,20,2,NULL),(2,5,1,NULL)")
            .execute(&st.folio).await.unwrap();
        sqlx::query("INSERT INTO users_cache(username,display_name,quota_bytes,synced_at) VALUES ('alice','Alice',1048576,1)")
            .execute(&st.folio).await.unwrap();
        // 块目录放两个块。
        std::fs::create_dir_all(st.block_root.join("ab")).unwrap();
        std::fs::write(st.block_root.join("ab/one"), b"12345").unwrap();
        std::fs::write(st.block_root.join("ab/two"), b"1234567890").unwrap();

        let (code, v) = st
            .route(
                &Method::GET,
                "/admin/storage",
                Some("secret"),
                &BTreeMap::new(),
            )
            .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["file_count"], 2);
        assert_eq!(v["dir_count"], 1);
        assert_eq!(v["version_count"], 3);
        assert_eq!(v["block_count"], 2);
        assert_eq!(v["block_bytes"], 15);

        let (_, v) = st
            .route(
                &Method::GET,
                "/admin/users",
                Some("secret"),
                &BTreeMap::new(),
            )
            .await;
        assert_eq!(v["users"][0]["username"], "alice");
        assert_eq!(v["users"][0]["quota_bytes"], 1048576);
    }

    #[tokio::test]
    async fn locks_list_and_release_with_audit() {
        let (st, _d) = state().await;
        sqlx::query("INSERT INTO locks(token,path,principal,timeout_at,shared,deep) VALUES ('tok-1','/a',NULL,NULL,0,0)")
            .execute(&st.locks).await.unwrap();

        let (_, v) = st
            .route(
                &Method::GET,
                "/admin/locks",
                Some("secret"),
                &BTreeMap::new(),
            )
            .await;
        assert_eq!(v["locks"][0]["token"], "tok-1");

        let (code, v) = st
            .route(
                &Method::POST,
                "/admin/locks/tok-1/release",
                Some("secret"),
                &BTreeMap::new(),
            )
            .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(v["released"], true);

        let (_, v) = st
            .route(
                &Method::GET,
                "/admin/locks",
                Some("secret"),
                &BTreeMap::new(),
            )
            .await;
        assert_eq!(v["locks"].as_array().unwrap().len(), 0);

        let (_, v) = st
            .route(
                &Method::GET,
                "/admin/audit",
                Some("secret"),
                &BTreeMap::new(),
            )
            .await;
        assert_eq!(v["audit"][0]["action"], "lock_release");
    }
}

/// 测试用临时目录（避免额外依赖）。
#[cfg(test)]
mod tempdir {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    pub struct TempDirLike(PathBuf);
    impl TempDirLike {
        pub fn new() -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let mut p = std::env::temp_dir();
            p.push(format!("folio-admin-test-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            TempDirLike(p)
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDirLike {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
