//! 真实 `ldap3` 目录后端（feature = `ldap`）。实现 `DirectoryBackend`，用阻塞 `LdapConn`（sync）。
//!
//! 配置（env）：
//! - `FOLIO_LDAP_URL`（如 `ldaps://dc.corp:636` 或 `ldap://...` + StartTLS 由 URL 决定）
//! - `FOLIO_LDAP_BASE_DN`（如 `DC=corp,DC=example,DC=com`）
//! - `FOLIO_LDAP_BIND_DN` / `FOLIO_LDAP_BIND_PW`（服务账号，用于搜索；AD 可用 UPN）
//! - `FOLIO_LDAP_USER_FILTER`（默认 `(sAMAccountName={user})`）
//! - `FOLIO_LDAP_GROUP_ATTR`（默认 `memberOf`）
//!
//! 行为：bind 时先用服务账号搜索出用户 DN 与组，再用**用户 DN + 口令**做一次 SimpleBind 验证口令；
//! 绝不记录口令。接入 AD 时替换 `directory::build()` 的返回即可（本模块已实现）。

use ldap3::{LdapConn, LdapConnSettings, Scope, SearchEntry};
use std::sync::Arc;

use folio_domain::LdapSettings;
use folio_protocol::{
    AuthError, AuthMethod, DirectoryBackend, DirectoryFailure, DirectoryUser, Principal,
};

/// 真实 LDAP/AD 后端。
#[derive(Clone)]
pub struct Ldap3Backend {
    url: String,
    base_dn: String,
    bind_dn: String,
    bind_pw: String,
    user_filter: String,
    group_attr: String,
    starttls: bool,
    list_filter: String,
}

/// RFC4515 过滤值转义。
fn esc(v: &str) -> String {
    v.replace('\\', "\\5c")
        .replace('*', "\\2a")
        .replace('(', "\\28")
        .replace(')', "\\29")
        .replace('\0', "\\00")
}

impl Ldap3Backend {
    /// 从 `folio.toml [ldap]` 装配；`bind_pw` 缺省回退环境变量。缺 url/base_dn 返回 None。
    pub fn from_settings(s: &LdapSettings) -> Option<Self> {
        if s.url.is_empty() || s.base_dn.is_empty() {
            return None;
        }
        let bind_pw = s
            .bind_pw
            .clone()
            .or_else(|| std::env::var("FOLIO_LDAP_BIND_PW").ok())
            .unwrap_or_default();
        Some(Self {
            url: s.url.clone(),
            base_dn: s.base_dn.clone(),
            bind_dn: s.bind_dn.clone(),
            bind_pw,
            user_filter: s.user_filter.clone(),
            group_attr: s.group_attr.clone(),
            starttls: s.starttls,
            list_filter: s.effective_list_filter(),
        })
    }

    fn conn(&self) -> Result<LdapConn, DirectoryFailure> {
        // 对 ldap:// 可按配置启用 StartTLS（389 端口升级 TLS）。
        let settings = LdapConnSettings::new().set_starttls(self.starttls);
        LdapConn::with_settings(settings, &self.url).map_err(|e| DirectoryFailure(e.to_string()))
    }

    fn service_bind(&self, c: &mut LdapConn) -> Result<(), DirectoryFailure> {
        if self.bind_dn.is_empty() {
            return Ok(()); // 匿名（多数 AD 不允许，配置服务账号更稳）
        }
        c.simple_bind(&self.bind_dn, &self.bind_pw)
            .map_err(|e| DirectoryFailure(e.to_string()))?
            .success()
            .map_err(|e| DirectoryFailure(e.to_string()))?;
        Ok(())
    }
}

