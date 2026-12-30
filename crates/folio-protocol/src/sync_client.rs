//! 块级同步客户端 MVP：本地扫描 → FastCDC → 查 missing → 上传缺失块 → 拉远端 manifest
//! → （简化）三方判定 → commit。冲突生成副本；已上传块无需重传（按 hash 去重）。
//!
//! 通过 [`SyncTransport`] 抽象远端；`ServiceTransport` 为进程内直连（测试用），生产可换 HTTP。

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use folio_domain::BoxFuture;

use crate::cdc::StreamingCdc;
use crate::sync::{ChunkRefDto, CommitRequest, Manifest, SyncError, SyncService};

/// 远端同步传输抽象。
pub trait SyncTransport: Send + Sync {
    /// 拉取 manifest。
    fn manifest(
        &self,
        path: &str,
        version: Option<i64>,
    ) -> BoxFuture<'_, Result<Manifest, SyncError>>;
    /// 提交新版本（乐观并发）。
    fn commit(&self, path: &str, req: CommitRequest) -> BoxFuture<'_, Result<i64, SyncError>>;
    /// 查询缺失块。
    fn missing(&self, hashes: &[String]) -> BoxFuture<'_, Result<Vec<String>, SyncError>>;
    /// 上传块。
    fn put_block(&self, hash: &str, bytes: Vec<u8>) -> BoxFuture<'_, Result<bool, SyncError>>;
    /// 下载块。
    fn get_block(&self, hash: &str) -> BoxFuture<'_, Result<Vec<u8>, SyncError>>;
}

/// 进程内传输：直接调用 [`SyncService`]（测试/内嵌用）。
pub struct ServiceTransport {
    svc: Arc<SyncService>,
}

impl ServiceTransport {
    /// 构造。
    pub fn new(svc: Arc<SyncService>) -> Self {
        Self { svc }
    }
}

impl SyncTransport for ServiceTransport {
    fn manifest(
        &self,
        path: &str,
        version: Option<i64>,
    ) -> BoxFuture<'_, Result<Manifest, SyncError>> {
        let svc = self.svc.clone();
        let p = path.to_string();
        Box::pin(async move { svc.manifest(&p, version).await })
    }
    fn commit(&self, path: &str, req: CommitRequest) -> BoxFuture<'_, Result<i64, SyncError>> {
        let svc = self.svc.clone();
        let p = path.to_string();
        Box::pin(async move { svc.commit(&p, &req).await })
    }
    fn missing(&self, hashes: &[String]) -> BoxFuture<'_, Result<Vec<String>, SyncError>> {
        let svc = self.svc.clone();
        let h = hashes.to_vec();
        Box::pin(async move { svc.missing(&h).await })
    }
    fn put_block(&self, hash: &str, bytes: Vec<u8>) -> BoxFuture<'_, Result<bool, SyncError>> {
        let svc = self.svc.clone();
        let h = hash.to_string();
        Box::pin(async move { svc.put_block(&h, &bytes).await })
    }
    fn get_block(&self, hash: &str) -> BoxFuture<'_, Result<Vec<u8>, SyncError>> {
        let svc = self.svc.clone();
        let h = hash.to_string();
        Box::pin(async move { svc.get_block(&h).await })
    }
}

fn io_err(e: std::io::Error) -> SyncError {
    SyncError::Io(e.to_string())
}

fn make_dto(offset: u64, bytes: &[u8]) -> ChunkRefDto {
    ChunkRefDto {
        hash: blake3::hash(bytes).to_hex().to_string(),
        offset,
        length: bytes.len() as u32,
    }
}

/// 本地文件流式分块（不整体读入内存）。
pub fn chunk_file(path: &Path) -> Result<(Vec<ChunkRefDto>, u64), SyncError> {
    let mut f = std::fs::File::open(path).map_err(io_err)?;
    let mut cdc = StreamingCdc::new();
    let mut chunks = Vec::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(io_err)?;
        if n == 0 {
            break;
        }
        for (off, bytes) in cdc.push(&buf[..n]) {
            chunks.push(make_dto(off, &bytes));
        }
    }
    for (off, bytes) in cdc.finish() {
        chunks.push(make_dto(off, &bytes));
    }
    let size = chunks.iter().map(|c| c.length as u64).sum();
    Ok((chunks, size))
}

async fn upload_missing<T: SyncTransport>(
    transport: &T,
    local: &Path,
    chunks: &[ChunkRefDto],
) -> Result<u64, SyncError> {
    let hashes: Vec<String> = chunks.iter().map(|c| c.hash.clone()).collect();
    let missing = transport.missing(&hashes).await?;
    let set: HashSet<String> = missing.into_iter().collect();
    if set.is_empty() {
        return Ok(0);
    }
    let mut f = std::fs::File::open(local).map_err(io_err)?;
    let mut uploaded = 0u64;
    for c in chunks {
        if set.contains(&c.hash) {
            f.seek(SeekFrom::Start(c.offset)).map_err(io_err)?;
            let mut buf = vec![0u8; c.length as usize];
            f.read_exact(&mut buf).map_err(io_err)?;
            transport.put_block(&c.hash, buf).await?;
            uploaded += c.length as u64;
        }
    }
    Ok(uploaded)
}

