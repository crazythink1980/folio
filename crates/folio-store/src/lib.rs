//! folio-store: `BlockStore` 与 `MetadataStore` 的具体实现。
//!
//! - [`FsBlockStore`]：文件系统块存储（两级哈希分片 + 原子写管道）。
//! - [`SqliteMetadataStore`]：SQLite 元数据存储（文件 / 版本 / 清单）。
//!
//! 只依赖 `folio-domain` 的契约，不向上层暴露存储细节。

pub mod fs_block;
pub mod gc;
pub mod sqlite_meta;

pub use fs_block::FsBlockStore;
pub use gc::{GcReport, gc_orphan_blocks};
pub use sqlite_meta::SqliteMetadataStore;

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
        block_root = %config.block_root.display(),
        db = %config.database_url,
        "folio-store bootstrap"
    );
}
