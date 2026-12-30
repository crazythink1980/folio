//! 每用户隔离（服务端强制）：认证后每个用户只能访问 `/<username>/**`；
//! `admin_users` 中的用户名不受限制。未启用隔离时所有已认证用户可访问任意路径。

use folio_protocol::Principal;

/// 隔离策略（来自 `folio.toml` 的 `isolate_users` / `admin_users`）。
#[derive(Clone, Debug, Default)]
pub struct Authz {
    /// 是否启用每用户隔离。
    pub isolate: bool,
    /// 管理员用户名（大小写不敏感；不受隔离限制）。
    pub admin_users: Vec<String>,
}

impl Authz {
    /// 构造。
    pub fn new(isolate: bool, admin_users: Vec<String>) -> Self {
        Self {
            isolate,
            admin_users,
        }
    }

    /// 是否管理员。
    pub fn is_admin(&self, username: &str) -> bool {
        self.admin_users
            .iter()
            .any(|a| a.eq_ignore_ascii_case(username))
    }

    /// 该主体是否允许访问 `path`（必须位于 `/<username>` 或其下）。
    pub fn allows(&self, principal: &Principal, path: &str) -> bool {
        if !self.isolate || self.is_admin(&principal.username) {
            return true;
        }
        let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
        !first.is_empty() && first.eq_ignore_ascii_case(&principal.username)
    }

    /// 用户根路径 `/<username>`。
    pub fn user_root(&self, principal: &Principal) -> String {
        format!("/{}", principal.username)
    }

    /// `path` 是否恰好是该用户的根（`/alice` 或 `/alice/`）。
    pub fn is_user_root(&self, principal: &Principal, path: &str) -> bool {
        let p = path.trim_end_matches('/');
        p.len() > 1 && p[1..].eq_ignore_ascii_case(&principal.username) && !p[1..].contains('/')
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use folio_protocol::{AuthMethod, Principal};

    fn p(u: &str) -> Principal {
        Principal::simple(u, AuthMethod::Ldap)
    }

    #[test]
    fn isolation_blocks_other_users_and_root() {
        let a = Authz::new(true, vec![]);
        let alice = p("alice");
        assert!(a.allows(&alice, "/alice"));
        assert!(a.allows(&alice, "/alice/a.txt"));
        assert!(a.allows(&alice, "/ALICE/a.txt")); // 大小写不敏感
        assert!(!a.allows(&alice, "/"));
        assert!(!a.allows(&alice, "/bob/a.txt"));
        assert!(!a.allows(&alice, "/alicex/a.txt"));
        assert!(a.is_user_root(&alice, "/alice"));
        assert!(a.is_user_root(&alice, "/alice/"));
        assert!(!a.is_user_root(&alice, "/alice/a.txt"));
        assert!(!a.is_user_root(&alice, "/"));
    }

    #[test]
    fn disabled_or_admin_allows_everything() {
        let off = Authz::new(false, vec![]);
        assert!(off.allows(&p("alice"), "/bob/x"));
        let admin = Authz::new(true, vec!["root".to_string()]);
        assert!(admin.allows(&p("root"), "/bob/x"));
        assert!(!admin.allows(&p("alice"), "/bob/x"));
    }
}
