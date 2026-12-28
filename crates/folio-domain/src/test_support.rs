//! 仅测试用的内存块存储：[`InMemoryBlockStore`]。
//!
//! 该模块只在 `cargo test` 时编译（`#[cfg(test)]`），不会进入发布产物。

use std::collections::HashMap;
use std::sync::Mutex;

use crate::{BlockHash, BlockStore, FolioError};

/// 块哈希 -> 内容。独立别名以免触发 `clippy::type_complexity`。
type BlockMap = HashMap<[u8; 32], Vec<u8>>;
/// 加锁后的映射守卫。
type MapGuard<'a> = std::sync::MutexGuard<'a, BlockMap>;

/// 基于 `HashMap + Mutex` 的内存块存储。
#[derive(Default)]
pub struct InMemoryBlockStore {
    map: Mutex<BlockMap>,
}

impl InMemoryBlockStore {
    /// 创建空存储。
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<MapGuard<'_>, FolioError> {
        self.map
            .lock()
            .map_err(|_| FolioError::storage("in-memory store lock poisoned"))
    }
}

impl BlockStore for InMemoryBlockStore {
    fn put(&self, hash: &BlockHash, data: &[u8]) -> Result<bool, FolioError> {
        let mut map = self.lock()?;
        if map.contains_key(hash.as_bytes()) {
            Ok(false)
        } else {
            map.insert(*hash.as_bytes(), data.to_vec());
            Ok(true)
        }
    }

    fn get(&self, hash: &BlockHash) -> Result<Vec<u8>, FolioError> {
        let map = self.lock()?;
        map.get(hash.as_bytes())
            .cloned()
            .ok_or_else(|| FolioError::storage(format!("block not found: {hash}")))
    }

    fn exists(&self, hash: &BlockHash) -> Result<bool, FolioError> {
        let map = self.lock()?;
        Ok(map.contains_key(hash.as_bytes()))
    }

    fn delete(&self, hash: &BlockHash) -> Result<(), FolioError> {
        let mut map = self.lock()?;
        map.remove(hash.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(b: u8) -> BlockHash {
        let mut raw = [0u8; 32];
        raw[0] = b;
        BlockHash::from_bytes(raw)
    }

    #[test]
    fn put_get_exists_delete() {
        let store = InMemoryBlockStore::new();
        let h = hash(0x01);
        assert!(store.put(&h, b"hello").expect("put"));
        assert!(store.exists(&h).expect("exists"));
        assert_eq!(store.get(&h).expect("get"), b"hello");

        // 去重
        assert!(!store.put(&h, b"hello").expect("put again"));

        store.delete(&h).expect("delete");
        assert!(!store.exists(&h).expect("exists after delete"));
        assert!(matches!(store.get(&h), Err(FolioError::Storage(_))));
    }

    #[test]
    fn put_batch_default_impl() {
        let store = InMemoryBlockStore::new();
        let h1 = hash(0x10);
        let h2 = hash(0x11);
        let blocks: Vec<(&BlockHash, &[u8])> = vec![(&h1, b"a"), (&h2, b"b")];

        // 首次批量写入：两个都是新增。
        assert_eq!(store.put_batch(&blocks).expect("batch"), 2);
        // 再次批量写入：全部去重命中，新增 0。
        assert_eq!(store.put_batch(&blocks).expect("batch again"), 0);
        assert_eq!(store.get(&h1).expect("get h1"), b"a");
        assert_eq!(store.get(&h2).expect("get h2"), b"b");
    }
}
