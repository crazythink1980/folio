//! 同步协议 DTO（客户端本地定义，与服务端 JSON 契约一致）。

use serde::{Deserialize, Serialize};

/// 块引用（线上格式，hash 为十六进制）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkRefDto {
    /// 块哈希。
    pub hash: String,
    /// 逻辑偏移。
    pub offset: u64,
    /// 长度。
    pub length: u32,
}

/// manifest 响应。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    /// 路径。
    pub path: String,
    /// 版本号（0=无）。
    pub version_id: i64,
    /// 大小。
    pub size: u64,
    /// 块清单。
    pub chunk_list: Vec<ChunkRefDto>,
    /// 是否为删除墓碑。
    #[serde(default)]
    pub deleted: bool,
}

/// commit 请求。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitRequest {
    /// 父版本。
    pub parent_version: i64,
    /// 块清单。
    pub chunk_list: Vec<ChunkRefDto>,
    /// true=提交删除墓碑版本。
    #[serde(default)]
    pub delete: bool,
}

/// blocks/missing 请求。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MissingRequest {
    /// 待查哈希。
    pub hashes: Vec<String>,
}

/// blocks/missing 响应。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MissingResponse {
    /// 缺失哈希。
    pub missing: Vec<String>,
}

/// 目录列举项（`GET /list`）。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ListEntry {
    /// 名称。
    pub name: String,
    /// `file` / `dir`。
    pub kind: String,
    /// 版本号。
    pub version_id: i64,
    /// 大小。
    pub size: u64,
}

/// 目录列举响应。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ListResponse {
    /// 子项。
    pub entries: Vec<ListEntry>,
}

/// 树级提交操作（与服务器 `TreeOpDto` 的 JSON 契约一致）。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TreeOpDto {
    /// 写入/更新文件。
    Put {
        /// 路径。
        path: String,
        /// 块清单。
        chunk_list: Vec<ChunkRefDto>,
        /// 期望当前版本。
        #[serde(default)]
        parent_version: Option<i64>,
        /// 备注。
        #[serde(default)]
        comment: Option<String>,
    },
    /// 删除（墓碑）。
    Delete {
        /// 路径。
        path: String,
        /// 期望当前版本。
        #[serde(default)]
        parent_version: Option<i64>,
    },
    /// 重命名/移动。
    Rename {
        /// 源路径。
        from: String,
        /// 目标路径。
        to: String,
        /// 期望源当前版本。
        #[serde(default)]
        parent_version: Option<i64>,
    },
}

/// 树级 commit 请求。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TreeCommitRequest {
    /// 期望树版本。
    pub parent_tree_version: i64,
    /// 操作列表。
    pub ops: Vec<TreeOpDto>,
}

/// 树级 commit 单项结果。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TreeOpResultDto {
    /// 路径。
    pub path: String,
    /// 版本号。
    pub version_id: i64,
}

/// 树级 commit 响应。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TreeCommitResponse {
    /// 新树版本。
    pub tree_version: i64,
    /// 各操作结果。
    pub results: Vec<TreeOpResultDto>,
}
