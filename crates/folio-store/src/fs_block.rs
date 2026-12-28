//! `BlockStore` 的文件系统实现（`FsBlockStore`），带 **组提交 fsync**。
//!
//! - 单块 `put`：临时文件 → rename（原子发布），**不立即 fsync**，仅登记父目录；
//! - `put_batch`：批量写 + 末尾对涉及目录**一次**组 fsync；
//! - 后台线程每 50ms 对登记的目录做一次 fsync（合并相邻单块写入）；
//! - 调用方在**提交元数据前**调用 [`BlockStore::sync`]，保证块先持久、元数据后提交。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use folio_domain::{BlockHash, BlockStore, FolioError};

/// 磁盘上的一个块文件（供 GC 使用）。
#[derive(Debug, Clone)]
pub struct BlockFile {
    /// 文件路径。
    pub path: PathBuf,
    /// 由文件名解析出的块哈希。
    pub hash: [u8; 32],
    /// 文件大小。
    pub size: u64,
    /// 最后修改时间。
    pub modified: SystemTime,
}

/// 组提交 fsync 协调器：把并发/相邻写入登记的目录合并成尽量少的 fsync 批次。
struct FsyncGroup {
    state: Mutex<FsyncState>,
    cv: Condvar,
    root: PathBuf,
}

#[derive(Default)]
struct FsyncState {
    pending: HashSet<PathBuf>,
    fsyncing: bool,
}

impl FsyncGroup {
    fn new(root: PathBuf) -> Self {
        Self {
            state: Mutex::new(FsyncState::default()),
            cv: Condvar::new(),
            root,
        }
    }

    /// 登记一个待 fsync 的目录（写入 page cache + rename 后调用）。
    fn register(&self, dir: PathBuf) {
        if let Ok(mut s) = self.state.lock() {
            s.pending.insert(dir);
        }
    }

    /// 组提交：确保“本次调用之前登记的目录”完成一次 fsync。
    ///
    /// 并发调用会合并：一个调用者成为 leader 批量 fsync，其余等待后看到 pending 空即返回，
    /// 从而把大量并发单块写合并为极少的 fsync 次数。
    fn sync(&self) -> Result<(), FolioError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| FolioError::storage("fsync lock poisoned"))?;
        while guard.fsyncing {
            guard = self
                .cv
                .wait(guard)
                .map_err(|_| FolioError::storage("fsync lock poisoned"))?;
        }
        if guard.pending.is_empty() {
            return Ok(());
        }
        guard.pending.clear();
        guard.fsyncing = true;
        drop(guard);
        // 单次 syncfs：一条系统调用刷整个文件系统（数据+目录项），避免逐目录 fsync 的排队。
        // 随机分片下每块一个目录，逐目录 fsync 会导致 leader 串行数百次 → convoy；syncfs 一次搞定。
        if let Ok(f) = File::open(&self.root) {
            use std::os::unix::io::AsRawFd;
            // SAFETY: syncfs 只读取有效 fd 刷盘，无内存安全风险。
            unsafe {
                libc::syncfs(f.as_raw_fd());
            }
        }
        let mut g = self
            .state
            .lock()
            .map_err(|_| FolioError::storage("fsync lock poisoned"))?;
        g.fsyncing = false;
        self.cv.notify_all();
        Ok(())
    }
}

/// 基于本地文件系统的块存储（两级哈希分片 + 原子写 + 组提交 fsync）。
pub struct FsBlockStore {
    root: PathBuf,
    tmp_counter: AtomicU64,
    group: Arc<FsyncGroup>,
    shutdown: Arc<AtomicBool>,
}

impl std::fmt::Debug for FsBlockStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsBlockStore")
            .field("root", &self.root)
            .finish()
    }
}

impl FsBlockStore {
    /// 以 `root` 为根目录创建存储，并启动后台 fsync 线程（50ms 周期）。
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, FolioError> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        let group = Arc::new(FsyncGroup::new(root.clone()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let g2 = group.clone();
        let s2 = shutdown.clone();
        let _ = std::thread::Builder::new()
            .name("folio-block-fsync".to_string())
            .spawn(move || {
                while !s2.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    if s2.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = g2.sync();
                }
            });
        Ok(Self {
            root,
            tmp_counter: AtomicU64::new(0),
            group,
            shutdown,
        })
    }

    /// 块的分片目录：`root/<hex[0..2]>/<hex[2..4]>`。
    fn block_dir(&self, hex: &str) -> PathBuf {
        self.root.join(&hex[0..2]).join(&hex[2..4])
    }

