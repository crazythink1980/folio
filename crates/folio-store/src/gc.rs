//! 孤儿块 GC。
//!
//! 判定：块文件存在、**无任何 chunk_list 引用**、且最后修改时间早于安全窗口（默认 72h），
//! 才可回收。支持 `dry_run`（只统计不删除）。GC **只删块文件**，不删版本/块引用；
//! 块写入路径上不做任何引用计数递减。

use std::time::{Duration, SystemTime};

use folio_domain::FolioError;

use crate::fs_block::FsBlockStore;
use crate::sqlite_meta::SqliteMetadataStore;

/// GC 报告。
#[derive(Debug, Clone, Default)]
pub struct GcReport {
    /// 扫描到的块文件数。
    pub scanned: u64,
    /// 仍被引用的块数。
    pub referenced: u64,
    /// 孤儿候选数（无引用）。
    pub orphan_candidates: u64,
    /// 达到安全窗口可回收的块数。
    pub reclaimable: u64,
    /// 实际回收的块数（dry_run 时为 0）。
    pub reclaimed: u64,
    /// 实际回收的字节数。
    pub reclaimed_bytes: u64,
    /// 是否 dry-run。
    pub dry_run: bool,
}

/// 执行孤儿块 GC。
pub async fn gc_orphan_blocks(
    blocks: &FsBlockStore,
    meta: &SqliteMetadataStore,
    window: Duration,
    dry_run: bool,
) -> Result<GcReport, FolioError> {
    let refs = meta.referenced_hashes().await?;
    let files = blocks
        .scan_block_files()
        .map_err(|e| FolioError::Storage(e.to_string()))?;
    let cutoff = SystemTime::now()
        .checked_sub(window)
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let mut report = GcReport {
        scanned: files.len() as u64,
        dry_run,
        ..Default::default()
    };
    for f in &files {
        if refs.contains(&f.hash) {
            report.referenced += 1;
            continue;
        }
        report.orphan_candidates += 1;
        if f.modified < cutoff {
            report.reclaimable += 1;
            if !dry_run {
                match std::fs::remove_file(&f.path) {
                    Ok(()) => {
                        report.reclaimed += 1;
                        report.reclaimed_bytes += f.size;
                    }
                    Err(_) => { /* 计入失败，由调用方指标统计 */ }
                }
            }
        }
    }

    if !dry_run {
        let detail = format!(
            "scanned={} referenced={} orphan={} reclaimed={} bytes={}",
            report.scanned,
            report.referenced,
            report.orphan_candidates,
            report.reclaimed,
            report.reclaimed_bytes
        );
        meta.append_audit("system", "gc_orphan", None, Some(&detail))
            .await?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use folio_domain::{BlockHash, BlockStore, ChunkList, ChunkRef, MetadataStore};
    use std::sync::Arc;

    fn hash(b: u8) -> BlockHash {
        let mut raw = [0u8; 32];
        raw[0] = b;
        BlockHash::from_bytes(raw)
    }

    #[tokio::test]
    async fn dry_run_deletes_nothing_and_real_gc_reclaims_only_orphans() {
        let dir = std::env::temp_dir().join(format!("folio-gc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let blocks = FsBlockStore::new(dir.join("blocks")).unwrap();
        let meta = SqliteMetadataStore::open_in_memory().await.unwrap();

        // 块 A 被引用；块 B、C 为孤儿。
        let a = hash(0xAA);
        let b = hash(0xBB);
        let c = hash(0xCC);
        blocks.put(&a, b"in-use-A").unwrap();
        blocks.put(&b, b"orphan-B").unwrap();
        blocks.put(&c, b"orphan-C").unwrap();

        let file = meta.create_file("f.bin", None, false).await.unwrap();
        let mut cl = ChunkList::new();
        cl.push(ChunkRef::new(a, 0, 8));
        meta.create_version(file.id, cl, None).await.unwrap();

        // dry-run（窗口 1h）：最近创建的孤儿未超窗口 → 不回收；且 dry-run 绝不删。
        let r = gc_orphan_blocks(&blocks, &meta, Duration::from_secs(3600), true)
            .await
            .unwrap();
        assert!(r.dry_run);
        assert_eq!(r.referenced, 1);
        assert_eq!(r.orphan_candidates, 2);
        assert_eq!(r.reclaimed, 0);
        assert!(blocks.exists(&a).unwrap());
        assert!(blocks.exists(&b).unwrap());
        assert!(blocks.exists(&c).unwrap());

        // 真实 GC 但窗口 1h：孤儿未过期，保留（安全窗口生效）。
        let r = gc_orphan_blocks(&blocks, &meta, Duration::from_secs(3600), false)
            .await
            .unwrap();
        assert_eq!(r.reclaimed, 0);
        assert!(blocks.exists(&b).unwrap());

        // 真实 GC 且窗口 0（视所有孤儿为过期）：回收 B、C，保留在用 A。
        let r = gc_orphan_blocks(&blocks, &meta, Duration::from_secs(0), false)
            .await
            .unwrap();
        assert_eq!(r.reclaimed, 2);
        assert!(blocks.exists(&a).unwrap(), "在用块必须保留");
        assert!(!blocks.exists(&b).unwrap());
        assert!(!blocks.exists(&c).unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn purge_expired_uploads_removes_past_only() {
        let meta = SqliteMetadataStore::open_in_memory().await.unwrap();
        // 直接插入一条“已过期”与一条“未过期”预约。
        let pool = meta.pool_for_test();
        sqlx::query("INSERT INTO pending_uploads(path, timeout_at) VALUES ('/old', 1), ('/future', 9999999999)")
            .execute(pool)
            .await
            .unwrap();
        let removed = meta.purge_expired_uploads().await.unwrap();
        assert_eq!(removed, 1);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_uploads")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(left, 1);

        let _ = Arc::new(());
    }
}
