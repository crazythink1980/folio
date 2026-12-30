//! 块级同步 MVP 集成测试（进程内 ServiceTransport + 真实 FsBlockStore/SqliteMetadataStore）。
//!
//! 覆盖：增量传输、断点续传（不重传）、并发 CAS 冲突、冲突副本、拉取。
//! 另有 `#[ignore]` 的 1GiB→改1MB 传输量测试（手动 `--ignored` 运行）。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use folio_domain::{BlockStore, MetadataStore};
use folio_protocol::SyncTransport;
use folio_protocol::sync::{CommitRequest, SyncService};
use folio_protocol::sync_client::{ServiceTransport, SyncStatus, download, sync_push};
use folio_store::{FsBlockStore, SqliteMetadataStore};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!("folio-sync-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Ctx {
    dir: TempDir,
    _svc: Arc<SyncService>,
    transport: ServiceTransport,
}

async fn setup() -> Ctx {
    let dir = TempDir::new();
    let blocks: Arc<dyn BlockStore> =
        Arc::new(FsBlockStore::new(dir.path().join("blocks")).unwrap());
    let meta: Arc<dyn MetadataStore> =
        Arc::new(SqliteMetadataStore::open_in_memory().await.unwrap());
    let svc = Arc::new(SyncService::new(blocks, meta));
    let transport = ServiceTransport::new(svc.clone());
    Ctx {
        dir,
        _svc: svc,
        transport,
    }
}

/// 伪随机确定性字节。
fn fake_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut v = Vec::with_capacity(len);
    for _ in 0..len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.push((x & 0xff) as u8);
    }
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delta_transfer_and_resume() {
    let ctx = setup().await;
    let local = ctx.dir.path().join("f.bin");
    let size = 8 * 1024 * 1024;
    let mut data = fake_bytes(size, 1);
    std::fs::write(&local, &data).unwrap();

    // 首次推送：上传全部（约等于文件大小）。
    let o1 = sync_push(&ctx.transport, &local, "/f.bin", 0, "hostA")
        .await
        .unwrap();
    assert_eq!(o1.status, SyncStatus::Committed);
    assert!(
        o1.uploaded_bytes >= size as u64 - 300 * 1024,
        "首次几乎全传"
    );
    let v1 = o1.version_id.unwrap();

    // 未改动 → UpToDate，上传 0（断点续传/去重）。
    let o2 = sync_push(&ctx.transport, &local, "/f.bin", v1, "hostA")
        .await
        .unwrap();
    assert_eq!(o2.status, SyncStatus::UpToDate);
    assert_eq!(o2.uploaded_bytes, 0);

    // 改中间 256KB → 只上传变化块（含 CDC 边界漂移；P8.3 块大小 256K/512K/2M，远小于 8MB）。
    let start = 3 * 1024 * 1024;
    let new = fake_bytes(256 * 1024, 999);
    data[start..start + new.len()].copy_from_slice(&new);
    std::fs::write(&local, &data).unwrap();
    let o3 = sync_push(&ctx.transport, &local, "/f.bin", v1, "hostA")
        .await
        .unwrap();
    assert_eq!(o3.status, SyncStatus::Committed);
    assert!(
        o3.uploaded_bytes <= 3 * 1024 * 1024,
        "只应上传变化块，实际 {}",
        o3.uploaded_bytes
    );

    // 服务端内容与本地一致。
    let back = ctx.dir.path().join("back.bin");
    download(&ctx.transport, "/f.bin", &back).await.unwrap();
    assert_eq!(std::fs::read(&back).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_commit_cas_one_wins() {
    let ctx = setup().await;
    let local = ctx.dir.path().join("d.bin");
    std::fs::write(&local, fake_bytes(1024 * 1024, 7)).unwrap();
    let o = sync_push(&ctx.transport, &local, "/d.bin", 0, "A")
        .await
        .unwrap();
    let v1 = o.version_id.unwrap();

    let manifest = ctx.transport.manifest("/d.bin", None).await.unwrap();
    let req = CommitRequest {
        parent_version: v1,
        chunk_list: manifest.chunk_list.clone(),
        delete: false,
    };
    // 两个并发 commit，parent 都 = v1 → 只能一个成功。
    let (r1, r2) = tokio::join!(
        ctx.transport.commit("/d.bin", req.clone()),
        ctx.transport.commit("/d.bin", req.clone())
    );
    let oks = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
    let conflicts = [&r1, &r2]
        .iter()
        .filter(|r| matches!(r, Err(folio_protocol::sync::SyncError::Conflict { .. })))
        .count();
    assert_eq!(oks, 1, "恰好一个成功");
    assert_eq!(conflicts, 1, "另一个 409 冲突");
    // 仅新增一个版本（master 从 v1 → v2），无半提交。
    let after = ctx.transport.manifest("/d.bin", None).await.unwrap();
    assert_eq!(after.version_id, v1 + 1, "只应新增一个版本");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflict_creates_copy_not_overwrite() {
    let ctx = setup().await;
    let dir = ctx.dir.path();
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    let c1 = b"base content v1".to_vec();
    std::fs::write(&a, &c1).unwrap();
    std::fs::write(&b, &c1).unwrap();

    // A 首推 v1。
    let oa0 = sync_push(&ctx.transport, &a, "/doc.txt", 0, "A")
        .await
        .unwrap();
    let v1 = oa0.version_id.unwrap();

    // A 基于 v1 改并推送 → v2。
    std::fs::write(&a, b"A changed this").unwrap();
    let oa = sync_push(&ctx.transport, &a, "/doc.txt", v1, "A")
        .await
        .unwrap();
    assert_eq!(oa.status, SyncStatus::Committed);
    let _v2 = oa.version_id.unwrap();

    // B 基于 v1 做不同修改 → 冲突副本（远端 master 不被覆盖）。
    std::fs::write(&b, b"B changed differently").unwrap();
    let ob = sync_push(&ctx.transport, &b, "/doc.txt", v1, "B")
        .await
        .unwrap();
    assert_eq!(ob.status, SyncStatus::ConflictCopy, "应产生冲突副本");
    let copy = ob.conflict_copy.expect("conflict path");

    // 远端原文件仍是 A 的内容（未被 B 覆盖）。
    let orig = dir.join("remote_doc.txt");
    download(&ctx.transport, "/doc.txt", &orig).await.unwrap();
    assert_eq!(std::fs::read(&orig).unwrap(), b"A changed this");

    // 冲突副本包含 B 的内容。
    let cp = dir.join("conflict_copy.txt");
    download(&ctx.transport, &copy, &cp).await.unwrap();
    assert_eq!(std::fs::read(&cp).unwrap(), b"B changed differently");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_downloads_remote() {
    let ctx = setup().await;
    let a = ctx.dir.path().join("up.bin");
    let content = fake_bytes(2 * 1024 * 1024, 42);
    std::fs::write(&a, &content).unwrap();
    sync_push(&ctx.transport, &a, "/up.bin", 0, "A")
        .await
        .unwrap();

    let b = ctx.dir.path().join("down.bin");
    let vid = download(&ctx.transport, "/up.bin", &b).await.unwrap();
    assert!(vid.is_some());
    assert_eq!(std::fs::read(&b).unwrap(), content, "拉取内容一致");
}

// ---- 1GiB → 改 1MB 传输量（手动 `--ignored` 运行；用真实磁盘目录，避免占满 tmpfs） ----

fn workspace_scratch() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop(); // crates/folio-protocol -> crates
    p.pop(); // -> repo root
    p.push(".scratch/p5-gb");
    p
}

fn write_pattern_file(path: &Path, len: u64, seed: u64) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    let mut x = seed | 1;
    let mut written = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    while written < len {
        let n = std::cmp::min(buf.len() as u64, len - written) as usize;
        for b in buf[..n].iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x & 0xff) as u8;
        }
        f.write_all(&buf[..n])?;
        written += n as u64;
    }
    Ok(())
}

