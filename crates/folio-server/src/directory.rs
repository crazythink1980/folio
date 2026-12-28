//! 目录后端装配：无 AD 环境用 **FakeDirectory**（读 `FOLIO_FAKE_USERS`）测试；
//! 生产用真实 `ldap3` 后端（见 docs/p8-ad.md，实现同一 `DirectoryBackend` trait 即可替换）。
//!
//! `FOLIO_FAKE_USERS` 示例：`alice:pw:dev,ops;bob:pw2:dev`（用户名:口令:组1,组2;...）

use std::collections::HashMap;
use std::sync::Arc;

use folio_domain::LdapSettings;
use folio_protocol::{
    AuthError, AuthMethod, DirectoryBackend, DirectoryFailure, DirectoryUser, Principal,
};

/// 假目录（仅用于无 AD 环境的认证/同步联调）。
pub struct FakeDirectory {
    users: HashMap<String, (String, Vec<String>)>,
}

impl FakeDirectory {
    fn from_env() -> Option<Self> {
        let spec = std::env::var("FOLIO_FAKE_USERS").ok()?;
        let mut users = HashMap::new();
        for entry in spec.split(';') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let mut it = entry.splitn(3, ':');
            let user = it.next().unwrap_or("").trim();
            let pass = it.next().unwrap_or("").trim();
            let groups = it
                .next()
                .unwrap_or("")
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect::<Vec<_>>();
            if !user.is_empty() {
                users.insert(user.to_string(), (pass.to_string(), groups));
            }
        }
        Some(Self { users })
    }
}

impl DirectoryBackend for FakeDirectory {
    fn bind(&self, username: &str, password: &str) -> Result<Principal, AuthError> {
        match self.users.get(username) {
            Some((pw, groups)) if pw == password => Ok(Principal {
                username: username.to_string(),
                display_name: None,
                groups: groups.clone(),
                auth_mode: AuthMethod::Ldap,
            }),
            _ => Err(AuthError::Invalid),
        }
    }

    fn list_users(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure> {
        Ok(self
            .users
            .iter()
            .map(|(u, (_, groups))| DirectoryUser {
                username: u.clone(),
                display_name: None,
                groups: groups.clone(),
            })
            .collect())
    }
}

/// 拒绝一切绑定的后端（`auth_mode=ldap` 但未配置 fake/真后端时的安全默认）。
pub struct DenyDirectory;

impl DirectoryBackend for DenyDirectory {
    fn bind(&self, _u: &str, _p: &str) -> Result<Principal, AuthError> {
        Err(AuthError::Invalid)
    }
    fn list_users(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure> {
        Ok(Vec::new())
    }
}

/// 装配目录后端：有 `FOLIO_FAKE_USERS` → FakeDirectory；否则 DenyDirectory（安全默认）。
/// 生产请用真实 ldap3 后端替换本函数返回值（见 docs/p8-ad.md）。
pub fn build(_ldap: Option<&LdapSettings>) -> Arc<dyn DirectoryBackend> {
    #[cfg(feature = "ldap")]
    if let Some(settings) = _ldap {
        if let Some(b) = crate::directory_ldap::backend_from_settings(settings) {
            tracing::info!("auth_mode=ldap：使用真实 ldap3 后端（来自 folio.toml [ldap]）");
            return b;
        }
    }
    match FakeDirectory::from_env() {
        Some(d) => {
            tracing::warn!("auth_mode=ldap：使用 FakeDirectory（FOLIO_FAKE_USERS）——仅测试用");
            Arc::new(d)
        }
        None => {
            tracing::error!(
                "auth_mode=ldap 但未配置真实 LDAP 后端，也未设 FOLIO_FAKE_USERS；将拒绝所有认证"
            );
            Arc::new(DenyDirectory)
        }
    }
}