    /// 临时文件路径，与被写入块位于同一目录（保证 rename 原子）。
    fn temp_path(&self, dir: &Path) -> PathBuf {
        let n = self.tmp_counter.fetch_add(1, Ordering::Relaxed);
        dir.join(format!(".tmp-{}-{n}", std::process::id()))
    }

    /// 扫描块根目录，返回所有块文件（解析文件名中的哈希）。
    pub fn scan_block_files(&self) -> std::io::Result<Vec<BlockFile>> {
        let mut out = Vec::new();
        let mut stack = vec![self.root.clone()];
        while let Some(dir) = stack.pop() {
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(_) => continue,
            };
            for entry in rd.flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(ft) if ft.is_dir() => stack.push(path),
                    Ok(ft) if ft.is_file() => {
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        if name.len() != 64 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
                            continue;
                        }
                        let mut hash = [0u8; 32];
                        if parse_hex_32(&name, &mut hash).is_err() {
                            continue;
                        }
                        let meta = match entry.metadata() {
                            Ok(m) => m,
                            Err(_) => continue,
                        };
                        out.push(BlockFile {
                            path,
                            hash,
                            size: meta.len(),
                            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        });
                    }
                    _ => {}
                }
            }
        }
        Ok(out)
    }
}

impl Drop for FsBlockStore {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = self.group.sync();
    }
}

impl BlockStore for FsBlockStore {
    fn put(&self, hash: &BlockHash, data: &[u8]) -> Result<bool, FolioError> {
        let hex = hash.to_hex();
        let dir = self.block_dir(&hex);
        let final_path = dir.join(&hex);
        if final_path.is_file() {
            return Ok(false);
        }
        fs::create_dir_all(&dir)?;
        let tmp = self.temp_path(&dir);
        {
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(data)?;
            // 不在此处 fsync：稍后组提交（put_batch / sync / 后台线程）统一 fsync 目录。
        }
        if commit(&tmp, &final_path)? {
            self.group.register(dir);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn put_batch(&self, blocks: &[(&BlockHash, &[u8])]) -> Result<usize, FolioError> {
        let mut written = 0usize;
        for (hash, data) in blocks {
            if self.put(hash, data)? {
                written += 1;
            }
        }
        // 末尾对涉及目录组 fsync 一次（并发调用会合并）。
        self.group.sync()?;
        Ok(written)
    }

    fn get(&self, hash: &BlockHash) -> Result<Vec<u8>, FolioError> {
        let path = self.block_dir(&hash.to_hex()).join(hash.to_hex());
        match fs::read(path) {
            Ok(v) => Ok(v),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(FolioError::storage(format!("block not found: {hash}")))
            }
            Err(e) => Err(FolioError::Storage(e.to_string())),
        }
    }

    fn exists(&self, hash: &BlockHash) -> Result<bool, FolioError> {
        Ok(self.block_dir(&hash.to_hex()).join(hash.to_hex()).is_file())
    }

    fn delete(&self, hash: &BlockHash) -> Result<(), FolioError> {
        let path = self.block_dir(&hash.to_hex()).join(hash.to_hex());
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(FolioError::Storage(e.to_string())),
        }
    }

    fn usage(&self) -> (u64, u64) {
        match self.scan_block_files() {
            Ok(files) => (
                files.len() as u64,
                files.iter().map(|b| b.size).sum::<u64>(),
            ),
            Err(_) => (0, 0),
        }
    }

    fn sync(&self) -> Result<(), FolioError> {
        self.group.sync()
    }
}

