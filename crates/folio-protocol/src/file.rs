//! `dav-server` 的 `DavFile` 实现：
//! - [`ReadFile`]：GET 时按块流式读出（按 chunk 映射到 BlockStore）。
//! - [`WriteFile`]：PUT 时边读边 FastCDC + BLAKE3，块逐块写入 BlockStore；
//!   `flush()` 时才提交元数据（新建用 `create_file_with_version`，已存在用 `create_version`）。

use std::fmt;
use std::io::SeekFrom;
use std::sync::Arc;
use std::time::SystemTime;

use bytes::{Buf, Bytes};
use dav_server::fs::{DavFile, DavMetaData, FsError, FsFuture};
use folio_domain::{BlockHash, BlockStore, ChunkList, ChunkRef, FileId, FolioError, MetadataStore};

use crate::cdc::StreamingCdc;
use crate::fs::FolioMetaData;

/// 把存储错误映射为 dav-server 的 `FsError`。
fn io_to_fs(_e: FolioError) -> FsError {
    FsError::GeneralFailure
}

/// 元数据提交失败：唯一约束冲突 → `Exists`（并发同路径），其余 → 一般失败。
fn commit_err(e: &FolioError) -> FsError {
    match e {
        FolioError::Metadata(m) if m.contains("UNIQUE") || m.contains("constraint") => {
            FsError::Exists
        }
        _ => FsError::GeneralFailure,
    }
}

// ---------------------------------------------------------------------------
// 读取
// ---------------------------------------------------------------------------

/// GET 用：从内容清单逐块读。
pub struct ReadFile {
    blocks: Arc<dyn BlockStore>,
    chunks: ChunkList,
    size: u64,
    pos: u64,
    modified: SystemTime,
}

impl ReadFile {
    /// 构造只读文件句柄。
    pub fn new(
        blocks: Arc<dyn BlockStore>,
        chunks: ChunkList,
        size: u64,
        modified: SystemTime,
    ) -> Self {
        Self {
            blocks,
            chunks,
            size,
            pos: 0,
            modified,
        }
    }
}

impl fmt::Debug for ReadFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadFile")
            .field("size", &self.size)
            .field("pos", &self.pos)
            .finish()
    }
}

impl DavFile for ReadFile {
    fn metadata(&mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let size = self.size;
        let modified = self.modified;
        Box::pin(async move {
            Ok(Box::new(FolioMetaData::new(size, modified, false)) as Box<dyn DavMetaData>)
        })
    }

    fn read_bytes(&mut self, count: usize) -> FsFuture<'_, Bytes> {
        // 同步取块后返回就绪 future。
        let result = (|| -> Result<Bytes, FsError> {
            let end = (self.pos + count as u64).min(self.size);
            if self.pos >= end {
                return Ok(Bytes::new());
            }
            let mut out: Vec<u8> = Vec::with_capacity((end - self.pos) as usize);
            let mut pos = self.pos;
            while pos < end {
                let chunk = self
                    .chunks
                    .iter()
                    .find(|c| {
                        let s = c.offset;
                        let e = c.offset + c.length as u64;
                        pos >= s && pos < e
                    })
                    .copied();
                let Some(c) = chunk else { break };
                let data = self.blocks.get(&c.hash).map_err(io_to_fs)?;
                let chunk_start = c.offset;
                let chunk_end = chunk_start + data.len() as u64;
                let local = (pos - chunk_start) as usize;
                let want = (end.min(chunk_end) - pos) as usize;
                let avail = data.len().saturating_sub(local);
                let take = want.min(avail);
                if take == 0 {
                    break;
                }
                out.extend_from_slice(&data[local..local + take]);
                pos += take as u64;
            }
            self.pos = pos;
            Ok(Bytes::from(out))
        })();
        Box::pin(async move { result })
    }

    fn write_buf(&mut self, _buf: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        Box::pin(async { Err(FsError::NotImplemented) })
    }

    fn write_bytes(&mut self, _buf: Bytes) -> FsFuture<'_, ()> {
        Box::pin(async { Err(FsError::NotImplemented) })
    }

    fn seek(&mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        let (base, delta): (i64, i64) = match pos {
            SeekFrom::Start(n) => (0, n as i64),
            SeekFrom::Current(d) => (self.pos as i64, d),
            SeekFrom::End(d) => (self.size as i64, d),
        };
        let target = base + delta;
        if target < 0 {
            return Box::pin(async { Err(FsError::Forbidden) });
        }
        self.pos = target as u64;
        let p = self.pos;
        Box::pin(async move { Ok(p) })
    }

    fn flush(&mut self) -> FsFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

// ---------------------------------------------------------------------------
// 写入
// ---------------------------------------------------------------------------

/// PUT 目标：新建（需 parent+name）或已存在（需 file_id）。
enum Target {
    New {
        parent: Option<FileId>,
        name: String,
        reserve_key: String,
    },
    Existing {
        file_id: FileId,
    },
}

