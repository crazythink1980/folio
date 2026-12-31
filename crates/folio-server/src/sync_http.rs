//! 同步协议 HTTP 端点（块级同步 MVP）：
//! - GET  /manifest?path=&version=
//! - POST /commit?path=          （body: {parent_version, chunk_list}）
//! - POST /blocks/missing        （body: {hashes}）
//! - PUT  /blocks/{hash}         （raw bytes，经 API 中转）
//! - GET  /blocks/{hash}         （raw bytes，供拉取/续传）
//!
//! 认证：`AuthProvider`（默认 `TokenAuth`）；不使用 WebDAV 锁。

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;

use folio_protocol::{
    AuthProvider, CommitRequest, Credentials, MissingRequest, MissingResponse, Principal,
    SessionAuth, SyncError, SyncService, TreeCommitRequest, TreeOpDto,
};

use crate::authz::Authz;

/// 同步 HTTP 服务状态。
#[derive(Clone)]
pub struct SyncHttp {
    service: SyncService,
    auth: Option<Arc<dyn AuthProvider>>,
    /// 会话认证（ldap 模式）：提供 `/auth/login`、`/auth/logout`；token 模式为 `None`。
    sessions: Option<Arc<SessionAuth>>,
    /// 每用户隔离策略。
    authz: Authz,
}

impl SyncHttp {
    /// 构造（`auth=None` 表示未配置 token，所有请求 401）。
    pub fn new(
        service: SyncService,
        auth: Option<Arc<dyn AuthProvider>>,
        sessions: Option<Arc<SessionAuth>>,
        authz: Authz,
    ) -> Self {
        Self {
            service,
            auth,
            sessions,
            authz,
        }
    }
}

fn json_resp(status: StatusCode, value: serde_json::Value) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

fn bytes_resp(status: StatusCode, content_type: &str, body: Vec<u8>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Full::new(Bytes::from(body)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

fn sync_err(e: SyncError) -> Response<Full<Bytes>> {
    match e {
        SyncError::Conflict { current_version } => json_resp(
            StatusCode::CONFLICT,
            json!({ "error": "version conflict", "current_version": current_version }),
        ),
        SyncError::TreeConflict {
            current_tree_version,
            path,
            current_version,
        } => json_resp(
            StatusCode::CONFLICT,
            json!({
                "error": "tree conflict",
                "current_tree_version": current_tree_version,
                "path": path,
                "current_version": current_version,
            }),
        ),
        SyncError::NotFound => json_resp(StatusCode::NOT_FOUND, json!({ "error": "not found" })),
        SyncError::BadRequest(m) => json_resp(StatusCode::BAD_REQUEST, json!({ "error": m })),
        SyncError::Io(m) => json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": m })),
        SyncError::Backend(e) => json_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e.to_string() }),
        ),
    }
}

fn parse_query(uri: &http::Uri) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(qs) = uri.query() {
        for pair in qs.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            map.insert(k.to_string(), v.to_string());
        }
    }
    map
}

