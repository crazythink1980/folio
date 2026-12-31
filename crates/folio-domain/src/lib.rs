//! folio-domain: 领域模型、存储契约（`BlockStore` / `MetadataStore`）、错误类型与配置。
//!
//! 不依赖任何存储 / Web / 数据库 crate，只定义纯领域契约与基础设施类型。

pub mod cdc;
pub mod config;
pub mod error;
pub mod model;
pub mod store;

pub use config::{AuthMode, Config, LdapSettings};
pub use error::FolioError;
pub use model::{BlockHash, ChunkList, ChunkRef, DirEntryInfo, File, FileId, Version, VersionId};
pub use store::{
    BlockStore, BoxFuture, CommitError, MetadataStore, TrashEntry, TreeCommitError,
    TreeCommitOutcome, TreeOp, TreeOpResult,
};

#[cfg(test)]
mod test_support;
