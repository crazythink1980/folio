//! 集成测试：`FsBlockStore` + `SqliteMetadataStore` 的版本生命周期。
//!
//! 流程：写入 10 个块 → 创建版本 → 读取 manifest → 删除版本 → 块仍然存在
//! （块回收由 GC 负责，不在元数据事务中删除）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use folio_domain::{BlockHash, BlockStore, ChunkList, ChunkRef, MetadataStore};
use folio_store::{FsBlockStore, SqliteMetadataStore};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!("folio-integ-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(&p).expect("create temp dir");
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

fn block_hash(i: u8) -> BlockHash {
    let mut raw = [0u8; 32];
    raw[0] = i;
    raw[1] = 0xAA;
    BlockHash::from_bytes(raw)
}

#[tokio::test]
async fn version_lifecycle_keeps_blocks() {
    let dir = TempDir::new();
    let blocks = FsBlockStore::new(dir.path()).expect("open block store");
    let meta = SqliteMetadataStore::open_in_memory()
        .await
        .expect("open metadata store");

    let file = meta
        .create_file("doc.bin", None, false)
        .await
        .expect("create file");

    // 写入 10 个不同大小的块，构建 manifest。
    let mut chunk_list = ChunkList::new();
    let mut offset = 0u64;
    for i in 0..10u8 {
        let len = 1024 * (i as usize + 1); // 1KB .. 10KB
        let data = vec![i; len];
        let h = block_hash(i);
        assert!(blocks.put(&h, &data).expect("put block"), "block {i} new");
        chunk_list.push(ChunkRef::new(h, offset, len as u32));
        offset += len as u64;
    }
    assert_eq!(chunk_list.len(), 10);

    // 创建版本。
    let version = meta
        .create_version(file.id, chunk_list.clone(), Some("v1".to_string()))
        .await
        .expect("create version");
    assert_eq!(version.size, offset);

    // 读取 manifest。
    let manifest = meta
        .get_manifest(file.id)
        .await
        .expect("get manifest")
        .expect("manifest exists");
    assert_eq!(manifest.id, version.id);
    assert_eq!(manifest.chunk_list.len(), 10);
    assert_eq!(manifest.size, offset);
    assert_eq!(manifest.chunk_list, chunk_list);

    // 创建版本后所有块都在。
    for chunk in manifest.chunk_list.iter() {
        assert!(blocks.exists(&chunk.hash).expect("exists"), "block present");
    }

    // 删除版本。
    meta.delete_version(version.id)
        .await
        .expect("delete version");
    assert!(
        meta.get_manifest(file.id)
            .await
            .expect("get manifest")
            .is_none()
    );

    // 关键断言：块仍然存在（GC 负责，不在事务中删除）。
    for chunk in manifest.chunk_list.iter() {
        assert!(
            blocks.exists(&chunk.hash).expect("exists"),
            "block must survive version deletion"
        );
    }
    // 内容仍可读，确认未被误删。
    assert_eq!(
        blocks.get(&block_hash(0)).expect("get block"),
        vec![0u8; 1024]
    );
}