/// 同步结果状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStatus {
    /// 远端已是最新，无需提交。
    UpToDate,
    /// 已提交新版本。
    Committed,
    /// 发生冲突，已把本地生成冲突副本（远端 master 未被覆盖）。
    ConflictCopy,
}

/// 同步结果。
#[derive(Debug, Clone)]
pub struct SyncOutcome {
    /// 状态。
    pub status: SyncStatus,
    /// 本次实际上传的字节数（仅缺失块）。
    pub uploaded_bytes: u64,
    /// 相关版本号。
    pub version_id: Option<i64>,
    /// 冲突副本路径（若产生）。
    pub conflict_copy: Option<String>,
}

/// 冲突副本命名：`name (conflict from <host> <ts>).ext`。
fn conflict_path(remote: &str, host: &str) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (dir, name) = match remote.rfind('/') {
        Some(i) => (&remote[..=i], &remote[i + 1..]),
        None => ("", remote),
    };
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    format!("{dir}{stem} (conflict from {host} {ts}){ext}")
}

/// 推送本地文件到远端（`base_version` 为客户端上次同步看到的版本号，无则 0）。
///
/// 已上传块按 hash 去重（断点续传：只有服务器缺失的块才上传）。冲突时生成副本、不覆盖。
pub async fn sync_push<T: SyncTransport>(
    transport: &T,
    local: &Path,
    remote: &str,
    base_version: i64,
    hostname: &str,
) -> Result<SyncOutcome, SyncError> {
    let (chunks, _size) = chunk_file(local)?;
    let uploaded = upload_missing(transport, local, &chunks).await?;
    let remote_manifest = transport.manifest(remote, None).await?;

    // 远端无版本 → 首提交。
    if remote_manifest.version_id == 0 {
        let vid = transport
            .commit(
                remote,
                CommitRequest {
                    parent_version: 0,
                    chunk_list: chunks.clone(),
                    delete: false,
                },
            )
            .await?;
        return Ok(SyncOutcome {
            status: SyncStatus::Committed,
            uploaded_bytes: uploaded,
            version_id: Some(vid),
            conflict_copy: None,
        });
    }

    // 内容已一致 → 无需提交。
    if remote_manifest.chunk_list == chunks {
        return Ok(SyncOutcome {
            status: SyncStatus::UpToDate,
            uploaded_bytes: uploaded,
            version_id: Some(remote_manifest.version_id),
            conflict_copy: None,
        });
    }

    // 远端自 base 以来未变 → 快进提交。
    if base_version == remote_manifest.version_id {
        match transport
            .commit(
                remote,
                CommitRequest {
                    parent_version: remote_manifest.version_id,
                    chunk_list: chunks.clone(),
                    delete: false,
                },
            )
            .await
        {
            Ok(vid) => {
                return Ok(SyncOutcome {
                    status: SyncStatus::Committed,
                    uploaded_bytes: uploaded,
                    version_id: Some(vid),
                    conflict_copy: None,
                });
            }
            Err(SyncError::Conflict { .. }) => { /* 并发竞争，转入冲突副本 */ }
            Err(e) => return Err(e),
        }
    }

    // 冲突：本地与远端都相对 base 改动 → 生成冲突副本（远端 master 不被覆盖）。
    let copy = conflict_path(remote, hostname);
    let vid = transport
        .commit(
            &copy,
            CommitRequest {
                parent_version: 0,
                chunk_list: chunks,
                delete: false,
            },
        )
        .await?;
    Ok(SyncOutcome {
        status: SyncStatus::ConflictCopy,
        uploaded_bytes: uploaded,
        version_id: Some(vid),
        conflict_copy: Some(copy),
    })
}

/// 拉取远端最新版本到本地文件（下载缺失块；用于双向同步的 pull 方向）。
/// 返回远端版本号；远端无版本返回 `Ok(None)`。
pub async fn download<T: SyncTransport>(
    transport: &T,
    remote: &str,
    local: &Path,
) -> Result<Option<i64>, SyncError> {
    let m = transport.manifest(remote, None).await?;
    if m.version_id == 0 {
        return Ok(None);
    }
    let mut f = std::fs::File::create(local).map_err(io_err)?;
    for c in &m.chunk_list {
        let bytes = transport.get_block(&c.hash).await?;
        f.seek(SeekFrom::Start(c.offset)).map_err(io_err)?;
        f.write_all(&bytes).map_err(io_err)?;
    }
    Ok(Some(m.version_id))
}
