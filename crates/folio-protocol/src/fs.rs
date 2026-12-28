//! `dav-server` 的 `DavFileSystem` 实现（WebDAV 桥接）。
//!
//! 映射关系：
//! - GET      → `open(read)` → [`crate::file::ReadFile`] 流式读块
//! - PUT      → `open(write)` → [`crate::file::WriteFile`] 流式分块写块
//! - PROPFIND → `metadata` / `read_dir`
//! - MKCOL    → `create_dir`
//! - DELETE   → `remove_file` / `remove_dir`
//! - MOVE     → `rename`
//! - COPY     → `copy`
//!
//! 只依赖 `folio-domain` 的契约（`BlockStore` / `MetadataStore`），不依赖具体实现。

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dav_server::davpath::DavPath;
use dav_server::fs::{
    DavDirEntry, DavFile, DavFileSystem, DavMetaData, FsError, FsFuture, FsStream, OpenOptions,
    ReadDirMeta,
};
use folio_domain::{BlockStore, BoxFuture, File, FileId, FolioError, MetadataStore};

use crate::file::{ReadFile, WriteFile};

/// WebDAV 文件系统：组合块存储与元数据存储两个契约。
#[derive(Clone)]
pub struct FolioFs {
    blocks: Arc<dyn BlockStore>,
    meta: Arc<dyn MetadataStore>,
}

impl FolioFs {
    /// 由块存储与元数据存储构造（二者均为 trait 对象）。
    pub fn new(blocks: Arc<dyn BlockStore>, meta: Arc<dyn MetadataStore>) -> Self {
        Self { blocks, meta }
    }
}

/// 元数据：文件大小 / 修改时间 / 是否目录。
#[derive(Clone, Debug)]
pub struct FolioMetaData {
    size: u64,
    modified: SystemTime,
    is_dir: bool,
}

impl FolioMetaData {
    /// 直接构造。
    pub fn new(size: u64, modified: SystemTime, is_dir: bool) -> Self {
        Self {
            size,
            modified,
            is_dir,
        }
    }

    fn from_file(file: &File, size: u64) -> Self {
        Self {
            size,
            modified: from_unix(file.created_at),
            is_dir: file.is_dir,
        }
    }

    fn dir() -> Self {
        Self {
            size: 0,
            modified: SystemTime::now(),
            is_dir: true,
        }
    }
}

impl DavMetaData for FolioMetaData {
    fn len(&self) -> u64 {
        self.size
    }
    fn modified(&self) -> Result<SystemTime, FsError> {
        Ok(self.modified)
    }
    fn is_dir(&self) -> bool {
        self.is_dir
    }
}

/// 目录项。
struct FolioDirEntry {
    name: Vec<u8>,
    meta: FolioMetaData,
}

impl DavDirEntry for FolioDirEntry {
    fn name(&self) -> Vec<u8> {
        self.name.clone()
    }
    fn metadata(&self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let meta = self.meta.clone();
        Box::pin(async move { Ok(Box::new(meta) as Box<dyn DavMetaData>) })
    }
}

// ---------------------------------------------------------------------------
// 辅助函数
// ---------------------------------------------------------------------------

fn from_unix(secs: i64) -> SystemTime {
    if secs >= 0 {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    } else {
        UNIX_EPOCH
    }
}

/// 把路径字节按 `/` 拆成 UTF-8 段（中文按 UTF-8 处理）。
fn segments(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == b'/')
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// `FolioError` → dav-server `FsError`。
pub(crate) fn fs_err(e: FolioError) -> FsError {
    match &e {
        FolioError::Storage(m) if m.contains("not found") => FsError::NotFound,
        FolioError::Metadata(m) if m.contains("UNIQUE") || m.contains("constraint") => {
            FsError::Exists
        }
        _ => FsError::GeneralFailure,
    }
}

enum Resolved {
    Root,
    Found(File),
    Missing,
}

async fn resolve_node(meta: &dyn MetadataStore, segs: &[String]) -> Result<Resolved, FsError> {
    if segs.is_empty() {
        return Ok(Resolved::Root);
    }
    let mut parent: Option<FileId> = None;
    for (i, seg) in segs.iter().enumerate() {
        let children = meta.list_children(parent).await.map_err(fs_err)?;
        match children.into_iter().find(|f| f.name == *seg) {
            Some(f) => {
                if i + 1 == segs.len() {
                    return Ok(Resolved::Found(f));
                }
                if !f.is_dir {
                    return Ok(Resolved::Missing);
                }
                parent = Some(f.id);
            }
            None => return Ok(Resolved::Missing),
        }
    }
    Ok(Resolved::Missing)
}

