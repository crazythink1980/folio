//! WebDAV `LockSystem` 的 SQLite 后端（`SqliteLockSystem`）。
//!
//! `dav-server` 的 `DavLockSystem` 是**同步**接口；这里用 sqlx 连接池实现，单个同步方法
//! 通过 `block_in_place + Handle::block_on` 驱动异步 SQLite 查询（要求运行在多线程 Tokio
//! 运行时下，`foliod` 与集成测试均满足）。
//!
//! 唯一性由数据库保证：`locks` 表对排它锁在 `path` 上建了部分唯一索引。

use std::fmt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dav_server::davpath::DavPath;
use dav_server::ls::{DavLock, DavLockSystem};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use xmltree::Element;

use folio_domain::FolioError;

const LOCKS_DDL: &str = "CREATE TABLE IF NOT EXISTS locks (\
        token TEXT PRIMARY KEY, path TEXT NOT NULL, principal TEXT, \
        timeout_at INTEGER, shared INTEGER NOT NULL DEFAULT 0, deep INTEGER NOT NULL DEFAULT 0);\
    CREATE UNIQUE INDEX IF NOT EXISTS ux_locks_exclusive ON locks(path) WHERE shared = 0;";

/// 基于 SQLite 的 WebDAV 锁系统。`SqlitePool` 为 clone 的句柄。
#[derive(Clone)]
pub struct SqliteLockSystem {
    pool: SqlitePool,
}

impl fmt::Debug for SqliteLockSystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteLockSystem").finish_non_exhaustive()
    }
}

impl SqliteLockSystem {
    /// 打开（或创建）锁数据库并确保 `locks` 表存在。
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, FolioError> {
        let opts = SqliteConnectOptions::new()
            .filename(path.as_ref())
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(3)
            .connect_with(opts)
            .await
            .map_err(db_err)?;
        Self::init(&pool).await?;
        Ok(Self { pool })
    }