impl Ldap3Backend {
    /// 同步 bind 实现（在独立 std 线程上跑，避免在 tokio 运行时内嵌套创建 runtime）。
    fn bind_blocking(&self, username: &str, password: &str) -> Result<Principal, AuthError> {
        // 1) 服务账号搜索用户 DN + 组
        let mut c = self.conn().map_err(|_| AuthError::Invalid)?;
        self.service_bind(&mut c).map_err(|_| AuthError::Invalid)?;
        let filter = self.user_filter.replace("{user}", &esc(username));
        let (rs, _res) = c
            .search(
                &self.base_dn,
                Scope::Subtree,
                &filter,
                ["dn", self.group_attr.as_str()],
            )
            .map_err(|_| AuthError::Invalid)?
            .success()
            .map_err(|_| AuthError::Invalid)?;
        let mut user_dn: Option<String> = None;
        let mut groups: Vec<String> = Vec::new();
        for e in rs {
            let se = SearchEntry::construct(e);
            user_dn = Some(se.dn.clone());
            if let Some(v) = se.attrs.get(&self.group_attr) {
                groups = v.clone();
            }
        }
        let _ = c.unbind();
        let user_dn = user_dn.ok_or(AuthError::Invalid)?;

        // 2) 用“用户 DN + 口令”再做一次 SimpleBind 验证凭证
        let mut uc = self.conn().map_err(|_| AuthError::Invalid)?;
        uc.simple_bind(&user_dn, password)
            .map_err(|_| AuthError::Invalid)?
            .success()
            .map_err(|_| AuthError::Invalid)?;
        let _ = uc.unbind();

        Ok(Principal {
            username: username.to_string(),
            display_name: None,
            groups,
            auth_mode: AuthMethod::Ldap,
        })
    }

    /// 同步 list_users 实现（在独立 std 线程上跑）。
    fn list_users_blocking(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure> {
        let mut c = self.conn()?;
        self.service_bind(&mut c)?;
        let group_attr = self.group_attr.as_str();
        let attr_refs = ["sAMAccountName", "displayName", "cn", group_attr];
        let (rs, _res) = c
            .search(&self.base_dn, Scope::Subtree, &self.list_filter, attr_refs)
            .map_err(|e| DirectoryFailure(e.to_string()))?
            .success()
            .map_err(|e| DirectoryFailure(e.to_string()))?;
        let mut out = Vec::new();
        for e in rs {
            let se = SearchEntry::construct(e);
            let username = se
                .attrs
                .get("sAMAccountName")
                .and_then(|v| v.first().cloned())
                .or_else(|| se.attrs.get("cn").and_then(|v| v.first().cloned()))
                .unwrap_or_else(|| se.dn.clone());
            let display_name = se.attrs.get("displayName").and_then(|v| v.first().cloned());
            let groups = se.attrs.get(&self.group_attr).cloned().unwrap_or_default();
            out.push(DirectoryUser {
                username,
                display_name,
                groups,
            });
        }
        let _ = c.unbind();
        Ok(out)
    }
}

impl DirectoryBackend for Ldap3Backend {
    fn bind(&self, username: &str, password: &str) -> Result<Principal, AuthError> {
        // ldap3 的同步 LdapConn 内部会自建 tokio runtime + block_on；若在 tokio 运行时里直接调用会
        // panic（Cannot start a runtime from within a runtime）。放到独立 std::thread 执行。
        let me = self.clone();
        let u = username.to_string();
        let p = password.to_string();
        std::thread::spawn(move || me.bind_blocking(&u, &p))
            .join()
            .unwrap_or(Err(AuthError::Invalid))
    }

    fn list_users(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure> {
        let me = self.clone();
        std::thread::spawn(move || me.list_users_blocking())
            .join()
            .map_err(|_| DirectoryFailure("ldap worker thread panicked".to_string()))?
    }
}

/// 供 `directory::build()` 使用的装配入口（feature=ldap 时优先真实后端）。
pub fn backend_from_settings(s: &LdapSettings) -> Option<Arc<dyn DirectoryBackend>> {
    Ldap3Backend::from_settings(s).map(|b| Arc::new(b) as Arc<dyn DirectoryBackend>)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bind_from_tokio_runtime_does_not_panic() {
        let b = Ldap3Backend {
            url: "ldap://127.0.0.1:1".to_string(),
            base_dn: "DC=example,DC=com".to_string(),
            bind_dn: String::new(),
            bind_pw: String::new(),
            user_filter: "(sAMAccountName={user})".to_string(),
            group_attr: "memberOf".to_string(),
            starttls: false,
            list_filter: "(objectClass=person)".to_string(),
        };
        // 连不上 → Err（而不是 panic）
        assert!(b.bind("alice", "pw").is_err());
        assert!(b.list_users().is_err());
    }
}
