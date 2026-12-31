//! 块级同步协议（服务端逻辑）：manifest / commit(CAS) / blocks missing / put block / get block。
//!
//! 只依赖 `folio-domain` 的 `BlockStore` / `MetadataStore` 契约。**不依赖 WebDAV 锁**：
//! 数据正确性由 `commit` 的 `parent_version` 乐观并发校验（`commit_version_cas`）保证。

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use folio_domain::{
    BlockHash, BlockStore, ChunkList, ChunkRef, CommitError, File, FileId, FolioError,
    MetadataStore, TreeCommitError, TreeOp,
};

/// 同步错误。
#[derive(Debug)]
pub enum SyncError {
    /// 资源不存在。
    NotFound,
    /// `parent_version` 与当前 master 冲突；携带当前 master 版本号。
    Conflict { current_version: i64 },
    /// 树级提交冲突（树版本或某文件版本不匹配；整批未生效）。
    TreeConflict {
        current_tree_version: i64,
        path: Option<String>,
        current_version: Option<i64>,
    },
    /// 请求不合法（如哈希格式错、哈希校验失败）。
    BadRequest(String),
    /// 本地 IO 错误。
    Io(String),
    /// 后端存储错误。
    Backend(FolioError),
}

impl From<FolioError> for SyncError {
    fn from(e: FolioError) -> Self {
        SyncError::Backend(e)
    }
}

/// 一个块的引用（线上 DTO，hash 为十六进制）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkRefDto {
    /// 块哈希（64 位十六进制）。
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
    /// 版本号（0 表示尚无版本）。
    pub version_id: i64,
    /// 总大小。
    pub size: u64,
    /// 块清单。
    pub chunk_list: Vec<ChunkRefDto>,
    /// 是否为删除墓碑（对端据此同步删除）。
    #[serde(default)]
    pub deleted: bool,
}

/// commit 请求。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitRequest {
    /// 客户端上次看到的 master 版本号（无版本为 0）。
    pub parent_version: i64,
    /// 新内容清单（delete 时可空）。
    pub chunk_list: Vec<ChunkRefDto>,
    /// 为 true 时把该路径提交为“删除墓碑版本”（需 parent_version 匹配当前 master）。
    #[serde(default)]
    pub delete: bool,
}

/// blocks/missing 请求与响应。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MissingRequest {
    /// 待查询的哈希（十六进制）。
    pub hashes: Vec<String>,
}

/// blocks/missing 响应。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MissingResponse {
    /// 服务器缺失的哈希子集。
    pub missing: Vec<String>,
}

/// 树级提交操作（线上 DTO）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TreeOpDto {
    /// 写入/更新文件。
    Put {
        /// 路径。
        path: String,
        /// 块清单。
        chunk_list: Vec<ChunkRefDto>,
        /// 期望当前版本（可选）。
        #[serde(default)]
        parent_version: Option<i64>,
        /// 备注。
        #[serde(default)]
        comment: Option<String>,
    },
    /// 删除文件（墓碑）。
    Delete {
        /// 路径。
        path: String,
        /// 期望当前版本（可选）。
        #[serde(default)]
        parent_version: Option<i64>,
    },
    /// 重命名/移动。
    Rename {
        /// 源路径。
        from: String,
        /// 目标路径。
        to: String,
        /// 期望源文件当前版本（可选）。
        #[serde(default)]
        parent_version: Option<i64>,
    },
}

/// 树级 commit 请求。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TreeCommitRequest {
    /// 期望的当前树版本。
    pub parent_tree_version: i64,
    /// 操作列表（单事务原子应用）。
    pub ops: Vec<TreeOpDto>,
}

/// 树级 commit 单项结果。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TreeOpResultDto {
    /// 路径。
    pub path: String,
    /// 版本号。
    pub version_id: i64,
}

/// 目录列举项（`GET /list`）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListEntry {
    /// 名称（不含路径）。
    pub name: String,
    /// 类型：`file` / `dir`。
    pub kind: String,
    /// 文件当前版本号（目录为 0）。
    pub version_id: i64,
    /// 文件大小（目录为 0）。
    pub size: u64,
}

fn parse_hex_32(s: &str) -> Result<BlockHash, SyncError> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return Err(SyncError::BadRequest(format!(
            "bad hash length: {}",
            bytes.len()
        )));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_val(bytes[i * 2])?;
        let lo = hex_val(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(BlockHash::from_bytes(out))
}

