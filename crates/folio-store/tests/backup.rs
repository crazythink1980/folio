//! 备份 / 恢复演练：对 folio.db 做 `VACUUM INTO` 全量备份，再从备份打开并读取文件列表。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use folio_domain::{BlockHash, ChunkList, ChunkRef, MetadataStore};
use folio_store::SqliteMetadataStore;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!("folio-backup-test-{}-{n}", std::process::id()));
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

fn hash(b: u8) -> BlockHash {
    let mut raw = [0u8; 32];
    raw[0] = b;
    BlockHash::from_bytes(raw)
}

#[tokio::test]
async fn backup_then_restore_reads_file_list() {
    let dir = TempDir::new();
    let db = dir.path().join("folio.db");
    let store = SqliteMetadataStore::open(&db).await.unwrap();

    let file = store.create_file("doc.txt", None, false).await.unwrap();
    let mut cl = ChunkList::new();
    cl.push(ChunkRef::new(hash(1), 0, 100));
    store
        .create_version(file.id, cl, Some("v1".into()))
        .await
        .unwrap();

    // 备份到新目录。
    let restore_dir = dir.path().join("restore");
    std::fs::create_dir_all(&restore_dir).unwrap();
    let dest = restore_dir.join("folio.db");
    store.backup_to(&dest).await.unwrap();
    assert!(dest.exists());

    // 从备份恢复（新目录）打开并读文件列表 + manifest。
    let restored = SqliteMetadataStore::open(&dest).await.unwrap();
    let children = restored.list_children(None).await.unwrap();
    assert!(
        children.iter().any(|f| f.name == "doc.txt"),
        "恢复后可读到文件列表"
    );
    let rf = children.iter().find(|f| f.name == "doc.txt").unwrap();
    let manifest = restored
        .get_manifest(rf.id)
        .await
        .unwrap()
        .expect("manifest");
    assert_eq!(manifest.size, 100);
    assert_eq!(manifest.chunk_list.len(), 1);
}
