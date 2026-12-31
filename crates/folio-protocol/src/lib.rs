//! folio-protocol: WebDAV 桥接（`dav-server` 的 `FileSystem` / `LockSystem` 实现）
//! 与块级同步协议（manifest / commit）。
//!
//! 本模块只依赖 `folio-domain` 的契约（`BlockStore` / `MetadataStore`），
//! 具体存储实现由组装层（`folio-server`）注入。

pub mod auth;
pub mod cdc;
pub mod file;
pub mod fs;
pub mod lock;
pub mod session;
pub mod sync;
pub mod sync_client;

pub use auth::{
    AuthError, AuthMethod, AuthProvider, Credentials, DirectoryBackend, DirectoryFailure,
    DirectoryUser, LdapAuth, Principal, TokenAuth,
};
pub use fs::FolioFs;
pub use lock::SqliteLockSystem;
pub use session::{SessionAuth, SessionStore};
pub use sync::{
    ChunkRefDto, CommitRequest, ListEntry, Manifest, MissingRequest, MissingResponse, SyncError,
    SyncService, TreeCommitRequest, TreeOpDto, TreeOpResultDto,
};
pub use sync_client::{SyncOutcome, SyncStatus, SyncTransport, sync_push};

use folio_domain::Config;

/// 初始化 tracing 订阅器（骨架用；重复初始化返回的错误会被忽略）。
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt().with_target(false).try_init();
}

/// 骨架启动：初始化日志并打印配置摘要。**不含业务逻辑**。
pub fn bootstrap(config: &Config) {
    init_tracing();
    tracing::info!(
        listen = %config.listen_addr,
        auth = ?config.auth_mode,
        "folio-protocol bootstrap"
    );
}