fn hex_val(b: u8) -> Result<u8, SyncError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(SyncError::BadRequest("bad hex digit".to_string())),
    }
}

fn chunk_to_dto(c: &ChunkRef) -> ChunkRefDto {
    ChunkRefDto {
        hash: c.hash.to_hex(),
        offset: c.offset,
        length: c.length,
    }
}

fn dto_to_chunklist(dtos: &[ChunkRefDto]) -> Result<ChunkList, SyncError> {
    let mut cl = ChunkList::new();
    for d in dtos {
        cl.push(ChunkRef::new(parse_hex_32(&d.hash)?, d.offset, d.length));
    }
    Ok(cl)
}

/// 规范化路径为 `/a/b` 形式（去重斜杠、保证以 `/` 开头）。
fn normalize_path(path: &str) -> String {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    format!("/{}", segs.join("/"))
}

fn segments(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

async fn resolve(meta: &dyn MetadataStore, segs: &[String]) -> Result<Option<File>, SyncError> {
    if segs.is_empty() {
        return Ok(None);
    }
    let mut parent: Option<FileId> = None;
    for (i, seg) in segs.iter().enumerate() {
        let children = meta.list_children(parent).await.map_err(SyncError::from)?;
        match children.into_iter().find(|f| &f.name == seg) {
            Some(f) => {
                if i + 1 == segs.len() {
                    return Ok(Some(f));
                }
                if !f.is_dir {
                    return Ok(None);
                }
                parent = Some(f.id);
            }
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// 解析父目录，**缺失的中间目录自动创建**（用于嵌套新文件提交）。
async fn resolve_parent_create(
    meta: &dyn MetadataStore,
    segs: &[String],
) -> Result<(Option<FileId>, String), SyncError> {
    let name = segs
        .last()
        .ok_or_else(|| SyncError::BadRequest("empty path".to_string()))?
        .clone();
    let mut parent: Option<FileId> = None;
    for seg in &segs[..segs.len() - 1] {
        let children = meta.list_children(parent).await.map_err(SyncError::from)?;
        if let Some(f) = children.into_iter().find(|c| &c.name == seg) {
            if !f.is_dir {
                return Err(SyncError::BadRequest(format!("not a directory: {seg}")));
            }
            parent = Some(f.id);
        } else {
            let dir = meta
                .create_file(seg, parent, true)
                .await
                .map_err(SyncError::from)?;
            parent = Some(dir.id);
        }
    }
    Ok((parent, name))
}

fn is_unique_violation(e: &FolioError) -> bool {
    matches!(e, FolioError::Metadata(m) if m.contains("UNIQUE") || m.contains("constraint"))
}

/// 同步服务：组合块存储与元数据存储。
#[derive(Clone)]
pub struct SyncService {
    blocks: Arc<dyn BlockStore>,
    meta: Arc<dyn MetadataStore>,
}

impl SyncService {
    /// 构造。
    pub fn new(blocks: Arc<dyn BlockStore>, meta: Arc<dyn MetadataStore>) -> Self {
        Self { blocks, meta }
    }

    /// 拉取 manifest（指定版本或当前 master）。
    pub async fn manifest(&self, path: &str, version: Option<i64>) -> Result<Manifest, SyncError> {
        let segs = segments(path);
        match resolve(&*self.meta, &segs).await? {
            None => Ok(Manifest {
                path: path.to_string(),
                version_id: 0,
                size: 0,
                chunk_list: Vec::new(),
                deleted: false,
            }),
            Some(file) => {
                let v = if let Some(vid) = version {
                    self.meta
                        .list_versions(file.id)
                        .await
                        .map_err(SyncError::from)?
                        .into_iter()
                        .find(|v| v.id.0 == vid)
                        .ok_or(SyncError::NotFound)?
                } else {
                    match self
                        .meta
                        .get_manifest(file.id)
                        .await
                        .map_err(SyncError::from)?
                    {
                        Some(v) => v,
                        None => {
                            return Ok(Manifest {
                                path: path.to_string(),
                                version_id: 0,
                                size: 0,
                                chunk_list: Vec::new(),
                                deleted: false,
                            });
                        }
                    }
                };
                Ok(Manifest {
                    path: path.to_string(),
                    version_id: v.id.0,
                    size: v.size,
                    chunk_list: v.chunk_list.iter().map(chunk_to_dto).collect(),
                    deleted: v.deleted,
                })
            }
        }
    }

    /// 乐观并发提交。成功返回新版本号；`parent_version` 与当前 master 不符返回
    /// [`SyncError::Conflict`]。文件不存在且 `parent_version==0` 时创建文件+首版本。
    pub async fn commit(&self, path: &str, req: &CommitRequest) -> Result<i64, SyncError> {
        let segs = segments(path);
        // 块先持久（组 fsync）再提交元数据，保证不丢已提交数据、不引用缺失块。
        self.blocks.sync().map_err(SyncError::from)?;
        if req.delete {
            let file = resolve(&*self.meta, &segs)
                .await?
                .ok_or(SyncError::NotFound)?;
            return match self
                .meta
                .delete_version_cas(file.id, req.parent_version, Some("sync delete".into()))
                .await
            {
                Ok(v) => Ok(v.id.0),
                Err(CommitError::Conflict { current_version }) => {
                    Err(SyncError::Conflict { current_version })
                }
                Err(CommitError::Other(e)) => Err(SyncError::Backend(e)),
            };
        }
        let cl = dto_to_chunklist(&req.chunk_list)?;
        match resolve(&*self.meta, &segs).await? {
            Some(file) => {
                match self
                    .meta
                    .commit_version_cas(file.id, req.parent_version, cl, Some("sync commit".into()))
                    .await
                {
                    Ok(v) => Ok(v.id.0),
                    Err(CommitError::Conflict { current_version }) => {
                        Err(SyncError::Conflict { current_version })
                    }
                    Err(CommitError::Other(e)) => Err(SyncError::Backend(e)),
                }
            }
            None => {
                if req.parent_version != 0 {
                    return Err(SyncError::Conflict { current_version: 0 });
                }
                let (parent, name) = resolve_parent_create(&*self.meta, &segs).await?;
                match self
                    .meta
                    .create_file_with_version(&name, parent, cl, Some("sync commit".into()))
                    .await
                {
                    Ok((_f, v)) => Ok(v.id.0),
                    Err(e) if is_unique_violation(&e) => {
                        Err(SyncError::Conflict { current_version: 0 })
                    }
                    Err(e) => Err(SyncError::Backend(e)),
                }
            }
        }
    }

    /// 当前树版本号。
    pub async fn tree_version(&self) -> Result<i64, SyncError> {
        self.meta.tree_version().await.map_err(SyncError::from)
    }

    /// 树级原子提交：单事务应用全部 ops（put/delete/rename），或整批失败。
    pub async fn commit_tree(
        &self,
        req: &TreeCommitRequest,
    ) -> Result<(i64, Vec<TreeOpResultDto>), SyncError> {
        // 块先持久（组 fsync）再提交元数据，保证不丢已提交数据、不引用缺失块。
        self.blocks.sync().map_err(SyncError::from)?;
        let mut ops = Vec::with_capacity(req.ops.len());
        for o in &req.ops {
            match o {
                TreeOpDto::Put {
                    path,
                    chunk_list,
                    parent_version,
                    comment,
                } => ops.push(TreeOp::Put {
                    path: normalize_path(path),
                    chunk_list: dto_to_chunklist(chunk_list)?,
                    parent_version: *parent_version,
                    comment: comment.clone(),
                }),
                TreeOpDto::Delete {
                    path,
                    parent_version,
                } => ops.push(TreeOp::Delete {
                    path: normalize_path(path),
                    parent_version: *parent_version,
                }),
                TreeOpDto::Rename {
                    from,
                    to,
                    parent_version,
                } => ops.push(TreeOp::Rename {
                    from: normalize_path(from),
                    to: normalize_path(to),
                    parent_version: *parent_version,
                }),
            }
        }
        match self
            .meta
            .commit_tree_cas(req.parent_tree_version, ops)
            .await
        {
            Ok((tv, results)) => Ok((
                tv,
                results
                    .into_iter()
                    .map(|r| TreeOpResultDto {
                        path: r.path,
                        version_id: r.version_id,
                    })
                    .collect(),
            )),
            Err(TreeCommitError::Conflict {
                current_tree_version,
                path,
                current_version,
            }) => Err(SyncError::TreeConflict {
                current_tree_version,
                path,
                current_version,
            }),
            Err(TreeCommitError::Other(e)) => Err(SyncError::Backend(e)),
        }
    }

    /// 返回给定哈希集合中服务器**缺失**的子集。
    pub async fn missing(&self, hashes: &[String]) -> Result<Vec<String>, SyncError> {
        let mut missing = Vec::new();
        for h in hashes {
            let hash = parse_hex_32(h)?;
            if !self.blocks.exists(&hash).map_err(SyncError::from)? {
                missing.push(h.clone());
            }
        }
        Ok(missing)
    }

    /// 上传一个块（校验 BLAKE3 与声明哈希一致后落库）。
    ///
    /// 返回 `true` 表示本次**新写入**（HTTP 201），`false` 表示块已存在（幂等，HTTP 200）。
    pub async fn put_block(&self, hash_hex: &str, bytes: &[u8]) -> Result<bool, SyncError> {
        let expected = parse_hex_32(hash_hex)?;
        let actual = BlockHash::from_bytes(*blake3::hash(bytes).as_bytes());
        if actual.as_bytes() != expected.as_bytes() {
            return Err(SyncError::BadRequest("hash mismatch".to_string()));
        }
        let existed = self.blocks.exists(&actual).map_err(SyncError::from)?;
        self.blocks.put(&actual, bytes).map_err(SyncError::from)?;
        Ok(!existed)
    }

    /// 读取一个块（供断点续传/拉取）。
    pub async fn get_block(&self, hash_hex: &str) -> Result<Vec<u8>, SyncError> {
        let hash = parse_hex_32(hash_hex)?;
        self.blocks.get(&hash).map_err(|_| SyncError::NotFound)
    }

    /// 确保目录存在（逐级创建缺失目录；已存在则跳过）。用于每用户隔离时自动创建用户根目录。
    pub async fn ensure_dir(&self, path: &str) -> Result<(), SyncError> {
        let segs = segments(path);
        let mut parent: Option<FileId> = None;
        for seg in &segs {
            let children = self
                .meta
                .list_children(parent)
                .await
                .map_err(SyncError::from)?;
            if let Some(f) = children.into_iter().find(|c| &c.name == seg) {
                if !f.is_dir {
                    return Err(SyncError::BadRequest(format!("not a directory: {seg}")));
                }
                parent = Some(f.id);
            } else {
                let d = self
                    .meta
                    .create_file(seg, parent, true)
                    .await
                    .map_err(SyncError::from)?;
                parent = Some(d.id);
            }
        }
        Ok(())
    }

    /// 列举目录直接子项（`GET /list`）。`path` 为 `/` 表示根。
    ///
    /// 第一版仅返回**直接子项**（`depth` 暂只支持 1）；子目录递归待后续。
    pub async fn list(&self, path: &str, _depth: u32) -> Result<Vec<ListEntry>, SyncError> {
        let segs = segments(path);
        let dir_id = if segs.is_empty() {
            None // 根目录
        } else {
            match resolve(&*self.meta, &segs).await? {
                Some(f) if f.is_dir => Some(f.id),
                Some(_) => {
                    return Err(SyncError::BadRequest("path is not a directory".to_string()));
                }
                None => return Err(SyncError::NotFound),
            }
        };
        let children = self
            .meta
            .list_children(dir_id)
            .await
            .map_err(SyncError::from)?;
        let mut out = Vec::with_capacity(children.len());
        for c in children {
            if c.is_dir {
                out.push(ListEntry {
                    name: c.name,
                    kind: "dir".to_string(),
                    version_id: 0,
                    size: 0,
                });
            } else {
                match self
                    .meta
                    .get_manifest(c.id)
                    .await
                    .map_err(SyncError::from)?
                {
                    Some(v) if !v.deleted => out.push(ListEntry {
                        name: c.name,
                        kind: "file".to_string(),
                        version_id: v.id.0,
                        size: v.size,
                    }),
                    _ => {}
                }
            }
        }
        Ok(out)
    }

    /// 恢复回收站中被删除的文件（删除最新墓碑版本，旧块仍在）。
    pub async fn restore(&self, path: &str) -> Result<i64, SyncError> {
        let segs = segments(path);
        let file = resolve(&*self.meta, &segs)
            .await?
            .ok_or(SyncError::NotFound)?;
        let v = self
            .meta
            .restore_deleted(file.id)
            .await
            .map_err(SyncError::from)?;
        Ok(v.id.0)
    }
}
