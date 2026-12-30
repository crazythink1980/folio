//! WebDAV 桥接集成测试：用 `dav_server::DavHandler` 在进程内直接驱动请求，
//! 无需监听端口。覆盖 GET / PUT / PROPFIND / MKCOL / DELETE / MOVE / COPY、
//! 中文路径、并发同路径冲突（409）、以及 DELETE 后块仍在。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use dav_server::DavHandler;
use dav_server::body::Body;
use dav_server::davpath::DavPath;
use dav_server::fs::{DavFileSystem, ReadDirMeta};
use dav_server::ls::DavLockSystem;
use futures_util::StreamExt;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use std::time::Instant;

use bytes::Bytes;
use folio_domain::{BlockHash, BlockStore, ChunkList, ChunkRef, MetadataStore};
use folio_protocol::{FolioFs, SqliteLockSystem};
use folio_store::{FsBlockStore, SqliteMetadataStore};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!("folio-dav-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).expect("temp dir");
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

struct Env {
    blocks: Arc<FsBlockStore>,
    meta: Arc<SqliteMetadataStore>,
    dav: DavHandler,
    _dir: TempDir,
}

async fn setup() -> Env {
    let dir = TempDir::new();
    let blocks = Arc::new(FsBlockStore::new(dir.path()).expect("block store"));
    let meta = Arc::new(SqliteMetadataStore::open_in_memory().await.expect("meta"));
    let lock = SqliteLockSystem::open_in_memory().await.expect("lock");
    let fs = FolioFs::new(
        blocks.clone() as Arc<dyn BlockStore>,
        meta.clone() as Arc<dyn MetadataStore>,
    );
    let dav = DavHandler::builder()
        .filesystem(Box::new(fs))
        .locksystem(Box::new(lock))
        .build_handler();
    Env {
        blocks,
        meta,
        dav,
        _dir: dir,
    }
}

fn request(
    method: &str,
    uri: &str,
    body: Vec<u8>,
    headers: &[(&str, &str)],
) -> Request<Full<Bytes>> {
    let m = Method::from_bytes(method.as_bytes()).expect("method");
    let mut b = Request::builder().method(m).uri(uri);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Full::new(Bytes::from(body))).expect("request")
}

async fn send(dav: &DavHandler, req: Request<Full<Bytes>>) -> Response<Body> {
    dav.handle(req).await
}

async fn body_bytes(res: Response<Body>) -> Vec<u8> {
    BodyExt::collect(res.into_body())
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec()
}

