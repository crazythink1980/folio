//! 配置加载：`serde` + `toml`，支持文件加载与环境变量覆盖合并。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::FolioError;

/// 认证模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// 无认证（仅本机/可信网络）。
    None,
    /// 本地密码认证。
    #[default]
    Local,
    /// 令牌认证。
    Token,
    /// LDAP / AD 绑定认证（P6）。
    Ldap,
}

impl AuthMode {
    /// 从字符串解析（大小写不敏感），未知取值返回配置错误。
    pub fn parse(s: &str) -> Result<Self, FolioError> {
        match s.to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "local" => Ok(Self::Local),
            "token" => Ok(Self::Token),
            "ldap" => Ok(Self::Ldap),
            other => Err(FolioError::config(format!("unknown auth_mode: {other}"))),
        }
    }
}

/// AD / LDAP 设置（`folio.toml` 的 `[ldap]` 表；`auth_mode="ldap"` 时使用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LdapSettings {
    /// LDAP URL，如 `ldaps://dc01.corp.example.com:636`。
    pub url: String,
    /// 搜索基准 DN，如 `DC=corp,DC=example,DC=com`。
    pub base_dn: String,
    /// 服务账号 DN 或 UPN（只读即可）。
    pub bind_dn: String,
    /// 服务账号口令（`None` 时回退环境变量 `FOLIO_LDAP_BIND_PW`；敏感，建议放在 0600 文件或 env）。
    pub bind_pw: Option<String>,
    /// 用户过滤模板，`{user}` 会被替换并转义。
    pub user_filter: String,
    /// 组属性（AD 用 `memberOf`）。
    pub group_attr: String,
    /// 对 `ldap://` 使用 StartTLS（389 端口 + TLS 升级）。
    pub starttls: bool,
    /// AD 同步列举用户用的过滤器；`None` 时由 `user_filter` 推导（`{user}`→`*`），
    /// 使 `users_cache` 恰好等于“有权认证的本系统用户”。
    pub list_filter: Option<String>,
    /// LDAPS / StartTLS 时信任的 CA 证书（PEM 文件路径；`None` = 用系统信任库）。
    pub ca_cert: Option<String>,
    /// 跳过 TLS 证书校验（**仅测试用**；生产不要开）。
    pub no_tls_verify: bool,
}

impl LdapSettings {
    /// 实际用于 `list_users()` 的过滤器：
    /// 显式 `list_filter` 优先；否则 `(&(objectClass=person)<user_filter 的 {user}→*>)`。
    pub fn effective_list_filter(&self) -> String {
        match &self.list_filter {
            Some(f) if !f.trim().is_empty() => f.clone(),
            _ => format!(
                "(&(objectClass=person){})",
                self.user_filter.replace("{user}", "*")
            ),
        }
    }
}

impl Default for LdapSettings {
    fn default() -> Self {
        Self {
            url: String::new(),
            base_dn: String::new(),
            bind_dn: String::new(),
            bind_pw: None,
            user_filter: "(sAMAccountName={user})".to_string(),
            group_attr: "memberOf".to_string(),
            starttls: false,
            list_filter: None,
            ca_cert: None,
            no_tls_verify: false,
        }
    }
}

/// Folio 运行配置。
///
/// `#[serde(default)]` 允许 TOML 中缺省字段，缺省值见 [`Config::default`]。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 主监听地址，如 `127.0.0.1:8080`。
    pub listen_addr: String,
    /// 数据库 URL（默认单机 SQLite）。
    pub database_url: String,
    /// 块存储根目录。
    pub block_root: PathBuf,
    /// 认证模式。
    pub auth_mode: AuthMode,
    /// Prometheus 指标导出的监听地址。
    pub metrics_addr: String,
    /// Admin HTTP API 监听地址（必须为回环地址；CLI 通过它访问）。
    pub admin_addr: String,
    /// Admin token；`None` 表示未配置（Admin API 拒绝所有请求）。
    pub admin_token: Option<String>,
    /// 同步协议 API 监听地址。
    pub sync_addr: String,
    /// 同步协议 Bearer token；`None` 表示未配置（同步端点拒绝所有请求）。
    pub sync_token: Option<String>,
    /// TLS 证书文件（PEM）。与 `tls_key` 同时设置则三端口启用 TLS（可用企业证书替换）。
    pub tls_cert: Option<String>,
    /// TLS 私钥文件（PEM）。
    pub tls_key: Option<String>,
    /// AD / LDAP 设置（`auth_mode="ldap"` 时使用）。
    pub ldap: Option<LdapSettings>,
    /// 登录会话 token 有效期（秒；ldap 模式）。默认 43200（12h）。
    pub session_ttl_secs: u64,
    /// 每用户隔离：启用后每个认证用户只能访问 `/<username>/**`（WebDAV 与同步 API）。
    pub isolate_users: bool,
    /// 不受隔离限制的管理员用户名列表。
    pub admin_users: Vec<String>,
    /// 回收站保留天数（删除的旧版本超过此天数后由维护任务清理，旧块随后由 GC 回收）。0 = 不自动清理。
    pub trash_retention_days: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:8080".to_string(),
            database_url: "sqlite://folio.db".to_string(),
            block_root: PathBuf::from("./data/blocks"),
            auth_mode: AuthMode::Local,
            metrics_addr: "127.0.0.1:9000".to_string(),
            admin_addr: "127.0.0.1:8081".to_string(),
            admin_token: None,
            sync_addr: "127.0.0.1:8082".to_string(),
            sync_token: None,
            tls_cert: None,
            tls_key: None,
            ldap: None,
            session_ttl_secs: 43_200,
            isolate_users: false,
            admin_users: Vec::new(),
            trash_retention_days: 30,
        }
    }
}

