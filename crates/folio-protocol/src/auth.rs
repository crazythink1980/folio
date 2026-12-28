//! 认证抽象：`Credentials` + `AuthProvider` trait + `Principal` + `TokenAuth` 默认实现。
//!
//! 设计为**可容纳多种凭证**与**丰富的认证主体**：
//! - `Credentials::Bearer(token)`：预共享 Bearer token / JWT；
//! - `Credentials::Basic { username, password }`：供 P6 的 `LdapAuth`（ldap3 bind + TLS）使用；
//! - `Credentials::Missing`：无凭证。
//!
//! `Principal` 携带 username / display_name / groups / auth_mode，P6 的 users_cache
//! 与权限判断可直接使用，**无需再改 trait 或主体结构**。

use std::fmt;
use std::sync::Arc;

use base64::Engine as _;

/// 认证方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    /// 预共享 Bearer token / JWT。
    Token,
    /// LDAP（AD）bind。
    Ldap,
}

/// 已认证主体。P6 的 users_cache / 权限判断使用此结构。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    /// 用户名（AD 登录名 / token 主体名）。
    pub username: String,
    /// 显示名（可来自 `users_cache.display_name`；token 认证为空）。
    pub display_name: Option<String>,
    /// 所属组（AD 组同步结果；权限判断用；token 认证为空）。
    pub groups: Vec<String>,
    /// 认证方式。
    pub auth_mode: AuthMethod,
}

impl Principal {
    /// 便捷构造：仅用户名 + 指定方式（groups 空、display_name 空）。
    pub fn simple(username: impl Into<String>, auth_mode: AuthMethod) -> Self {
        Self {
            username: username.into(),
            display_name: None,
            groups: Vec::new(),
            auth_mode,
        }
    }
}

/// 认证凭证（抽象掉具体 HTTP 认证方案）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credentials {
    /// `Authorization: Bearer <token>`。
    Bearer(String),
    /// `Authorization: Basic <base64(user:pass)>`（LDAP bind 用）。
    Basic {
        /// 用户名。
        username: String,
        /// 口令。
        password: String,
    },
    /// 未提供凭证。
    Missing,
}

impl Credentials {
    /// 从 `Authorization` 头解析（Bearer 或 Basic）。无法解析时返回 `Missing`。
    pub fn from_authorization(header: Option<&str>) -> Self {
        let Some(v) = header else {
            return Credentials::Missing;
        };
        if let Some(rest) = v.strip_prefix("Bearer ") {
            return Credentials::Bearer(rest.to_string());
        }
        if let Some(rest) = v.strip_prefix("Basic ") {
            if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(rest) {
                if let Ok(s) = String::from_utf8(decoded) {
                    if let Some((username, password)) = s.split_once(':') {
                        return Credentials::Basic {
                            username: username.to_string(),
                            password: password.to_string(),
                        };
                    }
                }
            }
            return Credentials::Missing;
        }
        // 兼容不带 scheme 的裸 token。
        Credentials::Bearer(v.to_string())
    }

    /// 若为 Bearer，返回 token。
    pub fn bearer(&self) -> Option<&str> {
        match self {
            Credentials::Bearer(t) => Some(t),
            _ => None,
        }
    }
}

/// 认证失败原因。
#[derive(Debug, PartialEq, Eq)]
pub enum AuthError {
    /// 未提供凭证。
    Missing,
    /// 凭证无效。
    Invalid,
}

/// 认证提供者抽象。P6 增加 `LdapAuth` 实现即可，trait 签名不变。
pub trait AuthProvider: Send + Sync {
    /// 用给定凭证认证，返回主体或错误。
    fn authenticate(&self, creds: &Credentials) -> Result<Principal, AuthError>;
}

/// 预共享 Bearer token 认证（默认实现）。
#[derive(Clone)]
pub struct TokenAuth {
    token: String,
    principal: String,
}

impl TokenAuth {
    /// 用给定 token 与主体名构造。
    pub fn new(token: impl Into<String>, principal: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            principal: principal.into(),
        }
    }
}

impl fmt::Debug for TokenAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenAuth")
            .field("principal", &self.principal)
            .finish_non_exhaustive()
    }
}

/// 常量时间比较，降低时序侧信道。
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

impl AuthProvider for TokenAuth {
    fn authenticate(&self, creds: &Credentials) -> Result<Principal, AuthError> {
        match creds {
            Credentials::Missing => Err(AuthError::Missing),
            Credentials::Bearer(t) if ct_eq(t.as_bytes(), self.token.as_bytes()) => {
                Ok(Principal::simple(self.principal.clone(), AuthMethod::Token))
            }
            // TokenAuth 只接受 Bearer；Basic 交给 LdapAuth（P6）。
            _ => Err(AuthError::Invalid),
        }
    }
}

/// AD 目录用户信息（AD 同步结果）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryUser {
    /// 用户名。
    pub username: String,
    /// 显示名。
    pub display_name: Option<String>,
    /// 所属组。
    pub groups: Vec<String>,
}