async fn put(dav: &DavHandler, uri: &str, data: &[u8]) -> Response<Body> {
    send(dav, request("PUT", uri, data.to_vec(), &[])).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_get_roundtrip() {
    let env = setup().await;
    let data = b"hello folio webdav";
    let res = put(&env.dav, "/hello.txt", data).await;
    assert!(
        res.status() == StatusCode::CREATED || res.status() == StatusCode::NO_CONTENT,
        "PUT status {}",
        res.status()
    );

    let res = send(&env.dav, request("GET", "/hello.txt", vec![], &[])).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_bytes(res).await, data.to_vec());

    // 元数据：单版本、大小正确。
    let root = env.meta.list_children(None).await.unwrap();
    let file = root.iter().find(|f| f.name == "hello.txt").expect("file");
    let manifest = env
        .meta
        .get_manifest(file.id)
        .await
        .unwrap()
        .expect("manifest");
    assert_eq!(manifest.size, data.len() as u64);
    assert_eq!(manifest.chunk_list.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn put_get_multichunk() {
    let env = setup().await;
    // 6 MiB 伪随机数据，必然切成多个 chunk（P8.3 CDC: 256K/512K/2M）。
    let data: Vec<u8> = (0..6 * 1024 * 1024).map(|i| (i * 31 % 251) as u8).collect();
    let res = put(&env.dav, "/big.bin", &data).await;
    assert!(res.status().is_success(), "PUT {}", res.status());

    let res = send(&env.dav, request("GET", "/big.bin", vec![], &[])).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_bytes(res).await, data, "GET 内容必须与 PUT 一致");

    let root = env.meta.list_children(None).await.unwrap();
    let file = root.iter().find(|f| f.name == "big.bin").unwrap();
    let manifest = env.meta.get_manifest(file.id).await.unwrap().unwrap();
    assert!(manifest.chunk_list.len() > 1, "应切成多个块");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mkcol_propfind_delete() {
    let env = setup().await;
    assert_eq!(
        send(&env.dav, request("MKCOL", "/docs", vec![], &[]))
            .await
            .status(),
        StatusCode::CREATED
    );
    assert!(
        put(&env.dav, "/docs/a.txt", b"aaa")
            .await
            .status()
            .is_success()
    );

    let propfind_body =
        br#"<?xml version="1.0"?><propfind xmlns="DAV:"><allprop/></propfind>"#.to_vec();
    let res = send(
        &env.dav,
        request(
            "PROPFIND",
            "/docs",
            propfind_body,
            &[("Depth", "1"), ("Content-Type", "application/xml")],
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::MULTI_STATUS);
    let body = String::from_utf8_lossy(&body_bytes(res).await).to_string();
    assert!(body.contains("a.txt"), "PROPFIND body should list a.txt");

    // 删文件
    assert_eq!(
        send(&env.dav, request("DELETE", "/docs/a.txt", vec![], &[]))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&env.dav, request("GET", "/docs/a.txt", vec![], &[]))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    // 删目录
    assert_eq!(
        send(&env.dav, request("DELETE", "/docs", vec![], &[]))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn move_and_copy() {
    let env = setup().await;
    assert!(
        put(&env.dav, "/a.txt", b"payload")
            .await
            .status()
            .is_success()
    );

    // COPY a.txt -> b.txt
    let res = send(
        &env.dav,
        request(
            "COPY",
            "/a.txt",
            vec![],
            &[("Destination", "http://localhost/b.txt")],
        ),
    )
    .await;
    assert!(res.status().is_success(), "COPY {}", res.status());
    let res = send(&env.dav, request("GET", "/b.txt", vec![], &[])).await;
    assert_eq!(body_bytes(res).await, b"payload");

    // MOVE b.txt -> c.txt
    let res = send(
        &env.dav,
        request(
            "MOVE",
            "/b.txt",
            vec![],
            &[("Destination", "http://localhost/c.txt")],
        ),
    )
    .await;
    assert!(res.status().is_success(), "MOVE {}", res.status());
    assert_eq!(
        send(&env.dav, request("GET", "/b.txt", vec![], &[]))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let res = send(&env.dav, request("GET", "/c.txt", vec![], &[])).await;
    assert_eq!(body_bytes(res).await, b"payload");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chinese_path_roundtrip() {
    let env = setup().await;
    // "资料/报告.txt" 的百分号编码形式。
    let dir_uri = "/%E8%B5%84%E6%96%99";
    let file_uri = "/%E8%B5%84%E6%96%99/%E6%8A%A5%E5%91%8A.txt";

    assert_eq!(
        send(&env.dav, request("MKCOL", dir_uri, vec![], &[]))
            .await
            .status(),
        StatusCode::CREATED
    );
    assert!(
        put(&env.dav, file_uri, "中文内容".as_bytes())
            .await
            .status()
            .is_success()
    );

    let res = send(&env.dav, request("GET", file_uri, vec![], &[])).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_bytes(res).await, "中文内容".as_bytes().to_vec());

    // 目录名与文件名应被正确解码为中文。
    let root = env.meta.list_children(None).await.unwrap();
    let docs = root
        .iter()
        .find(|f| f.name == "资料")
        .expect("中文目录名解码正确");
    let children = env.meta.list_children(Some(docs.id)).await.unwrap();
    assert!(
        children.iter().any(|f| f.name == "报告.txt"),
        "中文文件名解码正确"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_multiversion_keeps_blocks() {
    let env = setup().await;
    let file = env.meta.create_file("doc.bin", None, false).await.unwrap();

    // 两个版本，各引用一个块。
    let mut v1 = ChunkList::new();
    let h1 = BlockHash::from_bytes([1u8; 32]);
    env.blocks.put(&h1, b"version-one").unwrap();
    v1.push(ChunkRef::new(h1, 0, 11));
    env.meta
        .create_version(file.id, v1, Some("v1".into()))
        .await
        .unwrap();

    let mut v2 = ChunkList::new();
    let h2 = BlockHash::from_bytes([2u8; 32]);
    env.blocks.put(&h2, b"version-two").unwrap();
    v2.push(ChunkRef::new(h2, 0, 11));
    env.meta
        .create_version(file.id, v2, Some("v2".into()))
        .await
        .unwrap();

    assert_eq!(env.meta.list_versions(file.id).await.unwrap().len(), 2);

    // 通过 WebDAV DELETE。
    assert_eq!(
        send(&env.dav, request("DELETE", "/doc.bin", vec![], &[]))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );

    // get_manifest 返回 None，块仍在（GC 负责）。
    assert!(env.meta.get_manifest(file.id).await.unwrap().is_none());
    assert!(env.blocks.exists(&h1).unwrap(), "块 1 应仍在");
    assert!(env.blocks.exists(&h2).unwrap(), "块 2 应仍在");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_put_same_path_conflict_409() {
    let env = setup().await;

    // 预约机制：同一路径只能被一个上传预约（数据库唯一约束）。
    assert!(env.meta.try_reserve_upload("/race.txt").await.unwrap());
    assert!(
        !env.meta.try_reserve_upload("/race.txt").await.unwrap(),
        "第二个预约必须失败"
    );

    // 在预约未释放（模拟另一个并发 PUT 正在进行）时，再 PUT 同路径 → 409。
    let res = put(&env.dav, "/race.txt", b"loser").await;
    assert_eq!(res.status(), StatusCode::CONFLICT, "应返回 409 冲突");

    // 释放后，PUT 成功，且只有一个版本（没有半写入版本）。
    env.meta.release_upload("/race.txt").await.unwrap();
    let res = put(&env.dav, "/race.txt", b"winner").await;
    assert!(res.status().is_success(), "PUT {}", res.status());

    let file = env
        .meta
        .list_children(None)
        .await
        .unwrap()
        .into_iter()
        .find(|f| f.name == "race.txt")
        .unwrap();
    let versions = env.meta.list_versions(file.id).await.unwrap();
    assert_eq!(versions.len(), 1, "只能有一个（完整）版本");
    assert_eq!(versions[0].size, 6); // "winner"
}

/// PROPFIND 大目录（>100 文件）P99 测量：当前是“逐文件 get_manifest”的简单实现。
/// 记录数字供 P7 压测时决定是否优化（例如批量加载 manifest）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn propfind_large_dir_p99() {
    let env = setup().await;
    let dir = env.meta.create_file("bigdir", None, true).await.unwrap();

    let mut cl = ChunkList::new();
    let h = BlockHash::from_bytes([7u8; 32]);
    env.blocks.put(&h, b"x").unwrap();
    cl.push(ChunkRef::new(h, 0, 1));
    for i in 0..200 {
        let f = env
            .meta
            .create_file(&format!("f{i}.txt"), Some(dir.id), false)
            .await
            .unwrap();
        env.meta
            .create_version(f.id, cl.clone(), None)
            .await
            .unwrap();
    }

    let fs = FolioFs::new(
        env.blocks.clone() as Arc<dyn BlockStore>,
        env.meta.clone() as Arc<dyn MetadataStore>,
    );
    let path = DavPath::new("/bigdir").unwrap();

    let mut samples = Vec::new();
    for _ in 0..50 {
        let t0 = Instant::now();
        let mut stream = fs.read_dir(&path, ReadDirMeta::None).await.unwrap();
        let mut n = 0usize;
        while let Some(item) = stream.next().await {
            item.unwrap();
            n += 1;
        }
        assert_eq!(n, 200);
        samples.push(t0.elapsed().as_nanos());
    }
    samples.sort_unstable();
    let p50 = samples[samples.len() / 2];
    let p99 = samples[(samples.len() * 99 / 100).min(samples.len() - 1)];
    println!(
        "PROPFIND read_dir(200 files) P50={:.1}us P99={:.1}us",
        p50 as f64 / 1000.0,
        p99 as f64 / 1000.0
    );
}

/// 过期锁应被懒清理：timeout=0 的锁在下次加锁时被清除，不阻塞新锁。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lock_expires_after_ttl() {
    let lock = SqliteLockSystem::open_in_memory().await.unwrap();
    let p = DavPath::new("/dav/locked.txt").unwrap();
    let l1 = lock.lock(
        &p,
        Some("alice"),
        None,
        Some(std::time::Duration::from_secs(0)),
        false,
        false,
    );
    assert!(l1.is_ok(), "first lock ok");
    // 等待跨过秒边界，使 timeout_at < now（方案 A：加锁时清理过期锁）。
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let l2 = lock.lock(
        &p,
        Some("bob"),
        None,
        Some(std::time::Duration::from_secs(60)),
        false,
        false,
    );
    assert!(
        l2.is_ok(),
        "expired lock must be purged so new lock succeeds"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purge_expired_locks_removes_expired() {
    let lock = SqliteLockSystem::open_in_memory().await.unwrap();
    let p = DavPath::new("/x").unwrap();
    lock.lock(
        &p,
        None,
        None,
        Some(std::time::Duration::from_secs(0)),
        false,
        false,
    )
    .ok();
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let n = lock.purge_expired().await.unwrap();
    assert!(n >= 1, "过期锁应被清理");
}
