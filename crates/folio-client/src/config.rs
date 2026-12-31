//! 客户端配置。**口令不写盘**：从环境变量 `FOLIOSYNCD_PASSWORD` 读取
//! （生产可换 OS keyring）；配置文件仅存 token/username 等，保存时 `chmod 600`。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 客户端配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 同步服务端地址（如 `http://host:8082`）。
    pub server_url: String,
    /// Bearer token（与 username/password 二选一）。
    pub token: Option<String>,
    /// 用户名（配合 env 中的口令走 Basic）。
    pub username: Option<String>,
    /// 本地同步目录。
    pub local_dir: PathBuf,
    /// 全量扫描 / pull 周期（秒）。
    pub interval_secs: u64,
    /// 排除模式：无通配符时按子串匹配（如 `~$`、`.tmp`）；含 `*`/`?` 时按通配符匹配（`*` 不跨 `/`，`**` 跨 `/`）。
    pub exclude: Vec<String>,
    /// 只同步这些模式（空 = 全部）。无通配符时匹配同名文件/目录段或路径前缀；含通配符按 glob 匹配。
    pub include: Vec<String>,
    /// 上传限速（字节/秒，0=不限）。
    pub upload_limit_bps: u64,
    /// 下载限速（字节/秒，0=不限）。
    pub download_limit_bps: u64,
    /// 块上传并发（默认 4）。
    pub upload_concurrency: usize,
    /// https 时信任的 CA 证书（PEM 路径；自签时指向服务器证书）。
    pub ca_cert: Option<String>,
    /// 远端根路径（如 `/alice`）。`None` 时：登录后采用服务器返回的 `root`（隔离模式为 `/用户名`），否则 `/`。
    pub remote_root: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server_url: "http://127.0.0.1:8082".to_string(),
            token: None,
            username: None,
            local_dir: PathBuf::from("./folio-sync"),
            interval_secs: 300,
            exclude: vec!["~$".to_string(), ".tmp".to_string(), ".swp".to_string()],
            include: Vec::new(),
            upload_limit_bps: 0,
            download_limit_bps: 0,
            upload_concurrency: 4,
            ca_cert: None,
            remote_root: None,
        }
    }
}

impl Config {
    /// 从 TOML 加载，并在线检查文件权限（含 token 且组/其他可读则告警）。
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
        let cfg: Config = toml::from_str(&text)?;
        cfg.warn_permissions(path);
        Ok(cfg)
    }

    /// 保存到 TOML（**不含口令**），Unix 上 chmod 600。
    pub fn save(path: &Path, cfg: &Config) -> anyhow::Result<()> {
        let text = toml::to_string_pretty(cfg)?;
        std::fs::write(path, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// 口令从环境变量读取（绝不写入配置文件）。
    pub fn password(&self) -> Option<String> {
        std::env::var("FOLIOSYNCD_PASSWORD").ok()
    }

    fn warn_permissions(&self, path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if self.token.is_some() || self.username.is_some() {
                if let Ok(meta) = std::fs::metadata(path) {
                    let mode = meta.permissions().mode() & 0o777;
                    if mode & 0o077 != 0 {
                        eprintln!(
                            "WARN: 配置文件 {} 含凭证且权限 {:o}，建议 chmod 600",
                            path.display(),
                            mode
                        );
                    }
                }
            }
        }
    }
}

/// 用户主目录：`HOME`（Unix）/ `USERPROFILE`（Windows），都没有时退回 `.`。
pub fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USERPROFILE").ok().filter(|s| !s.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_minimal_and_defaults() {
        let cfg: Config =
            toml::from_str("server_url = \"http://x:8082\"\nlocal_dir = \"/tmp/s\"\n").unwrap();
        assert_eq!(cfg.server_url, "http://x:8082");
        assert_eq!(cfg.interval_secs, 300);
        assert_eq!(cfg.upload_concurrency, 4);
        // 口令不在结构体里（不写盘）
        assert!(cfg.password().is_none());
    }
}