/// PUT 用：边读边分块写入块存储，`flush()` 提交元数据。
pub struct WriteFile {
    blocks: Arc<dyn BlockStore>,
    meta: Arc<dyn MetadataStore>,
    target: Target,
    cdc: StreamingCdc,
    chunks: ChunkList,
    committed: bool,
    size: u64,
    modified: SystemTime,
}

impl WriteFile {
    /// 新建路径的写句柄（已在打开时预约该路径）。
    pub fn new(
        blocks: Arc<dyn BlockStore>,
        meta: Arc<dyn MetadataStore>,
        parent: Option<FileId>,
        name: String,
        reserve_key: String,
    ) -> Self {
        Self {
            blocks,
            meta,
            target: Target::New {
                parent,
                name,
                reserve_key,
            },
            cdc: StreamingCdc::new(),
            chunks: ChunkList::new(),
            committed: false,
            size: 0,
            modified: SystemTime::now(),
        }
    }

    /// 已存在路径的写句柄（提交为 create_version）。
    pub fn existing(
        blocks: Arc<dyn BlockStore>,
        meta: Arc<dyn MetadataStore>,
        file_id: FileId,
    ) -> Self {
        Self {
            blocks,
            meta,
            target: Target::Existing { file_id },
            cdc: StreamingCdc::new(),
            chunks: ChunkList::new(),
            committed: false,
            size: 0,
            modified: SystemTime::now(),
        }
    }

    fn store_chunk(&mut self, offset: u64, bytes: Vec<u8>) -> Result<(), FsError> {
        let hash = BlockHash::from_bytes(*blake3::hash(&bytes).as_bytes());
        self.blocks.put(&hash, &bytes).map_err(io_to_fs)?;
        self.chunks
            .push(ChunkRef::new(hash, offset, bytes.len() as u32));
        Ok(())
    }

    fn ingest(&mut self, data: &[u8]) -> Result<(), FsError> {
        for (offset, bytes) in self.cdc.push(data) {
            self.store_chunk(offset, bytes)?;
        }
        Ok(())
    }

    async fn commit(&mut self) -> Result<(), FsError> {
        // 收尾剩余缓冲。
        for (offset, bytes) in self.cdc.finish() {
            self.store_chunk(offset, bytes)?;
        }
        // 块先持久（组 fsync）**再**提交元数据事务——避免崩溃后版本引用缺失块。
        self.blocks.sync().map_err(io_to_fs)?;
        let chunk_list = self.chunks.clone();
        match &self.target {
            Target::New {
                parent,
                name,
                reserve_key,
            } => {
                let res = self
                    .meta
                    .create_file_with_version(
                        name,
                        *parent,
                        chunk_list,
                        Some("webdav put".to_string()),
                    )
                    .await;
                let key = reserve_key.clone();
                let _ = self.meta.release_upload(&key).await;
                match res {
                    Ok((_file, version)) => {
                        self.size = version.size;
                        self.committed = true;
                        Ok(())
                    }
                    Err(e) => Err(commit_err(&e)),
                }
            }
            Target::Existing { file_id } => {
                match self
                    .meta
                    .create_version(*file_id, chunk_list, Some("webdav put".to_string()))
                    .await
                {
                    Ok(version) => {
                        self.size = version.size;
                        self.committed = true;
                        Ok(())
                    }
                    Err(e) => Err(commit_err(&e)),
                }
            }
        }
    }
}

impl fmt::Debug for WriteFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteFile")
            .field("committed", &self.committed)
            .field("size", &self.size)
            .finish()
    }
}

impl DavFile for WriteFile {
    fn metadata(&mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let size = self.size;
        let modified = self.modified;
        Box::pin(async move {
            Ok(Box::new(FolioMetaData::new(size, modified, false)) as Box<dyn DavMetaData>)
        })
    }

    fn write_buf(&mut self, mut buf: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        let mut data = Vec::with_capacity(buf.remaining());
        while buf.has_remaining() {
            let chunk = buf.chunk();
            data.extend_from_slice(chunk);
            let n = chunk.len();
            buf.advance(n);
        }
        let r = self.ingest(&data);
        Box::pin(async move { r })
    }

    fn write_bytes(&mut self, buf: Bytes) -> FsFuture<'_, ()> {
        let r = self.ingest(&buf);
        Box::pin(async move { r })
    }

    fn read_bytes(&mut self, _count: usize) -> FsFuture<'_, Bytes> {
        Box::pin(async { Ok(Bytes::new()) })
    }

    fn seek(&mut self, _pos: SeekFrom) -> FsFuture<'_, u64> {
        // 不支持部分/分段写（P3 只做整文件 PUT）。
        Box::pin(async { Err(FsError::NotImplemented) })
    }

    fn flush(&mut self) -> FsFuture<'_, ()> {
        Box::pin(async move { self.commit().await })
    }
}
