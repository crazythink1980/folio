//! 领域模型：块哈希、文件 / 版本、块引用与内容清单（manifest）。
//!
//! 纯数据结构，不含 I/O，也不依赖任何存储 / Web / 数据库 crate。

use std::fmt::{self, Write as _};

/// 32 字节块哈希（BLAKE3 输出长度）。
///
/// 仅承载原始字节，具体哈希计算在写入路径上层完成。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockHash([u8; 32]);

impl BlockHash {
    /// 从原始字节构造。
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// 取得原始字节。
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// 小写十六进制表示，用于文件命名。
    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.0 {
            let _ = write!(s, "{b:02x}");
        }
        s
    }
}

impl fmt::Debug for BlockHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BlockHash({})", self.to_hex())
    }
}

impl fmt::Display for BlockHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// 文件 / 目录标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileId(pub i64);

/// 版本标识。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VersionId(pub i64);

/// 逻辑文件或目录（构成目录树）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    /// 节点 id。
    pub id: FileId,
    /// 名称（不含路径分隔符）。
    pub name: String,
    /// 父目录；`None` 表示根目录下的节点。
    pub parent_id: Option<FileId>,
    /// 是否为目录。
    pub is_dir: bool,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
}

/// 目录列表项：`File` + 当前（最新）版本的摘要信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryInfo {
    /// 文件/目录节点。
    pub file: File,
    /// 当前最新版本号（无版本或目录为 0）。
    pub version_id: i64,
    /// 当前版本内容大小（目录为 0）。
    pub size: u64,
    /// 当前最新版本是否为删除墓碑。
    pub deleted: bool,
}

/// 文件内一个块（chunk）的引用：按内容寻址。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkRef {
    /// 块哈希（键）。
    pub hash: BlockHash,
    /// 该块在文件内的逻辑起始偏移（字节）。
    pub offset: u64,
    /// 块长度（字节）。
    pub length: u32,
}

impl ChunkRef {
    /// 构造一个块引用。
    pub const fn new(hash: BlockHash, offset: u64, length: u32) -> Self {
        Self {
            hash,
            offset,
            length,
        }
    }
}

/// 有序块引用列表 —— 即一个版本的内容清单（manifest）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkList {
    chunks: Vec<ChunkRef>,
}

impl ChunkList {
    /// 空清单。
    pub fn new() -> Self {
        Self { chunks: Vec::new() }
    }

    /// 从向量构造。
    pub fn from_vec(chunks: Vec<ChunkRef>) -> Self {
        Self { chunks }
    }

    /// 追加一个块引用（保持在末尾）。
    pub fn push(&mut self, chunk: ChunkRef) {
        self.chunks.push(chunk);
    }

    /// 块数量。
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    /// 以切片访问全部块引用。
    pub fn chunks(&self) -> &[ChunkRef] {
        &self.chunks
    }

    /// 迭代块引用。
    pub fn iter(&self) -> impl Iterator<Item = &ChunkRef> {
        self.chunks.iter()
    }

    /// 内容总大小（各块长度之和，字节）。
    pub fn total_size(&self) -> u64 {
        self.chunks.iter().map(|c| c.length as u64).sum()
    }
}

/// 文件的一个已提交版本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    /// 版本 id。
    pub id: VersionId,
    /// 所属文件。
    pub file_id: FileId,
    /// 内容总大小（字节）。
    pub size: u64,
    /// 内容清单。
    pub chunk_list: ChunkList,
    /// 创建时间（Unix 秒）。
    pub created_at: i64,
    /// 可选备注。
    pub comment: Option<String>,
    /// 是否为删除墓碑版本（无内容，仅用于同步删除传播）。
    pub deleted: bool,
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
    fn chunk_list_total_size_and_len() {
        let mut cl = ChunkList::new();
        assert!(cl.is_empty());
        cl.push(ChunkRef::new(hash(1), 0, 100));
        cl.push(ChunkRef::new(hash(2), 100, 250));
        assert_eq!(cl.len(), 2);
        assert_eq!(cl.total_size(), 350);
        assert_eq!(cl.iter().count(), 2);
    }

    #[test]
    fn block_hash_hex_roundtrip_stable() {
        let h = hash(0xab);
        assert_eq!(h.to_hex().len(), 64);
        assert!(h.to_hex().starts_with("ab"));
    }
}