/// 解析父目录 id 与最后的名称。
async fn resolve_parent(
    meta: &dyn MetadataStore,
    segs: &[String],
) -> Result<(Option<FileId>, String), FsError> {
    let name = segs.last().ok_or(FsError::Forbidden)?.clone();
    let parent_segs = &segs[..segs.len() - 1];
    let parent = match resolve_node(meta, parent_segs).await? {
        Resolved::Root => None,
        Resolved::Found(f) if f.is_dir => Some(f.id),
        _ => return Err(FsError::NotFound),
    };
    Ok((parent, name))
}

/// 递归删除：先删除子树上所有版本（`delete_version`），最后删 files 行（级联子行）。
/// 顺序固定为“版本先、files 行后”，崩溃时最多留下“版本变少”，不会留下孤儿版本。
async fn delete_tree(meta: &dyn MetadataStore, root: FileId) -> Result<(), FsError> {
    let mut ids = Vec::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        ids.push(id);
        for child in meta.list_children(Some(id)).await.map_err(fs_err)? {
            if child.is_dir {
                stack.push(child.id);
            } else {
                ids.push(child.id);
            }
        }
    }
    for id in &ids {
        for version in meta.list_versions(*id).await.map_err(fs_err)? {
            meta.delete_version(version.id).await.map_err(fs_err)?;
        }
    }
    meta.delete_file(root).await.map_err(fs_err)?;
    Ok(())
}

/// 递归拷贝（块按内容寻址天然共享，不做块复制）。
fn copy_node(
    meta: Arc<dyn MetadataStore>,
    src: File,
    dparent: Option<FileId>,
    dname: String,
) -> BoxFuture<'static, Result<(), FsError>> {
    Box::pin(async move {
        if src.is_dir {
            let dest = meta
                .create_file(&dname, dparent, true)
                .await
                .map_err(fs_err)?;
            for child in meta.list_children(Some(src.id)).await.map_err(fs_err)? {
                let name = child.name.clone();
                copy_node(meta.clone(), child, Some(dest.id), name).await?;
            }
            Ok(())
        } else {
            let version = meta
                .get_manifest(src.id)
                .await
                .map_err(fs_err)?
                .ok_or(FsError::NotFound)?;
            meta.create_file_with_version(
                &dname,
                dparent,
                version.chunk_list,
                Some("webdav copy".to_string()),
            )
            .await
            .map_err(fs_err)?;
            Ok(())
        }
    })
}

async fn open_impl(
    blocks: Arc<dyn BlockStore>,
    meta: Arc<dyn MetadataStore>,
    segs: Vec<String>,
    path_key: String,
    options: OpenOptions,
) -> Result<Box<dyn DavFile>, FsError> {
    if options.write {
        match resolve_node(&*meta, &segs).await? {
            Resolved::Root => Err(FsError::Forbidden),
            Resolved::Found(f) if f.is_dir => Err(FsError::Forbidden),
            Resolved::Found(f) => {
                if options.create_new {
                    return Err(FsError::Exists);
                }
                Ok(Box::new(WriteFile::existing(blocks, meta, f.id)))
            }
            Resolved::Missing => {
                if !options.create {
                    return Err(FsError::NotFound);
                }
                let (parent, name) = resolve_parent(&*meta, &segs).await?;
                // 并发同路径新建：用数据库预约决出唯一获胜者，失败方得到 Exists(→409)。
                if !meta.try_reserve_upload(&path_key).await.map_err(fs_err)? {
                    return Err(FsError::Exists);
                }
                Ok(Box::new(WriteFile::new(
                    blocks, meta, parent, name, path_key,
                )))
            }
        }
    } else {
        match resolve_node(&*meta, &segs).await? {
            Resolved::Found(f) if !f.is_dir => {
                let version = meta
                    .get_manifest(f.id)
                    .await
                    .map_err(fs_err)?
                    .ok_or(FsError::NotFound)?;
                Ok(Box::new(ReadFile::new(
                    blocks,
                    version.chunk_list,
                    version.size,
                    from_unix(f.created_at),
                )))
            }
            _ => Err(FsError::NotFound),
        }
    }
}

impl DavFileSystem for FolioFs {
    fn metadata<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, Box<dyn DavMetaData>> {
        let segs = segments(path.as_bytes());
        let meta = self.meta.clone();
        Box::pin(async move {
            match resolve_node(&*meta, &segs).await? {
                Resolved::Root => Ok(Box::new(FolioMetaData::dir()) as Box<dyn DavMetaData>),
                Resolved::Found(f) => {
                    let size = if f.is_dir {
                        0
                    } else {
                        meta.get_manifest(f.id)
                            .await
                            .map_err(fs_err)?
                            .map(|v| v.size)
                            .unwrap_or(0)
                    };
                    Ok(Box::new(FolioMetaData::from_file(&f, size)) as Box<dyn DavMetaData>)
                }
                Resolved::Missing => Err(FsError::NotFound),
            }
        })
    }

