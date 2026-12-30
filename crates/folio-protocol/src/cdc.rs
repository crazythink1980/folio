//! 流式 FastCDC 分块器（有界内存）。
//!
//! 采用 `fastcdc` 的内容定义分块；为了适配**异步逐帧**的 PUT body，这里维护一个
//! 不超过 `max` 的待定缓冲：只有缓冲区攒够 `max` 字节时才切分，从而保证每次切出的
//! 边界与“看到全部数据”时一致，且内存占用有界（约 `max` + 一帧）。

use fastcdc::v2020::FastCDC;

use folio_domain::cdc::{
    CDC_AVG_SIZE as AVG_SIZE, CDC_MAX_SIZE as MAX_SIZE, CDC_MIN_SIZE as MIN_SIZE,
};

/// 有界内存的流式 CDC。
pub struct StreamingCdc {
    pending: Vec<u8>,
    min: usize,
    avg: usize,
    max: usize,
    next_offset: u64,
}

impl StreamingCdc {
    /// 使用共享默认块大小（512K/1M/4M）构造。
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            min: MIN_SIZE,
            avg: AVG_SIZE,
            max: MAX_SIZE,
            next_offset: 0,
        }
    }

    /// 追加数据，返回本次已确定边界的完整块 `(file_offset, data)`。
    pub fn push(&mut self, data: &[u8]) -> Vec<(u64, Vec<u8>)> {
        self.pending.extend_from_slice(data);
        let mut out = Vec::new();
        while self.pending.len() >= self.max {
            let chunks: Vec<(usize, usize)> =
                FastCDC::new(&self.pending, self.min, self.avg, self.max)
                    .map(|c| (c.offset, c.length))
                    .collect();
            if chunks.is_empty() {
                break;
            }
            let plen = self.pending.len();
            // 找到可安全切出的边界：最后一块若短于 max 且顶到末尾，则是“EOF 强制块”，
            // 需要保留等待更多数据；其余（尤其长度恰为 max 的）都是真实边界。
            let mut cut = 0usize;
            for (i, &(off, len)) in chunks.iter().enumerate() {
                let is_last = i + 1 == chunks.len();
                if is_last && len < self.max && off + len == plen {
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

    /// 收尾：把剩余缓冲全部切出（最后一块为真正的末尾块）。
    pub fn finish(&mut self) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        if self.pending.is_empty() {
            return out;
        }
        let chunks: Vec<(usize, usize)> = FastCDC::new(&self.pending, self.min, self.avg, self.max)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_and_finish_cover_input_contiguously() {
        let data: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| (i * 7) as u8).collect();
        let mut cdc = StreamingCdc::new();
        let mut emitted: Vec<(u64, Vec<u8>)> = Vec::new();
        // 模拟异步分片：每次喂 8KB。
        for frame in data.chunks(8 * 1024) {
            emitted.extend(cdc.push(frame));
        }
        emitted.extend(cdc.finish());

        // 偏移连续、总长一致、内容一致。
        let mut pos = 0u64;
        let mut rebuilt = Vec::new();
        for (off, chunk) in &emitted {
            assert_eq!(*off, pos, "offsets must be contiguous");
            pos += chunk.len() as u64;
            rebuilt.extend_from_slice(chunk);
        }
        assert_eq!(pos, data.len() as u64);
        assert_eq!(rebuilt, data);
        // 块大小在 [min, max] 内（最后一块可小于 min）。
        for (i, (_, chunk)) in emitted.iter().enumerate() {
            if i + 1 != emitted.len() {
                assert!(chunk.len() >= MIN_SIZE && chunk.len() <= MAX_SIZE);
            } else {
                assert!(chunk.len() <= MAX_SIZE);
            }
        }
    }
}
