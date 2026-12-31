//! 存储契约：块存储（`BlockStore`）与元数据存储（`MetadataStore`）。
//!
//! 架构边界：`folio-protocol` 等上层只能依赖这些 trait，不得直接使用具体存储类型。

use std::future::Future;
use std::pin::Pin;

use crate::error::FolioError;
use crate::model::{BlockHash, ChunkList, DirEntryInfo, File, FileId, Version, VersionId};

/// `Send` 的装箱 Future，用作异步 trait 方法返回类型（std-only、dyn 兼容）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 回收站条目：`(file_id, path, deleted_at, version_id)`。
pub type TrashEntry = (FileId, String, i64, i64);

/// 树级提交中的单个操作（路径为绝对路径，如 `/sub/a.txt`）。
#[derive(Clone, Debug)]
pub enum TreeOp {
    /// 写入/更新文件内容；`parent_version=Some(v)` 时校验该文件当前版本 == v，否则不校验。
    Put {
        /// 目标路径。
        path: String,
        /// 内容清单。
        chunk_list: ChunkList,
        /// 期望的该文件当前版本（None = 不校验）。
        parent_version: Option<i64>,
        /// 备注。
        comment: Option<String>,
    },
    /// 删除文件（写墓碑版本，不物理删块）。
    Delete {
        /// 目标路径。
        path: String,
        /// 期望的当前版本。
        parent_version: Option<i64>,
    },
    /// 重命名/移动（保留版本与块；目录 rename 为单行更新）。
    Rename {
        /// 源路径。
        from: String,
        /// 目标路径。
        to: String,
        /// 期望的源文件当前版本。
        parent_version: Option<i64>,
    },
}

/// 树级提交单个操作的结果。
#[derive(Clone, Debug)]
pub struct TreeOpResult {
    /// 操作涉及的路径（put/delete 为目标路径，rename 为目标路径）。
    pub path: String,
    /// 操作后的版本号（rename 为源文件的当前版本）。
    pub version_id: i64,
}

/// 树级提交结果：`(新树版本, 各操作结果)`。
pub type TreeCommitOutcome = (i64, Vec<TreeOpResult>);

/// 树级提交错误。
#[derive(Debug)]
pub enum TreeCommitError {
    /// 树版本或某文件版本不匹配（整批未生效）。
    Conflict {
        /// 当前树版本。
        current_tree_version: i64,
        /// 冲突涉及的路径（树版本冲突时为 None）。
        path: Option<String>,
        /// 冲突文件的当前版本。
        current_version: Option<i64>,
    },
    /// 底层存储错误（整批未生效）。
    Other(FolioError),
}

/// 乐观并发提交错误。
#[derive(Debug)]
pub enum CommitError {
    /// `parent_version` 与当前 master 版本不一致；携带当前 master 版本号（无版本为 0）。
    Conflict { current_version: i64 },
    /// 底层存储错误。
    Other(FolioError),
}

/// 块存储抽象（按内容寻址）。
///
/// 错误统一为 [`FolioError::Storage`]。所有块写入必须经由该 trait；
/// `folio-protocol` 不得直接使用 `std::fs`。
///
/// 说明：块存储是本地文件 I/O，保持**同步**接口（由上层在需要时用
/// `spawn_blocking` 调度）；元数据（数据库）则是异步接口，见 [`MetadataStore`]。
pub trait BlockStore: Send + Sync {
    /// 写入一个块。
    ///
    /// 已存在（按哈希去重）返回 `Ok(false)`；真正写入返回 `Ok(true)`。
    fn put(&self, hash: &BlockHash, data: &[u8]) -> Result<bool, FolioError>;

    /// 批量写入一组块。
    ///
    /// 默认实现逐个调用 [`BlockStore::put`]，因此任何实现都自动获得该方法。
    /// 返回本次**新增写入**的块数量；去重命中的块计入跳过
    /// （跳过数 = `blocks.len() - 返回值`）。任一 `put` 失败即整体返回错误，
    /// 此前已写入的块保持有效，调用方可安全重试。
    ///
    /// 具体实现可按后端能力覆盖此方法（如单事务批量提交）以提升吞吐。
    fn put_batch(&self, blocks: &[(&BlockHash, &[u8])]) -> Result<usize, FolioError> {
        let mut written = 0usize;
        for &(hash, data) in blocks {
            if self.put(hash, data)? {
                written += 1;
            }
        }
        Ok(written)
    }