async fn handle(state: &SyncHttp, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let (parts, body) = req.into_parts();
    let body_bytes = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "read body" })),
    };

    // 认证（Bearer 或 Basic 由 Credentials 统一表达；P6 的 LdapAuth 直接消费 Basic）
    let mut creds = Credentials::from_authorization(
        parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
    );
    let path = parts.uri.path().to_string();
    let query = parse_query(&parts.uri);

    // POST /auth/login：用账号密码（Basic，或 JSON {username,password}）换会话 token。
    if parts.method == Method::POST && path == "/auth/login" {
        let Some(sessions) = &state.sessions else {
            return json_resp(
                StatusCode::BAD_REQUEST,
                json!({ "error": "login not enabled (token mode uses a pre-shared token)" }),
            );
        };
        if matches!(creds, Credentials::Missing) {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                if let (Some(u), Some(p)) = (
                    v.get("username").and_then(|x| x.as_str()),
                    v.get("password").and_then(|x| x.as_str()),
                ) {
                    creds = Credentials::Basic {
                        username: u.to_string(),
                        password: p.to_string(),
                    };
                }
            }
        }
        match sessions.inner().authenticate(&creds) {
            Ok(principal) => {
                let root = if state.authz.isolate {
                    let r = state.authz.user_root(&principal);
                    let _ = state.service.ensure_dir(&r).await;
                    r
                } else {
                    "/".to_string()
                };
                let (token, ttl) = sessions.issue(principal.clone());
                return json_resp(
                    StatusCode::OK,
                    json!({
                        "token": token,
                        "expires_in_secs": ttl.as_secs(),
                        "username": principal.username,
                        "root": root,
                    }),
                );
            }
            Err(_) => {
                return json_resp(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "invalid credentials" }),
                );
            }
        }
    }

    // POST /auth/logout：注销当前会话 token。
    if parts.method == Method::POST && path == "/auth/logout" {
        if let (Some(sessions), Credentials::Bearer(t)) = (&state.sessions, &creds) {
            sessions.revoke(t);
        }
        return json_resp(StatusCode::OK, json!({ "ok": true }));
    }

    let principal: Principal = match &state.auth {
        Some(a) => match a.authenticate(&creds) {
            Ok(p) => p,
            Err(_) => {
                return json_resp(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "unauthorized (sync token missing/invalid or not configured)" }),
                );
            }
        },
        None => {
            return json_resp(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "unauthorized (sync token missing/invalid or not configured)" }),
            );
        }
    };

    // 每用户隔离：所有带 path 的端点都要求 path 在 /<username>/ 下。
    let path_allowed = |p: &str| -> Option<Response<Full<Bytes>>> {
        if state.authz.allows(&principal, p) {
            None
        } else {
            Some(json_resp(
                StatusCode::FORBIDDEN,
                json!({ "error": "forbidden: path outside your root", "root": state.authz.user_root(&principal) }),
            ))
        }
    };

    // GET /manifest
    if parts.method == Method::GET && path == "/manifest" {
        let Some(p) = query.get("path") else {
            return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "missing path" }));
        };
        if let Some(resp) = path_allowed(p) {
            return resp;
        }
        let version = query.get("version").and_then(|s| s.parse::<i64>().ok());
        return match state.service.manifest(p, version).await {
            Ok(m) => json_resp(StatusCode::OK, serde_json::to_value(m).unwrap_or_default()),
            Err(e) => sync_err(e),
        };
    }

    // GET /tree：当前树版本（树级 commit 的 parent_tree_version）
    if parts.method == Method::GET && path == "/tree" {
        return match state.service.tree_version().await {
            Ok(v) => json_resp(StatusCode::OK, json!({ "tree_version": v })),
            Err(e) => sync_err(e),
        };
    }

    // POST /commit/tree：树级原子提交（put / delete / rename 单事务）
    if parts.method == Method::POST && path == "/commit/tree" {
        let req: TreeCommitRequest = match serde_json::from_slice(&body_bytes) {
            Ok(r) => r,
            Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })),
        };
        // 每用户隔离：所有操作涉及的路径都必须在用户根下。
        for op in &req.ops {
            let paths: Vec<&str> = match op {
                TreeOpDto::Put { path, .. } | TreeOpDto::Delete { path, .. } => vec![path.as_str()],
                TreeOpDto::Rename { from, to, .. } => vec![from.as_str(), to.as_str()],
            };
            for p in paths {
                if let Some(resp) = path_allowed(p) {
                    return resp;
                }
            }
        }
        return match state.service.commit_tree(&req).await {
            Ok((tv, results)) => json_resp(
                StatusCode::OK,
                json!({ "tree_version": tv, "results": results }),
            ),
            Err(e) => sync_err(e),
        };
    }

    // POST /commit
    if parts.method == Method::POST && path == "/commit" {
        let Some(p) = query.get("path") else {
            return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "missing path" }));
        };
        if let Some(resp) = path_allowed(p) {
            return resp;
        }
        let req: CommitRequest = match serde_json::from_slice(&body_bytes) {
            Ok(r) => r,
            Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })),
        };
        return match state.service.commit(p, &req).await {
            Ok(vid) => json_resp(StatusCode::OK, json!({ "version_id": vid })),
            Err(e) => sync_err(e),
        };
    }

    // POST /restore?path= ：恢复回收站中被删除的文件
    if parts.method == Method::POST && path == "/restore" {
        let Some(p) = query.get("path") else {
            return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "missing path" }));
        };
        if let Some(resp) = path_allowed(p) {
            return resp;
        }
        return match state.service.restore(p).await {
            Ok(v) => json_resp(StatusCode::OK, json!({ "version_id": v })),
            Err(e) => sync_err(e),
        };
    }

    // GET /list —— 目录直接子项（pull 远端发现）
    if parts.method == Method::GET && path == "/list" {
        let p = query
            .get("path")
            .cloned()
            .unwrap_or_else(|| "/".to_string());
        if let Some(resp) = path_allowed(&p) {
            return resp;
        }
        // 隔离模式下，用户首次列自己的根时自动建目录。
        if state.authz.isolate && state.authz.is_user_root(&principal, &p) {
            let _ = state.service.ensure_dir(&p).await;
        }
        let depth = query
            .get("depth")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(1);
        return match state.service.list(&p, depth).await {
            Ok(entries) => json_resp(StatusCode::OK, json!({ "entries": entries })),
            Err(e) => sync_err(e),
        };
    }

    // POST /blocks/missing
    if parts.method == Method::POST && path == "/blocks/missing" {
        let req: MissingRequest = match serde_json::from_slice(&body_bytes) {
            Ok(r) => r,
            Err(e) => return json_resp(StatusCode::BAD_REQUEST, json!({ "error": e.to_string() })),
        };
        return match state.service.missing(&req.hashes).await {
            Ok(missing) => json_resp(
                StatusCode::OK,
                serde_json::to_value(MissingResponse { missing }).unwrap_or_default(),
            ),
            Err(e) => sync_err(e),
        };
    }

    // PUT /blocks/{hash}
    if parts.method == Method::PUT {
        if let Some(hash) = path.strip_prefix("/blocks/") {
            if hash.contains('/') {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "bad hash" }));
            }
            return match state.service.put_block(hash, &body_bytes).await {
                Ok(is_new) => {
                    let code = if is_new {
                        StatusCode::CREATED
                    } else {
                        StatusCode::OK
                    };
                    json_resp(code, json!({ "ok": true, "new": is_new }))
                }
                Err(e) => sync_err(e),
            };
        }
    }

    // GET /blocks/{hash}
    if parts.method == Method::GET {
        if let Some(hash) = path.strip_prefix("/blocks/") {
            if hash.contains('/') {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "bad hash" }));
            }
            return match state.service.get_block(hash).await {
                Ok(bytes) => bytes_resp(StatusCode::OK, "application/octet-stream", bytes),
                Err(e) => sync_err(e),
            };
        }
    }

    json_resp(StatusCode::NOT_FOUND, json!({ "error": "not found" }))
}

/// 启动同步 API 监听。
pub async fn serve(
    state: SyncHttp,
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
                    async move { Ok::<_, Infallible>(handle(&st, req).await) }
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
