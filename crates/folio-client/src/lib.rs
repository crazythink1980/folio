//! folio-client: 同步客户端库（daemon 核心）。
//!
//! 只依赖 `folio-domain` 的模型 + 同步 HTTP API 客户端；**不依赖 folio-store / folio-protocol**。
//! 本地 `sync_state` 使用**独立的** SQLite（与 folio.db 无关）。

pub mod chunk;
pub mod config;
pub mod dto;
pub mod engine;
pub mod http;
pub mod state;

pub use config::Config;
pub use engine::{PullSummary, PushOutcome, pull_dir, pull_file, pull_tree, push_file, scan_local};
pub use http::{CommitOutcome, SyncClient};
pub use state::StateStore;
