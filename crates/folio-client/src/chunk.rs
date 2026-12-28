//! 客户端流式分块（FastCDC，有界内存）与块读取 / 全文哈希。

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use fastcdc::v2020::FastCDC;

use crate::dto::ChunkRefDto;

const MIN: usize = 16 * 1024;
const AVG: usize = 64 * 1024;
const MAX: usize = 256 * 1024;

/// 有界内存流式 CDC（同服务端策略）。
pub struct StreamingCdc {
    pending: Vec<u8>,
    next_offset: u64,
}

impl StreamingCdc {
    /// 新建。
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            next_offset: 0,
        }
    }

    /// 追加数据，返回已确定边界的完整块 `(offset,data)`。
    pub fn push(&mut self, data: &[u8]) -> Vec<(u64, Vec<u8>)> {
        self.pending.extend_from_slice(data);
        let mut out = Vec::new();
        while self.pending.len() >= MAX {
            let chunks: Vec<(usize, usize)> = FastCDC::new(&self.pending, MIN, AVG, MAX)
                .map(|c| (c.offset, c.length))
                .collect();
            if chunks.is_empty() {
                break;
            }
            let plen = self.pending.len();
            let mut cut = 0usize;
            for (i, &(off, len)) in chunks.iter().enumerate() {
                let is_last = i + 1 == chunks.len();
                if is_last && len < MAX && off + len == plen {
                    cut = off;
                    break;
                }
                cut = off + len;
            }
            if cut == 0 {
                break;
            }
            for &(off, len) in &chunks {
                if off + len > cut {
                    break;
                }
                out.push((self.next_offset, self.pending[off..off + len].to_vec()));
                self.next_offset += len as u64;
            }
            self.pending.drain(0..cut);
        }
        out
    }

    /// 收尾。
    pub fn finish(&mut self) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        if self.pending.is_empty() {
            return out;
        }
        let chunks: Vec<(usize, usize)> = FastCDC::new(&self.pending, MIN, AVG, MAX)
            .map(|c| (c.offset, c.length))
            .collect();
        for (off, len) in chunks {
            out.push((self.next_offset, self.pending[off..off + len].to_vec()));
            self.next_offset += len as u64;
        }
        self.pending.clear();
        out
    }
}

impl Default for StreamingCdc {
    fn default() -> Self {
        Self::new()
    }
}

fn dto(offset: u64, bytes: &[u8]) -> ChunkRefDto {
    ChunkRefDto {
        hash: blake3::hash(bytes).to_hex().to_string(),
        offset,
        length: bytes.len() as u32,
    }
}

/// 流式分块一个本地文件（不整体读入内存）。
pub fn chunk_file(path: &Path) -> std::io::Result<Vec<ChunkRefDto>> {
    let mut f = std::fs::File::open(path)?;
    let mut cdc = StreamingCdc::new();
    let mut out = Vec::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for (off, bytes) in cdc.push(&buf[..n]) {
            out.push(dto(off, &bytes));
        }
    }
    for (off, bytes) in cdc.finish() {
        out.push(dto(off, &bytes));
    }
    Ok(out)
}

/// 读取文件指定区间（用于上传单个块）。
pub fn read_block(path: &Path, offset: u64, len: u32) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// 整文件 BLAKE3（十六进制），用于 sync_state 内容标记。
pub fn file_blake3(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_offsets_contiguous_and_cover() {
        let dir = std::env::temp_dir().join(format!("folio-client-chunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.bin");
        let data: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| (i * 7) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let chunks = chunk_file(&path).unwrap();
        let mut pos = 0u64;
        for c in &chunks {
            assert_eq!(c.offset, pos);
            pos += c.length as u64;
        }
        assert_eq!(pos, data.len() as u64);
        // 读回第一块内容正确
        let first = read_block(&path, chunks[0].offset, chunks[0].length).unwrap();
        assert_eq!(blake3::hash(&first).to_hex().to_string(), chunks[0].hash);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