fn parse_hex_32(s: &str, out: &mut [u8; 32]) -> Result<(), ()> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return Err(());
    }
    for i in 0..32 {
        let hi = hex_val(b[i * 2]).ok_or(())?;
        let lo = hex_val(b[i * 2 + 1]).ok_or(())?;
        out[i] = (hi << 4) | lo;
    }
    Ok(())
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// 原子发布：rename 临时文件为最终块。返回 `true` 表示本次发布成功；`false` 表示竞态中
/// 目标已存在（视为已写入）。
fn commit(tmp: &Path, final_path: &Path) -> Result<bool, FolioError> {
    match fs::rename(tmp, final_path) {
        Ok(()) => Ok(true),
        Err(e) => {
            if final_path.is_file() {
                let _ = fs::remove_file(tmp);
                Ok(false)
            } else {
                let _ = fs::remove_file(tmp);
                Err(FolioError::Storage(format!(
                    "rename to {}: {e}",
                    final_path.display()
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64 as TestCounter;
    use std::thread;

    static TEMP_SEQ: TestCounter = TestCounter::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let mut p = std::env::temp_dir();
            p.push(format!(
                "folio-store-test-{tag}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn hash(b: u8) -> BlockHash {
        let mut raw = [0u8; 32];
        raw[0] = b;
        BlockHash::from_bytes(raw)
    }

    #[test]
    fn put_get_roundtrip() {
        let dir = TempDir::new("roundtrip");
        let store = FsBlockStore::new(dir.path()).unwrap();
        let h = hash(0x11);
        assert!(store.put(&h, b"hello folio block").unwrap());
        assert!(store.exists(&h).unwrap());
        store.sync().unwrap();
        assert_eq!(store.get(&h).unwrap(), b"hello folio block");
    }

    #[test]
    fn put_is_deduplicated() {
        let dir = TempDir::new("dedup");
        let store = FsBlockStore::new(dir.path()).unwrap();
        let h = hash(0x22);
        assert!(store.put(&h, b"abc").unwrap());
        assert!(!store.put(&h, b"abc").unwrap());
    }

    #[test]
    fn put_batch_writes_and_syncs() {
        let dir = TempDir::new("batch");
        let store = FsBlockStore::new(dir.path()).unwrap();
        let h1 = hash(0x31);
        let h2 = hash(0x32);
        let blocks: Vec<(&BlockHash, &[u8])> = vec![(&h1, b"one"), (&h2, b"two")];
        assert_eq!(store.put_batch(&blocks).unwrap(), 2);
        // 再次批量：全部去重。
        assert_eq!(store.put_batch(&blocks).unwrap(), 0);
        assert_eq!(store.get(&h1).unwrap(), b"one");
        assert_eq!(store.get(&h2).unwrap(), b"two");
    }

    #[test]
    fn delete_is_idempotent() {
        let dir = TempDir::new("delete");
        let store = FsBlockStore::new(dir.path()).unwrap();
        let h = hash(0x33);
        store.put(&h, b"payload").unwrap();
        store.delete(&h).unwrap();
        assert!(!store.exists(&h).unwrap());
        store.delete(&h).unwrap();
    }

    #[test]
    fn get_missing_returns_storage_error() {
        let dir = TempDir::new("missing");
        let store = FsBlockStore::new(dir.path()).unwrap();
        match store.get(&hash(0x44)) {
            Err(FolioError::Storage(msg)) => assert!(msg.contains("not found"), "msg={msg}"),
            other => panic!("expected Storage error, got {other:?}"),
        }
    }

    #[test]
    fn put_leaves_no_temp_files() {
        let dir = TempDir::new("cleanup");
        let store = FsBlockStore::new(dir.path()).unwrap();
        store.put(&hash(0x55), b"data").unwrap();
        store.sync().unwrap();
        for p in walk(dir.path()) {
            let name = p.file_name().unwrap().to_string_lossy();
            assert!(!name.starts_with(".tmp-"), "遗留临时文件: {name}");
        }
    }

    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = fs::read_dir(&d) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        out.push(p);
                    }
                }
            }
        }
        out
    }

    #[test]
    fn commit_race_fallback_treats_existing_as_success() {
        let dir = TempDir::new("fallback");
        let final_path = dir.path().join("block");
        fs::write(&final_path, b"winner").unwrap();
        let missing_tmp = dir.path().join("does-not-exist");
        assert!(!commit(&missing_tmp, &final_path).unwrap());
        assert_eq!(fs::read(&final_path).unwrap(), b"winner");
    }

    #[test]
    fn commit_errors_when_target_absent() {
        let dir = TempDir::new("commit-err");
        assert!(commit(&dir.path().join("no-tmp"), &dir.path().join("no-final")).is_err());
    }

    #[test]
    fn concurrent_put_same_hash_is_safe() {
        let dir = TempDir::new("concurrent");
        let store = FsBlockStore::new(dir.path()).unwrap();
        let h = hash(0x66);
        let data = vec![7u8; 128 * 1024];
        thread::scope(|s| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let store = &store;
                let data = &data;
                handles.push(s.spawn(move || store.put(&h, data)));
            }
            for handle in handles {
                assert!(handle.join().unwrap().is_ok());
            }
        });
        store.sync().unwrap();
        assert_eq!(store.get(&h).unwrap(), data);
        let mut saw_block = false;
        for p in walk(dir.path()) {
            let name = p.file_name().unwrap().to_string_lossy();
            assert!(!name.starts_with(".tmp-"), "遗留临时文件: {name}");
            if p.extension().is_none() {
                saw_block = true;
            }
        }
        assert!(saw_block);
    }
}