impl Config {
    /// 仅从 TOML 文件加载（不读取环境变量）。
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, FolioError> {
        let path = path.as_ref();
        let text = fs::read_to_string(path)
            .map_err(|e| FolioError::config(format!("read {}: {e}", path.display())))?;
        let cfg: Config = toml::from_str(&text)
            .map_err(|e| FolioError::config(format!("parse {}: {e}", path.display())))?;
        Ok(cfg)
    }

    /// 仅从环境变量加载（以默认值为基线）。
    pub fn from_env() -> Result<Self, FolioError> {
        let mut cfg = Config::default();
        cfg.apply_env()?;
        Ok(cfg)
    }

    /// 从文件加载并叠加环境变量覆盖（文件优先作为基线，环境变量覆盖）。
    pub fn load(path: impl AsRef<Path>) -> Result<Self, FolioError> {
        let mut cfg = Config::from_file(path)?;
        cfg.apply_env()?;
        Ok(cfg)
    }

    /// 把 `FOLIO_*` 环境变量覆盖到当前配置上。
    pub fn apply_env(&mut self) -> Result<(), FolioError> {
        if let Ok(v) = env::var("FOLIO_LISTEN_ADDR") {
            self.listen_addr = v;
        }
        if let Ok(v) = env::var("FOLIO_DATABASE_URL") {
            self.database_url = v;
        }
        if let Ok(v) = env::var("FOLIO_BLOCK_ROOT") {
            self.block_root = PathBuf::from(v);
        }
        if let Ok(v) = env::var("FOLIO_AUTH_MODE") {
            self.auth_mode = AuthMode::parse(&v)?;
        }
        if let Ok(v) = env::var("FOLIO_METRICS_ADDR") {
            self.metrics_addr = v;
        }
        if let Ok(v) = env::var("FOLIO_ADMIN_ADDR") {
            self.admin_addr = v;
        }
        if let Ok(v) = env::var("FOLIO_ADMIN_TOKEN") {
            self.admin_token = Some(v);
        }
        if let Ok(v) = env::var("FOLIO_SYNC_ADDR") {
            self.sync_addr = v;
        }
        if let Ok(v) = env::var("FOLIO_SYNC_TOKEN") {
            self.sync_token = Some(v);
        }
        if let Ok(v) = env::var("FOLIO_TLS_CERT") {
            self.tls_cert = Some(v);
        }
        if let Ok(v) = env::var("FOLIO_TLS_KEY") {
            self.tls_key = Some(v);
        }
        // AD/LDAP：环境变量覆盖 [ldap] 表（任一设置即创建该表）。
        let mut touched = false;
        let mut ldap = self.ldap.clone().unwrap_or_default();
        for (k, set) in [
            ("FOLIO_LDAP_URL", 0u8),
            ("FOLIO_LDAP_BASE_DN", 1),
            ("FOLIO_LDAP_BIND_DN", 2),
            ("FOLIO_LDAP_USER_FILTER", 3),
            ("FOLIO_LDAP_GROUP_ATTR", 4),
        ] {
            if let Ok(v) = env::var(k) {
                touched = true;
                match set {
                    0 => ldap.url = v,
                    1 => ldap.base_dn = v,
                    2 => ldap.bind_dn = v,
                    3 => ldap.user_filter = v,
                    _ => ldap.group_attr = v,
                }
            }
        }
        if let Ok(v) = env::var("FOLIO_LDAP_BIND_PW") {
            touched = true;
            ldap.bind_pw = Some(v);
        }
        if let Ok(v) = env::var("FOLIO_TRASH_RETENTION_DAYS") {
            if let Ok(n) = v.parse::<u64>() {
                self.trash_retention_days = n;
            }
        }
        if let Ok(v) = env::var("FOLIO_ISOLATE_USERS") {
            self.isolate_users =
                matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        if let Ok(v) = env::var("FOLIO_ADMIN_USERS") {
            self.admin_users = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Ok(v) = env::var("FOLIO_SESSION_TTL_SECS") {
            if let Ok(n) = v.parse::<u64>() {
                self.session_ttl_secs = n;
            }
        }
        if let Ok(v) = env::var("FOLIO_LDAP_LIST_FILTER") {
            touched = true;
            ldap.list_filter = Some(v);
        }
        if let Ok(v) = env::var("FOLIO_LDAP_CA_CERT") {
            touched = true;
            ldap.ca_cert = Some(v);
        }
        if let Ok(v) = env::var("FOLIO_LDAP_NO_TLS_VERIFY") {
            touched = true;
            ldap.no_tls_verify =
                matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        if let Ok(v) = env::var("FOLIO_LDAP_STARTTLS") {
            touched = true;
            ldap.starttls = matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        if touched {
            self.ldap = Some(ldap);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_file(contents: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut p = env::temp_dir();
        p.push(format!(
            "folio-config-test-{}-{seq}.toml",
            std::process::id()
        ));
        fs::write(&p, contents).expect("write temp config");
        p
    }

    #[test]
    fn defaults_are_sane() {
        let cfg = Config::default();
        assert_eq!(cfg.listen_addr, "127.0.0.1:8080");
        assert_eq!(cfg.auth_mode, AuthMode::Local);
    }

    #[test]
    fn from_file_reads_and_fills_defaults() {
        // 仅给出部分字段，其余应通过 #[serde(default)] 填充。
        let path = temp_file("listen_addr = \"0.0.0.0:9999\"\nauth_mode = \"token\"\n");
        let cfg = Config::from_file(&path).expect("load config");
        assert_eq!(cfg.listen_addr, "0.0.0.0:9999");
        assert_eq!(cfg.auth_mode, AuthMode::Token);
        // 缺省字段保留默认值。
        assert_eq!(cfg.metrics_addr, "127.0.0.1:9000");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn from_file_reports_parse_error() {
        let path = temp_file("this is = not valid toml =");
        let err = Config::from_file(&path).expect_err("should fail");
        assert!(matches!(err, FolioError::Config(_)));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn auth_mode_parse() {
        assert_eq!(AuthMode::parse("NONE").expect("none"), AuthMode::None);
        assert_eq!(AuthMode::parse("local").expect("local"), AuthMode::Local);
        assert_eq!(AuthMode::parse("Token").expect("token"), AuthMode::Token);
        assert!(AuthMode::parse("bogus").is_err());
    }

    #[test]
    fn ldap_list_filter_default_derived_from_user_filter() {
        let d = LdapSettings::default();
        assert_eq!(
            d.effective_list_filter(),
            "(&(objectClass=person)(sAMAccountName=*))"
        );
        let g = LdapSettings {
            user_filter:
                "(&(sAMAccountName={user})(memberOf:1.2.840.113556.1.4.1941:=CN=folio-users,OU=Groups,DC=corp,DC=example,DC=com))"
                    .to_string(),
            ..LdapSettings::default()
        };
        assert_eq!(
            g.effective_list_filter(),
            "(&(objectClass=person)(&(sAMAccountName=*)(memberOf:1.2.840.113556.1.4.1941:=CN=folio-users,OU=Groups,DC=corp,DC=example,DC=com)))"
        );
        let e = LdapSettings {
            list_filter: Some("(objectClass=user)".to_string()),
            ..LdapSettings::default()
        };
        assert_eq!(e.effective_list_filter(), "(objectClass=user)");
    }

    #[test]
    fn ldap_ca_cert_and_no_tls_verify_parse() {
        let cfg: Config = toml::from_str(
            "[ldap]\nurl = \"ldaps://dc01.corp.example.com:636\"\nbase_dn = \"DC=corp,DC=example,DC=com\"\nca_cert = \"/etc/folio/ca/corp-root-ca.crt\"\nno_tls_verify = true\n",
        )
        .unwrap();
        let l = cfg.ldap.expect("ldap table");
        assert_eq!(l.ca_cert.as_deref(), Some("/etc/folio/ca/corp-root-ca.crt"));
        assert!(l.no_tls_verify);
        assert!(!l.starttls);
    }
}
