//! 会话令牌：客户端用账号密码登录一次，服务器发一个**进程内会话 token**；
//! 之后客户端用 `Authorization: Bearer <session-token>` 同步，避免每个请求都做 LDAP bind。
//!
//! - token 随机 256-bit，仅存内存（服务重启即失效 → 客户端 401 后自动重新登录）。
//! - 会话有过期时间（默认 12h，可配 `session_ttl_secs`）；过期即失效。
//! - `SessionAuth` 实现 `AuthProvider`：`Bearer` 先查会话表，查不到再交给 `inner`
//!   （预共享 token 模式）；`Basic` 直接交给 `inner`（LDAP bind，用于登录校验）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::auth::{AuthError, AuthProvider, Credentials, Principal};

#[derive(Clone, Debug)]
struct Session {
    principal: Principal,
    expires_at: Instant,
}

/// 进程内会话表。
#[derive(Default)]
pub struct SessionStore {
    inner: Mutex<HashMap<String, Session>>,
}

impl SessionStore {
    /// 新建空会话表。
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 为某主体签发会话 token（`ttl` 后过期）。
    pub fn issue(&self, principal: Principal, ttl: Duration) -> String {
        let token = random_token();
        let now = Instant::now();
        let mut g = self.lock();
        g.retain(|_, s| s.expires_at > now); // 顺手清理过期会话
        g.insert(
            token.clone(),
            Session {
                principal,
                expires_at: now + ttl,
            },
        );
        token
    }

    /// 查找会话；过期则删除并返回 `None`。
    pub fn lookup(&self, token: &str) -> Option<Principal> {
        let now = Instant::now();
        let mut g = self.lock();
        match g.get(token) {
            Some(s) if s.expires_at > now => Some(s.principal.clone()),
            Some(_) => {
                g.remove(token);
                None
            }
            None => None,
        }
    }

    /// 注销会话（幂等）。
    pub fn revoke(&self, token: &str) {
        self.lock().remove(token);
    }

    /// 当前会话数量（含未清理的过期项；供测试/指标）。
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 256-bit 随机 token（hex）。getrandom 失败时退回 blake3(时间+pid) 兜底。
fn random_token() -> String {
    let mut buf = [0u8; 32];
    if getrandom::getrandom(&mut buf).is_err() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let h = blake3::hash(format!("{n}-{}", std::process::id()).as_bytes());
        buf.copy_from_slice(h.as_bytes());
    }
    let mut s = String::with_capacity(64);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 会话认证包装：在 `inner` 之上增加“登录换 token”的会话能力。
pub struct SessionAuth {
    inner: Arc<dyn AuthProvider>,
    store: Arc<SessionStore>,
    ttl: Duration,
}

impl SessionAuth {
    /// 包装一个底层认证器（如 `LdapAuth`），并指定会话有效期。
    pub fn new(inner: Arc<dyn AuthProvider>, ttl: Duration) -> Self {
        Self {
            inner,
            store: Arc::new(SessionStore::new()),
            ttl,
        }
    }

    /// 为已验证的主体签发会话 token，返回 `(token, ttl)`。
    pub fn issue(&self, principal: Principal) -> (String, Duration) {
        (self.store.issue(principal, self.ttl), self.ttl)
    }

    /// 注销会话 token。
    pub fn revoke(&self, token: &str) {
        self.store.revoke(token);
    }

    /// 底层认证器（用于登录校验：Basic → LDAP bind）。
    pub fn inner(&self) -> &Arc<dyn AuthProvider> {
        &self.inner
    }

    /// 会话表（测试/指标用）。
    pub fn store(&self) -> &Arc<SessionStore> {
        &self.store
    }
}

impl AuthProvider for SessionAuth {
    fn authenticate(&self, creds: &Credentials) -> Result<Principal, AuthError> {
        match creds {
            Credentials::Bearer(t) => {
                if let Some(p) = self.store.lookup(t) {
                    return Ok(p);
                }
                // 非会话 token：交给底层（预共享 token 模式）。
                self.inner.authenticate(creds)
            }
            _ => self.inner.authenticate(creds),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{AuthMethod, TokenAuth};

    fn principal(name: &str) -> Principal {
        Principal::simple(name, AuthMethod::Ldap)
    }

    #[test]
    fn issue_lookup_revoke() {
        let store = SessionStore::new();
        let t = store.issue(principal("alice"), Duration::from_secs(60));
        assert_eq!(t.len(), 64);
        assert_eq!(store.lookup(&t).unwrap().username, "alice");
        store.revoke(&t);
        assert!(store.lookup(&t).is_none());
    }

    #[test]
    fn session_expires() {
        let store = SessionStore::new();
        let t = store.issue(principal("alice"), Duration::from_millis(30));
        assert!(store.lookup(&t).is_some());
        std::thread::sleep(Duration::from_millis(60));
        assert!(store.lookup(&t).is_none());
    }

    #[test]
    fn session_auth_accepts_session_bearer_and_inner_bearer() {
        let inner = Arc::new(TokenAuth::new("static-token", "svc")) as Arc<dyn AuthProvider>;
        let auth = SessionAuth::new(inner, Duration::from_secs(60));
        // 预共享 token 仍可用
        assert_eq!(
            auth.authenticate(&Credentials::Bearer("static-token".into()))
                .unwrap()
                .username,
            "svc"
        );
        // 会话 token 可用
        let (t, _) = auth.issue(principal("alice"));
        assert_eq!(
            auth.authenticate(&Credentials::Bearer(t)).unwrap().username,
            "alice"
        );
        // 未签发的 token 被拒
        assert!(
            auth.authenticate(&Credentials::Bearer("nope".into()))
                .is_err()
        );
    }
}