/// 目录后端故障（用于 AD 同步失败上报）。
#[derive(Debug)]
pub struct DirectoryFailure(pub String);

/// 目录后端抽象：LDAP bind + 用户/组拉取。
///
/// 生产实现用 `ldap3` + TLS（同步方法内用 `block_in_place + Handle::block_on` 驱动异步
/// ldap3，与 `SqliteLockSystem` 相同套路）；测试可注入假后端，无需真实 AD。
pub trait DirectoryBackend: Send + Sync {
    /// 用 (username, password) 做 bind，成功返回主体（含 groups）。
    fn bind(&self, username: &str, password: &str) -> Result<Principal, AuthError>;
    /// 拉取用户/组（供 AD 同步写入 users_cache）。
    fn list_users(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure>;
}

/// LDAP / AD 认证：消费 `Credentials::Basic`；`Bearer` 返回 `Invalid`（留给 TokenAuth）。
pub struct LdapAuth {
    backend: Arc<dyn DirectoryBackend>,
}

impl LdapAuth {
    /// 用给定目录后端构造。
    pub fn new(backend: Arc<dyn DirectoryBackend>) -> Self {
        Self { backend }
    }
}

impl fmt::Debug for LdapAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LdapAuth").finish_non_exhaustive()
    }
}

impl AuthProvider for LdapAuth {
    fn authenticate(&self, creds: &Credentials) -> Result<Principal, AuthError> {
        match creds {
            Credentials::Missing => Err(AuthError::Missing),
            Credentials::Basic { username, password } => self.backend.bind(username, password),
            // Bearer 交给 TokenAuth（P6：LdapAuth 不处理 Bearer）。
            Credentials::Bearer(_) => Err(AuthError::Invalid),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_auth_bearer() {
        let a = TokenAuth::new("s3cr3t", "alice");
        assert_eq!(
            a.authenticate(&Credentials::Bearer("s3cr3t".into()))
                .unwrap(),
            Principal {
                username: "alice".into(),
                display_name: None,
                groups: Vec::new(),
                auth_mode: AuthMethod::Token,
            }
        );
        assert_eq!(
            a.authenticate(&Credentials::Bearer("nope".into())),
            Err(AuthError::Invalid)
        );
        assert_eq!(
            a.authenticate(&Credentials::Missing),
            Err(AuthError::Missing)
        );
        // TokenAuth 不接受 Basic（保留给 LdapAuth）。
        assert_eq!(
            a.authenticate(&Credentials::Basic {
                username: "alice".into(),
                password: "s3cr3t".into()
            }),
            Err(AuthError::Invalid)
        );
    }

    #[test]
    fn parse_authorization_header() {
        assert_eq!(
            Credentials::from_authorization(Some("Bearer abc")),
            Credentials::Bearer("abc".into())
        );
        // Basic base64("bob:pw") = Ym9iOnB3
        assert_eq!(
            Credentials::from_authorization(Some("Basic Ym9iOnB3")),
            Credentials::Basic {
                username: "bob".into(),
                password: "pw".into()
            }
        );
        assert_eq!(Credentials::from_authorization(None), Credentials::Missing);
        assert_eq!(
            Credentials::from_authorization(Some("rawtoken")),
            Credentials::Bearer("rawtoken".into())
        );
    }
}

#[cfg(test)]
mod ldap_tests {
    use super::*;
    use std::sync::Arc;

    struct FakeDir;
    impl DirectoryBackend for FakeDir {
        fn bind(&self, username: &str, password: &str) -> Result<Principal, AuthError> {
            if username == "alice" && password == "pw" {
                Ok(Principal {
                    username: "alice".into(),
                    display_name: Some("Alice".into()),
                    groups: vec!["dev".into(), "ops".into()],
                    auth_mode: AuthMethod::Ldap,
                })
            } else {
                Err(AuthError::Invalid)
            }
        }
        fn list_users(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure> {
            Ok(vec![DirectoryUser {
                username: "alice".into(),
                display_name: Some("Alice".into()),
                groups: vec!["dev".into(), "ops".into()],
            }])
        }
    }

    #[test]
    fn ldap_basic_ok_bearer_invalid() {
        let a = LdapAuth::new(Arc::new(FakeDir));
        let p = a
            .authenticate(&Credentials::Basic {
                username: "alice".into(),
                password: "pw".into(),
            })
            .unwrap();
        assert_eq!(p.username, "alice");
        assert_eq!(p.groups, vec!["dev".to_string(), "ops".to_string()]);
        assert_eq!(p.auth_mode, AuthMethod::Ldap);
        // 错误口令
        assert_eq!(
            a.authenticate(&Credentials::Basic {
                username: "alice".into(),
                password: "bad".into()
            }),
            Err(AuthError::Invalid)
        );
        // Bearer 留给 TokenAuth
        assert_eq!(
            a.authenticate(&Credentials::Bearer("tok".into())),
            Err(AuthError::Invalid)
        );
        assert_eq!(
            a.authenticate(&Credentials::Missing),
            Err(AuthError::Missing)
        );
    }
}
