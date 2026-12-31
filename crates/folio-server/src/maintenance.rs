//! 后台维护任务（无人值守）：孤儿块 GC + 过期 `pending_uploads`/`locks` 清理 + 指标。
//!
//! 说明：`apalis` **本身支持 SQLite 作为存储后端（不需要 Redis）**；P6 因沙箱里接入
//! apalis SQLite 后端需要额外配置，改用 **in-process 周期调度器**（tokio interval）。
//! 任务函数与调度器解耦，后续可平移到 apalis 而不改任务逻辑。为避免多实例重复执行，
//! 启动时通过独立 `maintenance.lock.sqlite` 的 `BEGIN IMMEDIATE` **单实例行锁**保护：
//! 抢到锁的实例才跑维护任务（详见 `try_acquire`）。所有清理写操作都会写 `audit_log`。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use folio_domain::{BlockStore, FolioError, MetadataStore};
use folio_protocol::SqliteLockSystem;
use folio_store::{FsBlockStore, SqliteMetadataStore, gc_orphan_blocks};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Connection, SqliteConnection};

/// 维护任务配置。
#[derive(Clone)]
pub struct MaintenanceConfig {
    /// 周期间隔。
    pub interval: Duration,
    /// 孤儿块安全窗口（mtime 早于此才可回收）。
    pub gc_window: Duration,
    /// GC 是否 dry-run。
    pub gc_dry_run: bool,
    /// 回收站保留期（Duration::ZERO = 不自动清理）。
    pub trash_retention: Duration,
}

/// 单实例维护锁：在**独立的** `maintenance.lock.sqlite` 上持有一写事务
/// （`BEGIN IMMEDIATE`），进程存活期间持锁。**不触碰 folio.db**，故不阻塞元数据写入。
///
/// 返回 `Some(连接)` 表示本实例抢到维护权（`conn` 需存活以持有锁）；`None` 表示已有
/// 其它实例持有 → 本实例**跳过**维护任务。进程退出（含 kill -9）由 OS 释放锁。
pub async fn try_acquire(lock_db: &Path) -> Option<SqliteConnection> {
    if let Some(parent) = lock_db.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let opts = SqliteConnectOptions::new()
        .filename(lock_db)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_millis(800));
    let mut conn = SqliteConnection::connect_with(&opts).await.ok()?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS maintenance_lock (id INTEGER PRIMARY KEY CHECK (id = 1));\
         INSERT OR IGNORE INTO maintenance_lock(id) VALUES (1);",
    )
    .execute(&mut conn)
    .await
    .ok()?;
    // 抢写锁；拿不到（另一实例持锁）则为 None。
    if sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut conn)
        .await
        .is_err()
    {
        return None;
    }
    if sqlx::query("UPDATE maintenance_lock SET id = 1 WHERE id = 1")
        .execute(&mut conn)
        .await
        .is_err()
    {
        let _ = sqlx::query("ROLLBACK").execute(&mut conn).await;
        return None;
    }
    // 保持事务开启、不提交：连接存活即持锁。
    Some(conn)
}

/// 首次立即执行一次，之后按 `interval` 周期运行。`_leader` 用于持有单实例锁。
pub fn spawn(
    blocks: Arc<FsBlockStore>,
    meta: Arc<SqliteMetadataStore>,
    locks: Arc<SqliteLockSystem>,
    cfg: MaintenanceConfig,
    _leader: SqliteConnection,
) {
    tokio::spawn(async move {
        let _leader = _leader;
        loop {
            if let Err(e) = run_once(&blocks, &meta, &locks, &cfg).await {
                metrics::counter!("folio_maintenance_failures_total").increment(1);
                tracing::warn!(error = %e, "maintenance run failed");
            }
            tokio::time::sleep(cfg.interval).await;
        }
    });
}

/// 执行一次维护：GC + 清理过期预约 + 清理过期锁 + 指标 + 审计。
pub async fn run_once(
    blocks: &FsBlockStore,
    meta: &SqliteMetadataStore,
    locks: &SqliteLockSystem,
    cfg: &MaintenanceConfig,
) -> Result<(), FolioError> {
    // 0) 回收站过期清理：删除超过保留期的已删文件的旧版本与块引用（块由后续 GC 回收）。
    if !cfg.trash_retention.is_zero() {
        let cutoff = unix_now() - cfg.trash_retention.as_secs() as i64;
        let n = meta.purge_expired_trash(cutoff).await?;
        if n > 0 {
            meta.append_audit("system", "purge_trash", None, Some(&format!("files={n}")))
                .await?;
        }
        metrics::counter!("folio_purge_trash_total").increment(n);
    }

    // 1) 孤儿块 GC（dry-run 只统计、不删、不写审计）
    match gc_orphan_blocks(blocks, meta, cfg.gc_window, cfg.gc_dry_run).await {
        Ok(r) => {
            metrics::counter!("folio_gc_runs_total").increment(1);
            metrics::gauge!("folio_gc_reclaimable_blocks").set(r.reclaimable as f64);
            if !r.dry_run {
                metrics::counter!("folio_gc_reclaimed_blocks_total").increment(r.reclaimed);
            }
            tracing::info!(
                scanned = r.scanned,
                orphan = r.orphan_candidates,
                reclaimable = r.reclaimable,
                reclaimed = r.reclaimed,
                dry_run = r.dry_run,
                "gc done"
            );
        }
        Err(e) => {
            metrics::counter!("folio_gc_failures_total").increment(1);
            return Err(e);
        }
    }

    // 2) 清理过期 pending_uploads
    let up = meta.purge_expired_uploads().await?;
    if up > 0 {
        meta.append_audit(
            "system",
            "purge_uploads",
            None,
            Some(&format!("removed={up}")),
        )
        .await?;
    }
    metrics::counter!("folio_purge_uploads_total").increment(up);

    // 3) 清理过期 locks
    let lk = locks.purge_expired().await?;
    if lk > 0 {
        meta.append_audit(
            "system",
            "purge_locks",
            None,
            Some(&format!("removed={lk}")),
        )
        .await?;
    }
    metrics::counter!("folio_purge_locks_total").increment(lk);

    // 4) 用量 / 连接数指标
    let (count, bytes) = blocks.usage();
    metrics::gauge!("folio_block_count").set(count as f64);
    metrics::gauge!("folio_block_bytes").set(bytes as f64);
    metrics::gauge!("folio_sqlite_connections")
        .set((meta.pool_connections() + locks.pool_connections()) as f64);

    Ok(())
}