    /// 读取一个块，不存在则返回 `FolioError::Storage`（含 "not found"）。
    fn get(&self, hash: &BlockHash) -> Result<Vec<u8>, FolioError>;

    /// 块是否存在。
    fn exists(&self, hash: &BlockHash) -> Result<bool, FolioError>;

    /// 删除一个块，幂等（不存在也算成功）。
    fn delete(&self, hash: &BlockHash) -> Result<(), FolioError>;

    /// 存储用量 `(块数, 总字节)`（可选；默认未知返回 `(0, 0)`）。
    ///
    /// `FsBlockStore` 覆盖为扫描目录；P7 若变慢可换计数器 + 定期校准。
    fn usage(&self) -> (u64, u64) {
        (0, 0)
    }

    /// 确保此前写入的块已持久化（组提交 fsync）。
    ///
    /// 默认无操作（如内存实现）；`FsBlockStore` 覆盖为把待 fsync 的目录一次性 fsync。
    /// **调用方必须在提交元数据事务之前调用本方法**（块先持久、元数据后提交）。
    fn sync(&self) -> Result<(), FolioError> {
        Ok(())
    }
}

/// 元数据存储抽象（文件 / 版本 / 清单）。
///
/// 采用**异步**接口（返回 [`BoxFuture`]），以便直接用原生 async 的数据库驱动
/// （如 sqlx），无需在实现里用 `spawn_blocking` 包装。错误统一为
/// [`FolioError::Metadata`]。
pub trait MetadataStore: Send + Sync {
    /// 创建一个文件或目录节点。
    fn create_file<'a>(
        &'a self,
        name: &'a str,
        parent: Option<FileId>,
        is_dir: bool,
    ) -> BoxFuture<'a, Result<File, FolioError>>;

    /// 为文件创建一个新版本（提交内容清单）。
    ///
    /// **只写元数据**：不删除、不改动任何旧块，旧块回收由后续 GC 负责。
    fn create_version<'a>(
        &'a self,
        file_id: FileId,
        chunk_list: ChunkList,
        comment: Option<String>,
    ) -> BoxFuture<'a, Result<Version, FolioError>>;

    /// 原子地“创建文件 + 创建它的首个版本”。
    ///
    /// 必须在**单个事务**内完成：要么文件与版本（及其块引用）一起落库，要么都不落库。
    /// 返回新建的 [`File`] 与其首个 [`Version`]。用于上传/导入等“文件名与内容同时产生”
    /// 的场景，避免出现“有文件无版本”或“有版本无文件”的中间态。
    ///
    /// 同样只写元数据、**不删除任何旧块**。
    fn create_file_with_version<'a>(
        &'a self,
        name: &'a str,
        parent: Option<FileId>,
        chunk_list: ChunkList,
        comment: Option<String>,
    ) -> BoxFuture<'a, Result<(File, Version), FolioError>>;

    /// 读取文件当前（最新）版本的 manifest；无版本返回 `Ok(None)`。
    fn get_manifest(&self, file_id: FileId) -> BoxFuture<'_, Result<Option<Version>, FolioError>>;

    /// 列出某目录下的直接子节点；`parent = None` 表示根目录。
    fn list_children(&self, parent: Option<FileId>)
    -> BoxFuture<'_, Result<Vec<File>, FolioError>>;

    /// 删除某个版本（及其块引用）。
    ///
    /// **不删除块本身** —— 块由 GC 根据引用情况回收。幂等。
    fn delete_version(&self, version_id: VersionId) -> BoxFuture<'_, Result<(), FolioError>>;

    /// 乐观并发地提交一个新版本：**仅当**该文件当前 master 版本号等于 `parent_version`
    /// 时才插入新版本（含块引用），否则返回 [`CommitError::Conflict`]。
    ///
    /// 实现须在**单个写事务**（如 SQLite `BEGIN IMMEDIATE`）内完成“校验 + 插入版本 + 插入块引用”，
    /// 保证并发提交只有一个成功、且不会出现半提交版本。
    fn commit_version_cas<'a>(
        &'a self,
        file_id: FileId,
        parent_version: i64,
        chunk_list: ChunkList,
        comment: Option<String>,
    ) -> BoxFuture<'a, Result<Version, CommitError>>;

    /// 列出某文件的全部版本（按 id 升序）。
    fn list_versions(&self, file_id: FileId) -> BoxFuture<'_, Result<Vec<Version>, FolioError>>;

    /// 删除文件/目录行（`files`）。
    ///
    /// 仅删元数据行；子节点、版本行由调用方先行处理或由外键级联。
    /// **不删除任何块**。
    fn delete_file(&self, file_id: FileId) -> BoxFuture<'_, Result<(), FolioError>>;

    /// 移动/重命名一个文件或目录（改 name / parent_id）。用于 WebDAV MOVE。
    fn rename_file<'a>(
        &'a self,
        file_id: FileId,
        new_parent: Option<FileId>,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<File, FolioError>>;

    /// 尝试为一次新建 PUT **预约**路径（并发写同一新路径时用于决出唯一获胜者）。
    ///
    /// 返回 `Ok(true)` 表示预约成功（调用方继续），`Ok(false)` 表示该路径已被
    /// 其它并发上传预约（调用方应返回冲突 409）。预约记录带 TTL，陈旧记录会被清理。
    fn try_reserve_upload<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool, FolioError>>;

    /// 释放之前通过 [`MetadataStore::try_reserve_upload`] 建立的路径预约。
    fn release_upload<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FolioError>>;

    /// 乐观并发地提交一个“删除墓碑版本”（父版本校验通过才写，不物理删除文件与块）。
    /// 返回墓碑版本号；冲突返回 [`CommitError::Conflict`]。
    fn delete_version_cas(
        &self,
        file_id: FileId,
        parent_version: i64,
        comment: Option<String>,
    ) -> BoxFuture<'_, Result<Version, CommitError>>;

    /// 恢复被删除的文件：删除最新墓碑版本，使前一版本重新成为当前版本。
    fn restore_deleted(&self, file_id: FileId) -> BoxFuture<'_, Result<Version, FolioError>>;

    /// 列出回收站（墓碑）条目 `(file_id, path, deleted_at, version_id)`。
    fn list_trash(&self) -> BoxFuture<'_, Result<Vec<TrashEntry>, FolioError>>;

    /// 当前树版本号（每次元数据变更 +1；用于树级 commit 的 `parent_tree_version`）。
    fn tree_version(&self) -> BoxFuture<'_, Result<i64, FolioError>>;

    /// 乐观并发的**树级原子提交**：一个事务内校验 `parent_tree_version` 并应用全部
    /// `ops`（put / delete / rename）；任一失败整批回滚（要么全成功要么全不生效）。
    fn commit_tree_cas(
        &self,
        parent_tree_version: i64,
        ops: Vec<TreeOp>,
    ) -> BoxFuture<'_, Result<TreeCommitOutcome, TreeCommitError>>;

    /// 清理回收站中超过保留期的条目：删除该文件的全部版本（含块引用）与 `files` 行，
    /// 旧块成为孤儿交由 GC 回收。返回清理的文件数。`cutoff_ts` 为 Unix 秒（`deleted_at < cutoff_ts`）。
    fn purge_expired_trash(&self, cutoff_ts: i64) -> BoxFuture<'_, Result<u64, FolioError>>;

    /// 列出某目录的直接子节点，并附带每个文件最新版本的摘要（`version_id` / `size` / `deleted`），
    /// **一次查询完成**（用于 PROPFIND 与同步 `/list`，避免逐文件 `get_manifest` 的 N+1）。
    fn list_children_with_head(
        &self,
        parent: Option<FileId>,
    ) -> BoxFuture<'_, Result<Vec<DirEntryInfo>, FolioError>>;
}