fn overwrite_region(path: &Path, offset: u64, len: u64, seed: u64) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut x = seed | 1;
    let mut written = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    while written < len {
        let n = std::cmp::min(buf.len() as u64, len - written) as usize;
        for b in buf[..n].iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = (x & 0xff) as u8;
        }
        f.write_all(&buf[..n])?;
        written += n as u64;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "1GiB 手动验收：cargo test -p folio-protocol --test sync gb_change -- --ignored --nocapture"]
async fn gb_change_1mb_transfer_under_2mb() {
    let base = workspace_scratch();
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let blocks: Arc<dyn BlockStore> = Arc::new(FsBlockStore::new(base.join("blocks")).unwrap());
    let meta: Arc<dyn MetadataStore> = Arc::new(
        SqliteMetadataStore::open(base.join("meta.sqlite"))
            .await
            .unwrap(),
    );
    let svc = Arc::new(SyncService::new(blocks, meta));
    let transport = ServiceTransport::new(svc);

    let local = base.join("big.bin");
    let gib: u64 = 1024 * 1024 * 1024;
    write_pattern_file(&local, gib, 123).unwrap();

    let o1 = sync_push(&transport, &local, "/big.bin", 0, "A")
        .await
        .unwrap();
    println!("首次推送 uploaded={} bytes", o1.uploaded_bytes);
    let v1 = o1.version_id.unwrap();

    // 改前 1MB。
    overwrite_region(&local, 0, 1024 * 1024, 777).unwrap();
    let o2 = sync_push(&transport, &local, "/big.bin", v1, "A")
        .await
        .unwrap();
    println!(
        "改 1MB 后推送 uploaded={} bytes ({:.2} MiB), status={:?}",
        o2.uploaded_bytes,
        o2.uploaded_bytes as f64 / (1024.0 * 1024.0),
        o2.status
    );
    assert!(
        o2.uploaded_bytes <= 2 * 1024 * 1024,
        "1GB 改 1MB 传输应 ≤ 2MB，实际 {}",
        o2.uploaded_bytes
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_block_is_idempotent() {
    let ctx = setup().await;
    let data = b"hello-block".to_vec();
    let h = blake3::hash(&data).to_hex().to_string();
    assert!(
        ctx.transport.put_block(&h, data.clone()).await.unwrap(),
        "首次上传 = 新写入（201）"
    );
    assert!(
        !ctx.transport.put_block(&h, data).await.unwrap(),
        "再次上传 = 已存在（200 幂等）"
    );
}