#[allow(dead_code)] // P6：接入真实 ldap3 DirectoryBackend 后由维护循环周期调用
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// AD 同步任务：从目录后端拉取用户/组，写入 `users_cache`；失败写 audit + 指标。
#[allow(dead_code)] // P6：接入真实 DirectoryBackend 后启用
pub async fn sync_directory(
    meta: &SqliteMetadataStore,
    backend: &dyn folio_protocol::DirectoryBackend,
) -> Result<usize, FolioError> {
    let now = unix_now();
    match backend.list_users() {
        Ok(users) => {
            let mut keep = std::collections::HashSet::with_capacity(users.len());
            for u in &users {
                let groups_json =
                    serde_json::to_string(&u.groups).unwrap_or_else(|_| "[]".to_string());
                meta.upsert_user(&u.username, u.display_name.as_deref(), &groups_json, now)
                    .await?;
                keep.insert(u.username.clone());
            }
            // 目录里已不存在（或已不在授权组内）的用户 → 从 users_cache 移除：
            // users_cache == “当前有权认证的本系统用户”。
            let removed = meta.prune_users(&keep).await?;
            meta.append_audit(
                "system",
                "ad_sync",
                None,
                Some(&format!("users={} removed={}", users.len(), removed)),
            )
            .await?;
            metrics::gauge!("folio_users_cache_count").set(users.len() as f64);
            Ok(users.len())
        }
        Err(e) => {
            metrics::counter!("folio_ad_sync_failures_total").increment(1);
            meta.append_audit("system", "ad_sync_failed", None, Some(&e.0))
                .await
                .ok();
            Err(FolioError::metadata(format!("AD sync failed: {}", e.0)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use folio_protocol::{AuthError, DirectoryBackend, DirectoryFailure, DirectoryUser, Principal};

    struct OkDir;
    impl DirectoryBackend for OkDir {
        fn bind(&self, _u: &str, _p: &str) -> Result<Principal, AuthError> {
            Err(AuthError::Invalid)
        }
        fn list_users(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure> {
            Ok(vec![
                DirectoryUser {
                    username: "alice".into(),
                    display_name: Some("Alice".into()),
                    groups: vec!["dev".into()],
                },
                DirectoryUser {
                    username: "bob".into(),
                    display_name: None,
                    groups: vec![],
                },
            ])
        }
    }

    struct FailDir;
    impl DirectoryBackend for FailDir {
        fn bind(&self, _u: &str, _p: &str) -> Result<Principal, AuthError> {
            Err(AuthError::Invalid)
        }
        fn list_users(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure> {
            Err(DirectoryFailure("ldap down".into()))
        }
    }

    #[tokio::test]
    async fn ad_sync_writes_users_cache() {
        let meta = SqliteMetadataStore::open_in_memory().await.unwrap();
        let n = sync_directory(&meta, &OkDir).await.unwrap();
        assert_eq!(n, 2);
        assert_eq!(meta.count_users().await.unwrap(), 2);
    }

    struct OnlyAliceDir;
    impl DirectoryBackend for OnlyAliceDir {
        fn bind(&self, _u: &str, _p: &str) -> Result<Principal, AuthError> {
            Err(AuthError::Invalid)
        }
        fn list_users(&self) -> Result<Vec<DirectoryUser>, DirectoryFailure> {
            Ok(vec![DirectoryUser {
                username: "alice".into(),
                display_name: Some("Alice".into()),
                groups: vec!["dev".into()],
            }])
        }
    }

    #[tokio::test]
    async fn ad_sync_prunes_users_no_longer_authorized() {
        let meta = SqliteMetadataStore::open_in_memory().await.unwrap();
        assert_eq!(sync_directory(&meta, &OkDir).await.unwrap(), 2);
        assert_eq!(meta.count_users().await.unwrap(), 2);
        // 第二次同步：bob 已不在授权组 → 从 users_cache 移除。
        assert_eq!(sync_directory(&meta, &OnlyAliceDir).await.unwrap(), 1);
        assert_eq!(meta.count_users().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn ad_sync_failure_is_reported() {
        let meta = SqliteMetadataStore::open_in_memory().await.unwrap();
        assert!(sync_directory(&meta, &FailDir).await.is_err());
        assert_eq!(meta.count_users().await.unwrap(), 0);
    }
}

#[cfg(test)]
mod singleton_tests {
    use super::*;

    #[tokio::test]
    async fn single_instance_lock_excludes_second() {
        let p =
            std::env::temp_dir().join(format!("folio-maint-lock-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let a = try_acquire(&p).await;
        assert!(a.is_some(), "first instance acquires maintenance lock");
        let b = try_acquire(&p).await;
        assert!(
            b.is_none(),
            "second instance must be excluded while first holds"
        );
        drop(a);
        let c = try_acquire(&p).await;
        assert!(c.is_some(), "after release another instance can acquire");
        drop(c);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(p.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(p.with_extension("sqlite-shm"));
    }
}