    /// 内存库（测试用）。
    pub async fn open_in_memory() -> Result<Self, FolioError> {
        let opts = SqliteConnectOptions::new()
            .in_memory(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .map_err(db_err)?;
        Self::init(&pool).await?;
        Ok(Self { pool })
    }

    async fn init(pool: &SqlitePool) -> Result<(), FolioError> {
        sqlx::raw_sql(LOCKS_DDL)
            .execute(pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// 在同步上下文里驱动异步查询（需多线程运行时）。
    fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(fut))
    }

    /// 清理过期锁（`timeout_at < now`），返回删除条数（供后台维护任务调用）。
    pub async fn purge_expired(&self) -> Result<u64, FolioError> {
        let res = sqlx::query("DELETE FROM locks WHERE timeout_at IS NOT NULL AND timeout_at < ?")
            .bind(now_secs())
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// 当前连接池连接数（供指标）。
    pub fn pool_connections(&self) -> u32 {
        self.pool.size()
    }
}

fn db_err(e: sqlx::Error) -> FolioError {
    FolioError::Protocol(e.to_string())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn secs_to_time(secs: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs.max(0) as u64)
}

fn path_str(path: &DavPath) -> String {
    String::from_utf8_lossy(path.as_bytes()).into_owned()
}

fn new_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("opaquelocktoken:{nanos:x}{n:x}")
}

fn row_to_lock(row: &sqlx::sqlite::SqliteRow, fallback: &DavPath) -> Option<DavLock> {
    let token = row.try_get::<String, _>("token").ok()?;
    let path_s = row.try_get::<String, _>("path").ok()?;
    let path = DavPath::new(&path_s).unwrap_or_else(|_| fallback.clone());
    let principal = row.try_get::<Option<String>, _>("principal").ok().flatten();
    let timeout_at = row
        .try_get::<Option<i64>, _>("timeout_at")
        .ok()
        .flatten()
        .map(secs_to_time);
    let shared = row
        .try_get::<i64, _>("shared")
        .map(|v| v != 0)
        .unwrap_or(false);
    let deep = row
        .try_get::<i64, _>("deep")
        .map(|v| v != 0)
        .unwrap_or(false);
    Some(DavLock {
        token,
        path,
        principal,
        owner: None,
        timeout_at,
        timeout: None,
        shared,
        deep,
    })
}

fn synthetic_lock(path: &DavPath) -> DavLock {
    DavLock {
        token: String::new(),
        path: path.clone(),
        principal: None,
        owner: None,
        timeout_at: None,
        timeout: None,
        shared: false,
        deep: false,
    }
}

impl DavLockSystem for SqliteLockSystem {
    fn lock(
        &self,
        path: &DavPath,
        principal: Option<&str>,
        _owner: Option<&Element>,
        timeout: Option<Duration>,
        shared: bool,
        deep: bool,
    ) -> Result<DavLock, DavLock> {
        let pool = self.pool.clone();
        let path_s = path_str(path);
        let principal_owned = principal.map(|s| s.to_string());
        let timeout_at_secs = timeout.map(|d| now_secs() + d.as_secs() as i64);
        let path_fallback = path.clone();

        let result: Result<String, DavLock> = self.block_on(async move {
            let mut tx = match pool.begin().await {
                Ok(tx) => tx,
                Err(_) => return Err(synthetic_lock(&path_fallback)),
            };
            // 方案 A：加锁前先清理过期锁（timeout_at < now）；P6 后台任务再做全局清理。
            if sqlx::query("DELETE FROM locks WHERE timeout_at IS NOT NULL AND timeout_at < ?")
                .bind(now_secs())
                .execute(&mut *tx)
                .await
                .is_err()
            {
                return Err(synthetic_lock(&path_fallback));
            }
            let rows = match sqlx::query(
                "SELECT token, path, principal, timeout_at, shared, deep FROM locks WHERE path = ?",
            )
            .bind(&path_s)
            .fetch_all(&mut *tx)
            .await
            {
                Ok(rows) => rows,
                Err(_) => return Err(synthetic_lock(&path_fallback)),
            };
            for row in &rows {
                let existing_shared = row
                    .try_get::<i64, _>("shared")
                    .map(|v| v != 0)
                    .unwrap_or(false);
                let conflicts = if shared { !existing_shared } else { true };
                if conflicts {
                    if let Some(lock) = row_to_lock(row, &path_fallback) {
                        return Err(lock);
                    }
                }
            }
            let token = new_token();
            let insert = sqlx::query(
                "INSERT INTO locks(token, path, principal, timeout_at, shared, deep) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(&token)
            .bind(&path_s)
            .bind(&principal_owned)
            .bind(timeout_at_secs)
            .bind(shared)
            .bind(deep)
            .execute(&mut *tx)
            .await;
            match insert {
                Ok(_) => {
                    if tx.commit().await.is_err() {
                        return Err(synthetic_lock(&path_fallback));
                    }
                    Ok(token)
                }
                Err(_) => Err(synthetic_lock(&path_fallback)),
            }
        });

        match result {
            Ok(token) => Ok(DavLock {
                token,
                path: path.clone(),
                principal: principal.map(|s| s.to_string()),
                owner: None,
                timeout_at: timeout_at_secs.map(secs_to_time),
                timeout,
                shared,
                deep,
            }),
            Err(lock) => Err(lock),
        }
    }

    fn unlock(&self, path: &DavPath, token: &str) -> Result<(), ()> {
        let pool = self.pool.clone();
        let path_s = path_str(path);
        let token = token.to_string();
        self.block_on(async move {
            let res = sqlx::query("DELETE FROM locks WHERE token = ? AND path = ?")
                .bind(&token)
                .bind(&path_s)
                .execute(&pool)
                .await;
            match res {
                Ok(r) if r.rows_affected() > 0 => Ok(()),
                _ => Err(()),
            }
        })
    }

    fn refresh(
        &self,
        path: &DavPath,
        token: &str,
        timeout: Option<Duration>,
    ) -> Result<DavLock, ()> {
        let pool = self.pool.clone();
        let path_s = path_str(path);
        let token = token.to_string();
        let timeout_at_secs = timeout.map(|d| now_secs() + d.as_secs() as i64);
        let path_fallback = path.clone();
        self.block_on(async move {
            let res = sqlx::query("UPDATE locks SET timeout_at = ? WHERE token = ? AND path = ?")
                .bind(timeout_at_secs)
                .bind(&token)
                .bind(&path_s)
                .execute(&pool)
                .await
                .map_err(|_| ())?;
            if res.rows_affected() == 0 {
                return Err(());
            }
            let row = sqlx::query(
                "SELECT token, path, principal, timeout_at, shared, deep FROM locks WHERE token = ?",
            )
            .bind(&token)
            .fetch_optional(&pool)
            .await
            .map_err(|_| ())?;
            row.and_then(|r| row_to_lock(&r, &path_fallback)).ok_or(())
        })
    }

    fn check(
        &self,
        path: &DavPath,
        _principal: Option<&str>,
        _ignore_principal: bool,
        _deep: bool,
        submitted_tokens: Vec<&str>,
    ) -> Result<(), DavLock> {
        let pool = self.pool.clone();
        let path_s = path_str(path);
        let submitted: Vec<String> = submitted_tokens
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        let path_fallback = path.clone();
        let res: Result<Option<DavLock>, ()> = self.block_on(async move {
            let rows = sqlx::query(
                "SELECT token, path, principal, timeout_at, shared, deep FROM locks \
                 WHERE timeout_at IS NULL OR timeout_at > ?",
            )
            .bind(now_secs())
            .fetch_all(&pool)
            .await
            .map_err(|_| ())?;
            for row in &rows {
                let lp = row.try_get::<String, _>("path").map_err(|_| ())?;
                let ldeep = row
                    .try_get::<i64, _>("deep")
                    .map(|v| v != 0)
                    .unwrap_or(false);
                let covers = lp == path_s || (ldeep && path_s.starts_with(&lp));
                if !covers {
                    continue;
                }
                let token = row.try_get::<String, _>("token").map_err(|_| ())?;
                if submitted.contains(&token) {
                    continue;
                }
                if let Some(lock) = row_to_lock(row, &path_fallback) {
                    return Ok(Some(lock));
                }
            }
            Ok(None)
        });
        match res {
            Ok(Some(lock)) => Err(lock),
            Ok(None) => Ok(()),
            // DB 异常时放行，避免锁后端故障导致全部请求失败。
            Err(()) => Ok(()),
        }
    }

    fn discover(&self, path: &DavPath) -> Vec<DavLock> {
        let pool = self.pool.clone();
        let path_s = path_str(path);
        let path_fallback = path.clone();
        let res: Vec<DavLock> = self.block_on(async move {
            let rows = sqlx::query(
                "SELECT token, path, principal, timeout_at, shared, deep FROM locks \
                 WHERE timeout_at IS NULL OR timeout_at > ?",
            )
            .bind(now_secs())
            .fetch_all(&pool)
            .await
            .unwrap_or_default();
            rows.iter()
                .filter(|row| {
                    let lp = row.try_get::<String, _>("path").unwrap_or_default();
                    let ldeep = row
                        .try_get::<i64, _>("deep")
                        .map(|v| v != 0)
                        .unwrap_or(false);
                    lp == path_s || (ldeep && path_s.starts_with(&lp))
                })
                .filter_map(|row| row_to_lock(row, &path_fallback))
                .collect()
        });
        res
    }

    fn delete(&self, path: &DavPath) -> Result<(), ()> {
        let pool = self.pool.clone();
        let path_s = path_str(path);
        let prefix = format!("{}/", path_s.trim_end_matches('/'));
        self.block_on(async move {
            let res = sqlx::query("DELETE FROM locks WHERE path = ? OR path LIKE ?")
                .bind(&path_s)
                .bind(format!("{prefix}%"))
                .execute(&pool)
                .await;
            match res {
                Ok(_) => Ok(()),
                Err(_) => Err(()),
            }
        })
    }
}
