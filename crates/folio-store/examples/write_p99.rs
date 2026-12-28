//! 最小并发写入 benchmark：测量 4K / 64K / 1M 随机写的 P99 延迟。
//!
//! 直接对 `FsBlockStore::put`（含临时文件 → fsync → rename）计时，
//! 多线程并发，汇总所有采样的延迟后取分位数。仅依赖 std。
//!
//! 运行：`cargo run --release -p folio-store --example write_p99`
//! 可用环境变量 `BENCH_THREADS` 覆盖并发线程数（默认 8）。
//! 可用环境变量 `BENCH_DIR` 指定写入根目录（默认系统临时目录）。
//! ⚠️ 若临时目录是 tmpfs（内存盘），测到的是内存延迟而非真实磁盘 fsync 延迟，
//! 做磁盘基准时务必把 `BENCH_DIR` 指到真实块设备上的目录。
//!
//! 说明：本文件是基准工具（非生产路径），其中的 `expect` / `unwrap` 仅在基准
//! 初始化或线程收集失败时立即中止，属于“启动期 fail-fast”，不影响生产代码。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use folio_domain::{BlockHash, BlockStore};
use folio_store::FsBlockStore;

/// 每个线程的写入次数，按块大小调整以控制总写入量。
fn ops_per_thread(size: usize) -> u64 {
    match size {
        0..=4096 => 500,
        4097..=65_536 => 400,
        _ => 100,
    }
}

/// 简单的 xorshift64 填充，避免整块零导致文件系统出现稀疏/压缩。
fn fill(buf: &mut [u8], mut state: u64) {
    for chunk in buf.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        let n = chunk.len();
        chunk.copy_from_slice(&bytes[..n]);
    }
}

/// 最近秩法计算分位数（输入必须已升序）。
fn percentile(sorted: &[u128], p: f64) -> u128 {
    let n = sorted.len();
    let rank = ((p / 100.0) * n as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(n - 1);
    sorted[idx]
}

fn main() {
    let threads: usize = std::env::var("BENCH_THREADS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&t| t > 0)
        .unwrap_or(8);

    println!("benchmark: threads={threads}, 每次 put 含 fsync；延迟单位为微秒(us)，越低越好\n");
    println!(
        "{:>10} | {:>6} | {:>12} | {:>12} | {:>12} | {:>10}",
        "块大小", "样本", "P50", "P99", "MAX", "吞吐(MB/s)"
    );
    println!("{}", "-".repeat(78));

    let base_dir: PathBuf = std::env::var("BENCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    println!("bench root: {}\n", base_dir.display());

    for &size in &[4 * 1024usize, 64 * 1024, 1024 * 1024] {
        let ops = ops_per_thread(size);
        let root = base_dir.join(format!("folio-bench-{}-{size}", std::process::id()));
        let store = Arc::new(FsBlockStore::new(&root).expect("create bench store root"));

        let mut payload = vec![0u8; size];
        fill(&mut payload, 0x9e37_79b9_7f4a_7c15 ^ size as u64);
        let payload = Arc::new(payload);
        let counter = Arc::new(AtomicU64::new(0));

        let start = Instant::now();
        let mut samples: Vec<u128> = Vec::with_capacity(threads * ops as usize);

        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(threads);
            for t in 0..threads {
                let store = Arc::clone(&store);
                let payload = Arc::clone(&payload);
                let counter = Arc::clone(&counter);
                handles.push(s.spawn(move || {
                    let mut lat = Vec::with_capacity(ops as usize);
                    for _ in 0..ops {
                        let id = counter.fetch_add(1, Ordering::Relaxed);
                        // 每个样本用唯一哈希，确保是全新块而非去重命中。
                        let mut raw = [0u8; 32];
                        raw[0..8].copy_from_slice(&id.to_le_bytes());
                        raw[8] = t as u8;
                        let hash = BlockHash::from_bytes(raw);

                        let t0 = Instant::now();
                        store
                            .put(&hash, payload.as_slice())
                            .expect("put during benchmark");
                        lat.push(t0.elapsed().as_nanos());
                    }
                    lat
                }));
            }
            for h in handles {
                samples.extend(h.join().expect("benchmark thread panicked"));
            }
        });

        let elapsed = start.elapsed();
        samples.sort_unstable();
        let n = samples.len();
        let p50 = percentile(&samples, 50.0);
        let p99 = percentile(&samples, 99.0);
        let max = *samples.last().unwrap();
        let total_bytes = (n as f64) * (size as f64);
        let mb_per_s = total_bytes / elapsed.as_secs_f64() / 1_000_000.0;

        println!(
            "{size:>9} B | {n:>6} | {:>10.1}us | {:>10.1}us | {:>10.1}us | {mb_per_s:>10.1}",
            p50 as f64 / 1000.0,
            p99 as f64 / 1000.0,
            max as f64 / 1000.0,
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
