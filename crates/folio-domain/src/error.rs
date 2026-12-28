//! Folio 统一错误类型（`thiserror`）。
//!
//! 覆盖五类基础设施故障：Storage / Metadata / Auth / Protocol / Config。

/// Folio 顶层错误。
///
/// 库 crate 使用 `thiserror` 派生 `Display` / `Error`；二进制边界可再包一层 `anyhow`。
#[derive(Debug, thiserror::Error)]
pub enum FolioError {
    /// 块存储故障（读写、fsync、校验等）。
    #[error("storage error: {0}")]
    Storage(String),
    /// 元数据故障（SQLite / 事务等）。
    #[error("metadata error: {0}")]
    Metadata(String),
    /// 认证 / 授权故障。
    #[error("auth error: {0}")]
    Auth(String),
    /// 协议故障（WebDAV / 同步协议）。
    #[error("protocol error: {0}")]
    Protocol(String),
    /// 配置加载 / 解析故障。
    #[error("config error: {0}")]
    Config(String),
}

impl FolioError {
    /// 构造 Storage 错误。
    pub fn storage(msg: impl Into<String>) -> Self {
        Self::Storage(msg.into())
    }
    /// 构造 Metadata 错误。
    pub fn metadata(msg: impl Into<String>) -> Self {
        Self::Metadata(msg.into())
    }

    /// 构造 Auth 错误。
    pub fn auth(msg: impl Into<String>) -> Self {
        Self::Auth(msg.into())
    }

    /// 构造 Protocol 错误。
    pub fn protocol(msg: impl Into<String>) -> Self {
        Self::Protocol(msg.into())
    }

    /// 构造 Config 错误。
    pub fn config(msg: impl Into<String>) -> Self {
        Self::Config(msg.into())
    }
}

/// 底层 `io::Error` 归入 Storage 类（块存储错误统一为 `FolioError::Storage`）。
impl From<std::io::Error> for FolioError {
    fn from(e: std::io::Error) -> Self {
        Self::Storage(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_covers_all_variants() {
        assert_eq!(
            FolioError::storage("disk").to_string(),
            "storage error: disk"
        );
        assert_eq!(FolioError::metadata("tx").to_string(), "metadata error: tx");
        assert_eq!(FolioError::auth("token").to_string(), "auth error: token");
        assert_eq!(
            FolioError::protocol("dav").to_string(),
            "protocol error: dav"
        );
        assert_eq!(FolioError::config("toml").to_string(), "config error: toml");
    }
}