    fn read_dir<'a>(
        &'a self,
        path: &'a DavPath,
        _meta: ReadDirMeta,
    ) -> FsFuture<'a, FsStream<Box<dyn DavDirEntry>>> {
        let segs = segments(path.as_bytes());
        let meta = self.meta.clone();
        Box::pin(async move {
            let parent_id = match resolve_node(&*meta, &segs).await? {
                Resolved::Root => None,
                Resolved::Found(f) if f.is_dir => Some(f.id),
                Resolved::Found(_) => return Err(FsError::Forbidden),
                Resolved::Missing => return Err(FsError::NotFound),
            };
            let children = meta.list_children(parent_id).await.map_err(fs_err)?;
            let mut entries: Vec<Box<dyn DavDirEntry>> = Vec::with_capacity(children.len());
            for f in children {
                // 简单实现：逐文件 get_manifest 求大小（大目录 P99 见验收记录，P7 再优化）。
                let size = if f.is_dir {
                    0
                } else {
                    meta.get_manifest(f.id)
                        .await
                        .map_err(fs_err)?
                        .map(|v| v.size)
                        .unwrap_or(0)
                };
                entries.push(Box::new(FolioDirEntry {
                    name: f.name.clone().into_bytes(),
                    meta: FolioMetaData::from_file(&f, size),
                }));
            }
            let strm = futures_util::stream::iter(entries.into_iter().map(Ok));
            Ok(Box::pin(strm) as FsStream<Box<dyn DavDirEntry>>)
        })
    }

    fn open<'a>(
        &'a self,
        path: &'a DavPath,
        options: OpenOptions,
    ) -> FsFuture<'a, Box<dyn DavFile>> {
        let segs = segments(path.as_bytes());
        let path_key = String::from_utf8_lossy(path.as_bytes()).into_owned();
        let blocks = self.blocks.clone();
        let meta = self.meta.clone();
        Box::pin(async move { open_impl(blocks, meta, segs, path_key, options).await })
    }

    fn create_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        let segs = segments(path.as_bytes());
        let meta = self.meta.clone();
        Box::pin(async move {
            if let Resolved::Found(_) = resolve_node(&*meta, &segs).await? {
                return Err(FsError::Exists);
            }
            let (parent, name) = resolve_parent(&*meta, &segs).await?;
            meta.create_file(&name, parent, true)
                .await
                .map_err(fs_err)?;
            Ok(())
        })
    }

    fn remove_file<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        let segs = segments(path.as_bytes());
        let meta = self.meta.clone();
        Box::pin(async move {
            match resolve_node(&*meta, &segs).await? {
                Resolved::Found(f) if !f.is_dir => delete_tree(&*meta, f.id).await,
                Resolved::Found(_) | Resolved::Root => Err(FsError::Forbidden),
                Resolved::Missing => Err(FsError::NotFound),
            }
        })
    }

    fn remove_dir<'a>(&'a self, path: &'a DavPath) -> FsFuture<'a, ()> {
        let segs = segments(path.as_bytes());
        let meta = self.meta.clone();
        Box::pin(async move {
            match resolve_node(&*meta, &segs).await? {
                Resolved::Found(f) if f.is_dir => delete_tree(&*meta, f.id).await,
                Resolved::Found(_) | Resolved::Root => Err(FsError::Forbidden),
                Resolved::Missing => Err(FsError::NotFound),
            }
        })
    }

    fn rename<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        let fsegs = segments(from.as_bytes());
        let tsegs = segments(to.as_bytes());
        let meta = self.meta.clone();
        Box::pin(async move {
            let src = match resolve_node(&*meta, &fsegs).await? {
                Resolved::Found(f) => f,
                _ => return Err(FsError::NotFound),
            };
            let (parent, name) = resolve_parent(&*meta, &tsegs).await?;
            meta.rename_file(src.id, parent, &name)
                .await
                .map_err(fs_err)?;
            Ok(())
        })
    }

    fn copy<'a>(&'a self, from: &'a DavPath, to: &'a DavPath) -> FsFuture<'a, ()> {
        let fsegs = segments(from.as_bytes());
        let tsegs = segments(to.as_bytes());
        let meta = self.meta.clone();
        Box::pin(async move {
            let src = match resolve_node(&*meta, &fsegs).await? {
                Resolved::Found(f) => f,
                _ => return Err(FsError::NotFound),
            };
            let (parent, name) = resolve_parent(&*meta, &tsegs).await?;
            copy_node(meta, src, parent, name).await
        })
    }
}
