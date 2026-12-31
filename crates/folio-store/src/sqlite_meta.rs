//! `MetadataStore` 的 SQLite 实现（`SqliteMetadataStore`），基于 sqlx 的原生 async SQLite。
//!
//! 迁移文件位于 `migrations/`，通过 `include_str!` 编译期内嵌；`open` /
//! `open_in_memory` 会在空库上自动执行未应用的迁移（`schema_migrations` 台账）。
//!
//! 事务纪律：`create_version` 只写元数据，**不删除任何旧块**；`delete_version`
//! 只删版本与其块引用，**不删除块本身**（块由后续 GC 回收）。

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

use folio_domain::{
    BlockHash, BoxFuture, ChunkList, ChunkRef, CommitError, DirEntryInfo, File, FileId, FolioError,
    MetadataStore, TrashEntry, TreeCommitError, TreeCommitOutcome, TreeOp, TreeOpResult, Version,
    VersionId,
};

/// 全部迁移（按顺序应用）。新增迁移时在 `migrations/` 落文件并在此追加。
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init.sql", include_str!("../migrations/0001_init.sql")),
    ("0002_p3.sql", include_str!("../migrations/0002_p3.sql")),
    (
        "0003_admin.sql",
        include_str!("../migrations/0003_admin.sql"),
    ),
    (
        "0004_ad_sync.sql",
        include_str!("../migrations/0004_ad_sync.sql"),
    ),
    (
        "0005_tombstones.sql",
        include_str!("../migrations/0005_tombstones.sql"),
    ),
    ("0006_tree.sql", include_str!("../migrations/0006_tree.sql")),
];

/// 并发上传预约的存活时间（秒）。
const UPLOAD_RESERVE_TTL_SECS: i64 = 120;

/// 基于 SQLite 的元数据存储（sqlx 连接池）。
///
/// 文件库使用 WAL 模式 + `busy_timeout`，允许读写并发；写事务由 SQLite 串行化。
pub struct SqliteMetadataStore {
    pool: SqlitePool,
}

impl SqliteMetadataStore {
    /// 打开（或创建）数据库文件并执行迁移。
    ///
    /// 开启 **WAL** 模式（读写并发更好）+ `busy_timeout`，连接池上限 **5**。
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, FolioError> {
        let opts = SqliteConnectOptions::new()
            .filename(path.as_ref())
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        Self::connect(opts, 5).await
    }

    /// 打开内存数据库并执行迁移（测试用）。
    ///
    /// 内存库的每个连接彼此独立，故连接池固定为 1；WAL 不适用于内存库。
    pub async fn open_in_memory() -> Result<Self, FolioError> {
        let opts = SqliteConnectOptions::new()
            .in_memory(true)
            .foreign_keys(true);
        Self::connect(opts, 1).await
    }

    async fn connect(opts: SqliteConnectOptions, max_connections: u32) -> Result<Self, FolioError> {
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(opts)
            .await
            .map_err(db_err)?;
        run_migrations(&pool).await?;
        Ok(Self { pool })
    }

    /// 所有被任何 chunk_list 引用的块哈希（用于 GC 判定孤儿块）。
    pub async fn referenced_hashes(
        &self,
    ) -> Result<std::collections::HashSet<[u8; 32]>, FolioError> {
        let rows = sqlx::query("SELECT DISTINCT hash FROM chunks")
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut set = std::collections::HashSet::new();
        for row in rows {
            let h = row.try_get::<Vec<u8>, _>("hash").map_err(db_err)?;
            if h.len() == 32 {
                let mut a = [0u8; 32];
                a.copy_from_slice(&h);
                set.insert(a);
            }
        }
        Ok(set)
    }

    /// 追加一条审计记录。
    pub async fn append_audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(), FolioError> {
        sqlx::query(
            "INSERT INTO audit_log(ts, actor, action, target, detail) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(now())
        .bind(actor)
        .bind(action)
        .bind(target)
        .bind(detail)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// 清理过期的并发上传预约（`pending_uploads.timeout_at < now`），返回删除条数。
    pub async fn purge_expired_uploads(&self) -> Result<u64, FolioError> {
        let res = sqlx::query("DELETE FROM pending_uploads WHERE timeout_at < ?")
            .bind(now())
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// 写入/更新一条 users_cache（AD 同步用；groups 为 JSON 数组字符串）。
    pub async fn upsert_user(
        &self,
        username: &str,
        display_name: Option<&str>,
        groups_json: &str,
        synced_at: i64,
    ) -> Result<(), FolioError> {
        sqlx::query(
            "INSERT INTO users_cache(username, display_name, quota_bytes, synced_at, groups, last_synced_at) \
             VALUES (?, ?, NULL, ?, ?, ?) \
             ON CONFLICT(username) DO UPDATE SET \
                display_name = excluded.display_name, groups = excluded.groups, \
                last_synced_at = excluded.last_synced_at, synced_at = excluded.synced_at",
        )
        .bind(username)
        .bind(display_name)
        .bind(synced_at)
        .bind(groups_json)
        .bind(synced_at)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// 清理不再出现在目录中的用户（AD 同步后调用，使 users_cache == 当前有权认证的用户集合）。
    /// 返回删除条数。
    pub async fn prune_users(
        &self,
        keep: &std::collections::HashSet<String>,
    ) -> Result<u64, FolioError> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT username FROM users_cache")
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut removed = 0u64;
        for u in rows {
            if !keep.contains(&u) {
                sqlx::query("DELETE FROM users_cache WHERE username = ?")
                    .bind(&u)
                    .execute(&self.pool)
                    .await
                    .map_err(db_err)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// users_cache 行数（供测试/指标）。
    pub async fn count_users(&self) -> Result<i64, FolioError> {
        sqlx::query_scalar("SELECT COUNT(*) FROM users_cache")
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)
    }

    /// 用 SQLite `VACUUM INTO` 生成一致性全量备份（含 WAL 已提交数据）。
    pub async fn backup_to(&self, dest: &std::path::Path) -> Result<(), FolioError> {
        if dest.exists() {
            std::fs::remove_file(dest)
                .map_err(|e| FolioError::metadata(format!("remove old backup: {e}")))?;
        }
        let dest_s = dest.to_string_lossy().replace('\'', "''");
        // VACUUM INTO 需要字面路径；dest 由调用方（内部）提供且已转义单引号，故认为安全。
        let sql = format!("VACUUM INTO '{dest_s}'");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// 测试用：访问底层连接池。
    #[cfg(test)]
    pub(crate) fn pool_for_test(&self) -> &SqlitePool {
        &self.pool
    }

    /// 当前连接池连接数（供指标）。
    pub fn pool_connections(&self) -> u32 {
        self.pool.size()
    }
}

impl MetadataStore for SqliteMetadataStore {
    fn create_file<'a>(
        &'a self,
        name: &'a str,
        parent: Option<FileId>,
        is_dir: bool,
    ) -> BoxFuture<'a, Result<File, FolioError>> {
        Box::pin(async move {
            let created_at = now();
            let result = sqlx::query(
                "INSERT INTO files(name, parent_id, is_dir, created_at) VALUES (?, ?, ?, ?)",
            )
            .bind(name)
            .bind(parent.map(|p| p.0))
            .bind(is_dir)
            .bind(created_at)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            let _ = bump_tree_pool(&self.pool).await;
            Ok(File {
                id: FileId(result.last_insert_rowid()),
                name: name.to_string(),
                parent_id: parent,
                is_dir,
                created_at,
            })
        })
    }

    fn create_version<'a>(
        &'a self,
        file_id: FileId,
        chunk_list: ChunkList,
        comment: Option<String>,
    ) -> BoxFuture<'a, Result<Version, FolioError>> {
        Box::pin(async move {
            let created_at = now();
            let size = chunk_list.total_size();

            let mut tx = self.pool.begin().await.map_err(db_err)?;
            let result = sqlx::query(
                "INSERT INTO versions(file_id, size, created_at, comment) VALUES (?, ?, ?, ?)",
            )
            .bind(file_id.0)
            .bind(size as i64)
            .bind(created_at)
            .bind(comment.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            let version_rowid = result.last_insert_rowid();

            for (seq, chunk) in chunk_list.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO chunks(version_id, seq, hash, offset, length) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(version_rowid)
                .bind(seq as i64)
                .bind(&chunk.hash.as_bytes()[..])
                .bind(chunk.offset as i64)
                .bind(chunk.length as i64)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            bump_tree_conn(&mut tx).await.map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;

            Ok(Version {
                id: VersionId(version_rowid),
                file_id,
                size,
                chunk_list,
                created_at,
                comment,
                deleted: false,
            })
        })
    }

    fn create_file_with_version<'a>(
        &'a self,
        name: &'a str,
        parent: Option<FileId>,
        chunk_list: ChunkList,
        comment: Option<String>,
    ) -> BoxFuture<'a, Result<(File, Version), FolioError>> {
        Box::pin(async move {
            let created_at = now();
            let size = chunk_list.total_size();

            // 单事务：文件 + 版本 + 块引用要么全落库，要么全不落库。
            let mut tx = self.pool.begin().await.map_err(db_err)?;

            let file_res = sqlx::query(
                "INSERT INTO files(name, parent_id, is_dir, created_at) VALUES (?, ?, ?, ?)",
            )
            .bind(name)
            .bind(parent.map(|p| p.0))
            .bind(false)
            .bind(created_at)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            let file_rowid = file_res.last_insert_rowid();

            let ver_res = sqlx::query(
                "INSERT INTO versions(file_id, size, created_at, comment) VALUES (?, ?, ?, ?)",
            )
            .bind(file_rowid)
            .bind(size as i64)
            .bind(created_at)
            .bind(comment.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            let version_rowid = ver_res.last_insert_rowid();

            for (seq, chunk) in chunk_list.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO chunks(version_id, seq, hash, offset, length) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(version_rowid)
                .bind(seq as i64)
                .bind(&chunk.hash.as_bytes()[..])
                .bind(chunk.offset as i64)
                .bind(chunk.length as i64)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }

            bump_tree_conn(&mut tx).await.map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;

            let file = File {
                id: FileId(file_rowid),
                name: name.to_string(),
                parent_id: parent,
                is_dir: false,
                created_at,
            };
            let version = Version {
                id: VersionId(version_rowid),
                file_id: FileId(file_rowid),
                size,
                chunk_list,
                created_at,
                comment,
                deleted: false,
            };
            Ok((file, version))
        })
    }

    fn commit_version_cas<'a>(
        &'a self,
        file_id: FileId,
        parent_version: i64,
        chunk_list: ChunkList,
        comment: Option<String>,
    ) -> BoxFuture<'a, Result<Version, CommitError>> {
        Box::pin(async move {
            let mut conn = self
                .pool
                .acquire()
                .await
                .map_err(|e| CommitError::Other(db_err(e)))?;
            // BEGIN IMMEDIATE：立即取得写锁，串行化“校验 + 插入”，避免并发双写。
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut *conn)
                .await
                .map_err(|e| CommitError::Other(db_err(e)))?;
            let outcome = commit_cas_inner(
                &mut conn,
                file_id,
                parent_version,
                &chunk_list,
                comment.as_deref(),
            )
            .await;
            match outcome {
                Ok(version) => {
                    sqlx::query("COMMIT")
                        .execute(&mut *conn)
                        .await
                        .map_err(|e| CommitError::Other(db_err(e)))?;
                    Ok(version)
                }
                Err(e) => {
                    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                    Err(e)
                }
            }
        })
    }

    fn get_manifest(&self, file_id: FileId) -> BoxFuture<'_, Result<Option<Version>, FolioError>> {
        Box::pin(async move {
            let row = sqlx::query(
                "SELECT id, size, created_at, comment, deleted FROM versions \
                 WHERE file_id = ? ORDER BY id DESC LIMIT 1",
            )
            .bind(file_id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;

            let Some(row) = row else {
                return Ok(None);
            };
            let vid = row.try_get::<i64, _>("id").map_err(db_err)?;
            let size = row.try_get::<i64, _>("size").map_err(db_err)?;
            let created_at = row.try_get::<i64, _>("created_at").map_err(db_err)?;
            let comment = row
                .try_get::<Option<String>, _>("comment")
                .map_err(db_err)?;
            let deleted = row.try_get::<i64, _>("deleted").map_err(db_err)? != 0;

            let chunk_rows = sqlx::query(
                "SELECT hash, offset, length FROM chunks WHERE version_id = ? ORDER BY seq ASC",
            )
            .bind(vid)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

            let mut chunk_list = ChunkList::new();
            for row in chunk_rows {
                let hash = row.try_get::<Vec<u8>, _>("hash").map_err(db_err)?;
                let offset = row.try_get::<i64, _>("offset").map_err(db_err)?;
                let length = row.try_get::<i64, _>("length").map_err(db_err)?;
                let raw: [u8; 32] = hash
                    .as_slice()
                    .try_into()
                    .map_err(|_| FolioError::metadata("corrupt chunk hash length"))?;
                chunk_list.push(ChunkRef::new(
                    BlockHash::from_bytes(raw),
                    offset as u64,
                    length as u32,
                ));
            }

            Ok(Some(Version {
                id: VersionId(vid),
                file_id,
                size: size as u64,
                chunk_list,
                created_at,
                comment,
                deleted,
            }))
        })
    }

    fn list_children(
        &self,
        parent: Option<FileId>,
    ) -> BoxFuture<'_, Result<Vec<File>, FolioError>> {
        Box::pin(async move {
            let rows = match parent {
                Some(p) => {
                    sqlx::query(
                        "SELECT id, name, parent_id, is_dir, created_at FROM files \
                         WHERE parent_id = ? ORDER BY name",
                    )
                    .bind(p.0)
                    .fetch_all(&self.pool)
                    .await
                }
                None => {
                    sqlx::query(
                        "SELECT id, name, parent_id, is_dir, created_at FROM files \
                         WHERE parent_id IS NULL ORDER BY name",
                    )
                    .fetch_all(&self.pool)
                    .await
                }
            }
            .map_err(db_err)?;

            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                out.push(row_to_file(&row)?);
            }
            Ok(out)
        })
    }

    fn delete_version(&self, version_id: VersionId) -> BoxFuture<'_, Result<(), FolioError>> {
        Box::pin(async move {
            let mut tx = self.pool.begin().await.map_err(db_err)?;
            // 只删块引用与版本行，绝不删块本身（GC 负责）。
            sqlx::query("DELETE FROM chunks WHERE version_id = ?")
                .bind(version_id.0)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            sqlx::query("DELETE FROM versions WHERE id = ?")
                .bind(version_id.0)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            bump_tree_conn(&mut tx).await.map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            Ok(())
        })
    }

    fn list_versions(&self, file_id: FileId) -> BoxFuture<'_, Result<Vec<Version>, FolioError>> {
        Box::pin(async move {
            let rows = sqlx::query(
                "SELECT id, size, created_at, comment, deleted FROM versions \
                 WHERE file_id = ? ORDER BY id ASC",
            )
            .bind(file_id.0)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let vid = row.try_get::<i64, _>("id").map_err(db_err)?;
                let size = row.try_get::<i64, _>("size").map_err(db_err)?;
                let created_at = row.try_get::<i64, _>("created_at").map_err(db_err)?;
                let comment = row
                    .try_get::<Option<String>, _>("comment")
                    .map_err(db_err)?;
                let deleted = row.try_get::<i64, _>("deleted").map_err(db_err)? != 0;
                let chunk_list = load_chunks(&self.pool, vid).await?;
                out.push(Version {
                    id: VersionId(vid),
                    file_id,
                    size: size as u64,
                    chunk_list,
                    created_at,
                    comment,
                    deleted,
                });
            }
            Ok(out)
        })
    }

    fn delete_file(&self, file_id: FileId) -> BoxFuture<'_, Result<(), FolioError>> {
        Box::pin(async move {
            // 只删 files 行；子节点/版本由调用方先行删除或由外键级联。块不删。
            sqlx::query("DELETE FROM files WHERE id = ?")
                .bind(file_id.0)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            let _ = bump_tree_pool(&self.pool).await;
            Ok(())
        })
    }

    fn rename_file<'a>(
        &'a self,
        file_id: FileId,
        new_parent: Option<FileId>,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<File, FolioError>> {
        Box::pin(async move {
            sqlx::query("UPDATE files SET parent_id = ?, name = ? WHERE id = ?")
                .bind(new_parent.map(|p| p.0))
                .bind(new_name)
                .bind(file_id.0)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            let row = sqlx::query(
                "SELECT id, name, parent_id, is_dir, created_at FROM files WHERE id = ?",
            )
            .bind(file_id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
            let _ = bump_tree_pool(&self.pool).await;
            match row {
                Some(row) => row_to_file(&row),
                None => Err(FolioError::metadata("file not found after rename")),
            }
        })
    }

    fn try_reserve_upload<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<bool, FolioError>> {
        Box::pin(async move {
            let now = now();
            // 方案 A：先按 TTL 懒清理过期预约（timeout_at < now），再插入；
            // 空闲时过期行会残留，P6 后台任务统一清理两张表（见 docs/p3-acceptance.md）。
            sqlx::query("DELETE FROM pending_uploads WHERE timeout_at < ?")
                .bind(now)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            let res = sqlx::query(
                "INSERT INTO pending_uploads(path, timeout_at) VALUES (?, ?) \
                 ON CONFLICT(path) DO NOTHING",
            )
            .bind(path)
            .bind(now + UPLOAD_RESERVE_TTL_SECS)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(res.rows_affected() == 1)
        })
    }

    fn release_upload<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FolioError>> {
        Box::pin(async move {
            sqlx::query("DELETE FROM pending_uploads WHERE path = ?")
                .bind(path)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            Ok(())
        })
    }

    fn delete_version_cas(
        &self,
        file_id: FileId,
        parent_version: i64,
        comment: Option<String>,
    ) -> BoxFuture<'_, Result<Version, CommitError>> {
        Box::pin(async move {
            let mut conn = self
                .pool
                .acquire()
                .await
                .map_err(|e| CommitError::Other(db_err(e)))?;
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut *conn)
                .await
                .map_err(|e| CommitError::Other(db_err(e)))?;
            let res =
                delete_tombstone_inner(&mut conn, file_id, parent_version, comment.as_deref())
                    .await;
            match res {
                Ok(v) => {
                    sqlx::query("COMMIT")
                        .execute(&mut *conn)
                        .await
                        .map_err(|e| CommitError::Other(db_err(e)))?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                    Err(e)
                }
            }
        })
    }

    fn restore_deleted(&self, file_id: FileId) -> BoxFuture<'_, Result<Version, FolioError>> {
        Box::pin(async move {
            let mut conn = self.pool.acquire().await.map_err(db_err)?;
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut *conn)
                .await
                .map_err(db_err)?;
            // 删除最新墓碑版本；前一个版本自动成为 HEAD。
            let tomb: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM versions WHERE file_id = ? AND deleted = 1 ORDER BY id DESC LIMIT 1",
            )
            .bind(file_id.0)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
            let res = match tomb {
                Some(tid) => {
                    sqlx::query("DELETE FROM trash WHERE version_id = ?")
                        .bind(tid)
                        .execute(&mut *conn)
                        .await
                        .map_err(db_err)?;
                    sqlx::query("DELETE FROM versions WHERE id = ?")
                        .bind(tid)
                        .execute(&mut *conn)
                        .await
                        .map_err(db_err)?;
                    let head = load_head_version(&mut conn, file_id).await?;
                    Ok(head)
                }
                None => Err(FolioError::metadata("file is not deleted")),
            };
            if res.is_ok() {
                sqlx::query("COMMIT")
                    .execute(&mut *conn)
                    .await
                    .map_err(db_err)?;
            } else {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            }
            res
        })
    }

    fn list_trash(&self) -> BoxFuture<'_, Result<Vec<TrashEntry>, FolioError>> {
        Box::pin(async move {
            let rows = sqlx::query(
                "SELECT file_id, path, deleted_at, version_id FROM trash ORDER BY deleted_at DESC",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                out.push((
                    FileId(r.try_get::<i64, _>("file_id").map_err(db_err)?),
                    r.try_get::<String, _>("path").map_err(db_err)?,
                    r.try_get::<i64, _>("deleted_at").map_err(db_err)?,
                    r.try_get::<i64, _>("version_id").map_err(db_err)?,
                ));
            }
            Ok(out)
        })
    }

    fn purge_expired_trash(&self, cutoff_ts: i64) -> BoxFuture<'_, Result<u64, FolioError>> {
        Box::pin(async move {
            let mut conn = self.pool.acquire().await.map_err(db_err)?;
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut *conn)
                .await
                .map_err(db_err)?;
            let res = purge_trash_inner(&mut conn, cutoff_ts).await;
            match res {
                Ok(n) => {
                    if n > 0 {
                        bump_tree_conn(&mut conn).await.map_err(db_err)?;
                    }
                    sqlx::query("COMMIT")
                        .execute(&mut *conn)
                        .await
                        .map_err(db_err)?;
                    Ok(n)
                }
                Err(e) => {
                    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                    Err(e)
                }
            }
        })
    }

    fn list_children_with_head(
        &self,
        parent: Option<FileId>,
    ) -> BoxFuture<'_, Result<Vec<DirEntryInfo>, FolioError>> {
        Box::pin(async move {
            let sql = "SELECT f.id, f.name, f.parent_id, f.is_dir, f.created_at, \
                       COALESCE(v.id, 0) AS vid, COALESCE(v.size, 0) AS vsize, \
                       COALESCE(v.deleted, 0) AS vdeleted \
                       FROM files f \
                       LEFT JOIN versions v ON v.id = (SELECT MAX(id) FROM versions WHERE file_id = f.id) \
                       WHERE parent_id IS NULL ORDER BY f.name";
            let sql_some = "SELECT f.id, f.name, f.parent_id, f.is_dir, f.created_at, \
                       COALESCE(v.id, 0) AS vid, COALESCE(v.size, 0) AS vsize, \
                       COALESCE(v.deleted, 0) AS vdeleted \
                       FROM files f \
                       LEFT JOIN versions v ON v.id = (SELECT MAX(id) FROM versions WHERE file_id = f.id) \
                       WHERE f.parent_id = ? ORDER BY f.name";
            let rows = match parent {
                Some(p) => sqlx::query(sql_some)
                    .bind(p.0)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(db_err)?,
                None => sqlx::query(sql)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(db_err)?,
            };
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let file = File {
                    id: FileId(r.try_get::<i64, _>("id").map_err(db_err)?),
                    name: r.try_get::<String, _>("name").map_err(db_err)?,
                    parent_id: r
                        .try_get::<Option<i64>, _>("parent_id")
                        .map_err(db_err)?
                        .map(FileId),
                    is_dir: r.try_get::<i64, _>("is_dir").map_err(db_err)? != 0,
                    created_at: r.try_get::<i64, _>("created_at").map_err(db_err)?,
                };
                out.push(DirEntryInfo {
                    version_id: r.try_get::<i64, _>("vid").map_err(db_err)?,
                    size: r.try_get::<i64, _>("vsize").map_err(db_err)? as u64,
                    deleted: r.try_get::<i64, _>("vdeleted").map_err(db_err)? != 0,
                    file,
                });
            }
            Ok(out)
        })
    }

    fn tree_version(&self) -> BoxFuture<'_, Result<i64, FolioError>> {
        Box::pin(async move {
            let v: Option<i64> = sqlx::query_scalar("SELECT version FROM tree_state WHERE id = 1")
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
            Ok(v.unwrap_or(0))
        })
    }

    fn commit_tree_cas(
        &self,
        parent_tree_version: i64,
        ops: Vec<TreeOp>,
    ) -> BoxFuture<'_, Result<TreeCommitOutcome, TreeCommitError>> {
        Box::pin(async move {
            let mut conn = self
                .pool
                .acquire()
                .await
                .map_err(|e| TreeCommitError::Other(db_err(e)))?;
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut *conn)
                .await
                .map_err(|e| TreeCommitError::Other(db_err(e)))?;
            let outcome = tree_commit_inner(&mut conn, parent_tree_version, &ops).await;
            match outcome {
                Ok(v) => {
                    sqlx::query("COMMIT")
                        .execute(&mut *conn)
                        .await
                        .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                    Err(e)
                }
            }
        })
    }
}

/// 全局树版本 +1（在给定连接/事务内）。
async fn bump_tree_conn(conn: &mut sqlx::SqliteConnection) -> Result<i64, sqlx::Error> {
    sqlx::query("INSERT OR IGNORE INTO tree_state(id, version) VALUES (1, 0)")
        .execute(&mut *conn)
        .await?;
    sqlx::query("UPDATE tree_state SET version = version + 1 WHERE id = 1")
        .execute(&mut *conn)
        .await?;
    sqlx::query_scalar("SELECT version FROM tree_state WHERE id = 1")
        .fetch_one(&mut *conn)
        .await
}

/// 全局树版本 +1（连接池，用于无显式事务的写方法）。
async fn bump_tree_pool(pool: &SqlitePool) -> Result<i64, FolioError> {
    let mut conn = pool.acquire().await.map_err(db_err)?;
    bump_tree_conn(&mut conn).await.map_err(db_err)
}

async fn delete_tombstone_inner(
    conn: &mut sqlx::SqliteConnection,
    file_id: FileId,
    parent_version: i64,
    comment: Option<&str>,
) -> Result<Version, CommitError> {
    let current: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM versions WHERE file_id = ?")
            .bind(file_id.0)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| CommitError::Other(db_err(e)))?;
    if current != parent_version {
        return Err(CommitError::Conflict {
            current_version: current,
        });
    }
    let created_at = now();
    let res = sqlx::query(
        "INSERT INTO versions(file_id, size, created_at, comment, deleted) VALUES (?, 0, ?, ?, 1)",
    )
    .bind(file_id.0)
    .bind(created_at)
    .bind(comment)
    .execute(&mut *conn)
    .await
    .map_err(|e| CommitError::Other(db_err(e)))?;
    let vid = res.last_insert_rowid();
    // 记录路径（供回收站/审计）
    let path = path_for_file(conn, file_id).await.unwrap_or_default();
    sqlx::query("INSERT INTO trash(file_id, path, deleted_at, version_id) VALUES (?, ?, ?, ?)")
        .bind(file_id.0)
        .bind(&path)
        .bind(created_at)
        .bind(vid)
        .execute(&mut *conn)
        .await
        .map_err(|e| CommitError::Other(db_err(e)))?;
    bump_tree_conn(conn)
        .await
        .map_err(|e| CommitError::Other(db_err(e)))?;
    Ok(Version {
        id: VersionId(vid),
        file_id,
        size: 0,
        chunk_list: ChunkList::new(),
        created_at,
        comment: comment.map(|s| s.to_string()),
        deleted: true,
    })
}

async fn path_for_file(
    conn: &mut sqlx::SqliteConnection,
    file_id: FileId,
) -> Result<String, FolioError> {
    let mut cur = file_id;
    let mut parts = Vec::new();
    for _ in 0..64 {
        let row = sqlx::query("SELECT name, parent_id FROM files WHERE id = ?")
            .bind(cur.0)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
        match row {
            Some(r) => {
                parts.push(r.try_get::<String, _>("name").map_err(db_err)?);
                match r.try_get::<Option<i64>, _>("parent_id").map_err(db_err)? {
                    Some(p) => cur = FileId(p),
                    None => break,
                }
            }
            None => break,
        }
    }
    parts.reverse();
    Ok(format!("/{}", parts.join("/")))
}

async fn load_head_version(
    conn: &mut sqlx::SqliteConnection,
    file_id: FileId,
) -> Result<Version, FolioError> {
    let row = sqlx::query(
        "SELECT id, size, created_at, comment, deleted FROM versions \
         WHERE file_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(file_id.0)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(Version {
            id: VersionId(0),
            file_id,
            size: 0,
            chunk_list: ChunkList::new(),
            created_at: 0,
            comment: None,
            deleted: true,
        });
    };
    let vid = row.try_get::<i64, _>("id").map_err(db_err)?;
    Ok(Version {
        id: VersionId(vid),
        file_id,
        size: row.try_get::<i64, _>("size").map_err(db_err)? as u64,
        chunk_list: load_chunks_from(conn, vid).await?,
        created_at: row.try_get::<i64, _>("created_at").map_err(db_err)?,
        comment: row
            .try_get::<Option<String>, _>("comment")
            .map_err(db_err)?,
        deleted: row.try_get::<i64, _>("deleted").map_err(db_err)? != 0,
    })
}

async fn load_chunks_from(
    conn: &mut sqlx::SqliteConnection,
    version_id: i64,
) -> Result<ChunkList, FolioError> {
    let rows = sqlx::query(
        "SELECT hash, offset, length FROM chunks WHERE version_id = ? ORDER BY seq ASC",
    )
    .bind(version_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let mut cl = ChunkList::new();
    for row in rows {
        let h = row.try_get::<Vec<u8>, _>("hash").map_err(db_err)?;
        let raw: [u8; 32] = h
            .as_slice()
            .try_into()
            .map_err(|_| FolioError::metadata("corrupt chunk hash length"))?;
        cl.push(ChunkRef::new(
            BlockHash::from_bytes(raw),
            row.try_get::<i64, _>("offset").map_err(db_err)? as u64,
            row.try_get::<i64, _>("length").map_err(db_err)? as u32,
        ));
    }
    Ok(cl)
}

/// 读取某版本的全部块引用（按 seq 升序）。
async fn load_chunks(pool: &SqlitePool, version_id: i64) -> Result<ChunkList, FolioError> {
    let rows = sqlx::query(
        "SELECT hash, offset, length FROM chunks WHERE version_id = ? ORDER BY seq ASC",
    )
    .bind(version_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let mut chunk_list = ChunkList::new();
    for row in rows {
        let hash = row.try_get::<Vec<u8>, _>("hash").map_err(db_err)?;
        let offset = row.try_get::<i64, _>("offset").map_err(db_err)?;
        let length = row.try_get::<i64, _>("length").map_err(db_err)?;
        let raw: [u8; 32] = hash
            .as_slice()
            .try_into()
            .map_err(|_| FolioError::metadata("corrupt chunk hash length"))?;
        chunk_list.push(ChunkRef::new(
            BlockHash::from_bytes(raw),
            offset as u64,
            length as u32,
        ));
    }
    Ok(chunk_list)
}
fn row_to_file(row: &sqlx::sqlite::SqliteRow) -> Result<File, FolioError> {
    Ok(File {
        id: FileId(row.try_get::<i64, _>("id").map_err(db_err)?),
        name: row.try_get::<String, _>("name").map_err(db_err)?,
        parent_id: row
            .try_get::<Option<i64>, _>("parent_id")
            .map_err(db_err)?
            .map(FileId),
        is_dir: row.try_get::<bool, _>("is_dir").map_err(db_err)?,
        created_at: row.try_get::<i64, _>("created_at").map_err(db_err)?,
    })
}

/// 执行所有尚未应用的迁移（以 `schema_migrations` 记录已应用项）。
async fn run_migrations(pool: &SqlitePool) -> Result<(), FolioError> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
             name TEXT PRIMARY KEY, applied_at INTEGER NOT NULL)",
    )
    .execute(pool)
    .await
    .map_err(db_err)?;

    let applied: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT name FROM schema_migrations")
            .fetch_all(pool)
            .await
            .map_err(db_err)?
            .into_iter()
            .collect();

    for &(name, sql) in MIGRATIONS {
        if applied.contains(name) {
            continue;
        }
        let mut tx = pool.begin().await.map_err(db_err)?;
        sqlx::raw_sql(sql).execute(&mut *tx).await.map_err(db_err)?;
        sqlx::query("INSERT INTO schema_migrations(name, applied_at) VALUES (?, ?)")
            .bind(name)
            .bind(now())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
    }
    Ok(())
}

async fn commit_cas_inner(
    conn: &mut sqlx::SqliteConnection,
    file_id: FileId,
    parent_version: i64,
    chunk_list: &ChunkList,
    comment: Option<&str>,
) -> Result<Version, CommitError> {
    let current: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM versions WHERE file_id = ?")
            .bind(file_id.0)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| CommitError::Other(db_err(e)))?;
    if current != parent_version {
        return Err(CommitError::Conflict {
            current_version: current,
        });
    }
    let size = chunk_list.total_size();
    let created_at = now();
    let res =
        sqlx::query("INSERT INTO versions(file_id, size, created_at, comment) VALUES (?, ?, ?, ?)")
            .bind(file_id.0)
            .bind(size as i64)
            .bind(created_at)
            .bind(comment)
            .execute(&mut *conn)
            .await
            .map_err(|e| CommitError::Other(db_err(e)))?;
    let version_rowid = res.last_insert_rowid();
    for (seq, chunk) in chunk_list.iter().enumerate() {
        sqlx::query(
            "INSERT INTO chunks(version_id, seq, hash, offset, length) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(version_rowid)
        .bind(seq as i64)
        .bind(&chunk.hash.as_bytes()[..])
        .bind(chunk.offset as i64)
        .bind(chunk.length as i64)
        .execute(&mut *conn)
        .await
        .map_err(|e| CommitError::Other(db_err(e)))?;
    }
    bump_tree_conn(conn)
        .await
        .map_err(|e| CommitError::Other(db_err(e)))?;
    Ok(Version {
        id: VersionId(version_rowid),
        file_id,
        size,
        chunk_list: chunk_list.clone(),
        created_at,
        comment: comment.map(|s| s.to_string()),
        deleted: false,
    })
}

/// sqlx 错误统一归入 [`FolioError::Metadata`]。
fn db_err(e: sqlx::Error) -> FolioError {
    FolioError::Metadata(e.to_string())
}

/// 当前 Unix 秒。
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 路径分段（忽略空段）。
fn path_segs(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// 在连接上按路径解析节点：返回 `(file_id, is_dir)`。
async fn resolve_path_conn(
    conn: &mut sqlx::SqliteConnection,
    segs: &[String],
) -> Result<Option<(i64, bool)>, sqlx::Error> {
    let mut parent: Option<i64> = None;
    let mut cur: Option<(i64, bool)> = None;
    for seg in segs {
        let row = match parent {
            None => {
                sqlx::query("SELECT id, is_dir FROM files WHERE parent_id IS NULL AND name = ?")
                    .bind(seg)
                    .fetch_optional(&mut *conn)
                    .await?
            }
            Some(pid) => {
                sqlx::query("SELECT id, is_dir FROM files WHERE parent_id = ? AND name = ?")
                    .bind(pid)
                    .bind(seg)
                    .fetch_optional(&mut *conn)
                    .await?
            }
        };
        match row {
            None => return Ok(None),
            Some(r) => {
                let id: i64 = sqlx::Row::try_get(&r, "id")?;
                let is_dir: i64 = sqlx::Row::try_get(&r, "is_dir")?;
                let is_dir = is_dir != 0;
                parent = Some(id);
                cur = Some((id, is_dir));
            }
        }
    }
    Ok(cur)
}

/// 解析并**自动创建**缺失的父目录链；返回父目录 id（None=根）。
async fn resolve_or_create_parent_conn(
    conn: &mut sqlx::SqliteConnection,
    segs: &[String],
) -> Result<Option<i64>, sqlx::Error> {
    let mut parent: Option<i64> = None;
    for seg in segs {
        let existing = match parent {
            None => {
                sqlx::query("SELECT id, is_dir FROM files WHERE parent_id IS NULL AND name = ?")
                    .bind(seg)
                    .fetch_optional(&mut *conn)
                    .await?
            }
            Some(pid) => {
                sqlx::query("SELECT id, is_dir FROM files WHERE parent_id = ? AND name = ?")
                    .bind(pid)
                    .bind(seg)
                    .fetch_optional(&mut *conn)
                    .await?
            }
        };
        match existing {
            Some(r) => {
                let id: i64 = sqlx::Row::try_get(&r, "id")?;
                let is_dir: i64 = sqlx::Row::try_get(&r, "is_dir")?;
                if is_dir == 0 {
                    return Err(sqlx::Error::Protocol(format!("not a directory: {seg}")));
                }
                parent = Some(id);
            }
            None => {
                let r = sqlx::query(
                    "INSERT INTO files(name, parent_id, is_dir, created_at) VALUES (?, ?, 1, ?)",
                )
                .bind(seg)
                .bind(parent)
                .bind(now())
                .execute(&mut *conn)
                .await?;
                parent = Some(r.last_insert_rowid());
            }
        }
    }
    Ok(parent)
}

async fn current_version_conn(
    conn: &mut sqlx::SqliteConnection,
    file_id: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM versions WHERE file_id = ?")
        .bind(file_id)
        .fetch_one(&mut *conn)
        .await
}

/// 读取当前树版本（不修改；缺行则初始化）。
async fn read_tree_version_conn(conn: &mut sqlx::SqliteConnection) -> Result<i64, sqlx::Error> {
    sqlx::query("INSERT OR IGNORE INTO tree_state(id, version) VALUES (1, 0)")
        .execute(&mut *conn)
        .await?;
    sqlx::query_scalar("SELECT version FROM tree_state WHERE id = 1")
        .fetch_one(&mut *conn)
        .await
}

/// 在给定连接/事务内插入一个新版本及块引用（不校验 parent_version）。
async fn insert_version_conn(
    conn: &mut sqlx::SqliteConnection,
    file_id: FileId,
    chunk_list: &ChunkList,
    comment: Option<&str>,
) -> Result<i64, FolioError> {
    let size = chunk_list.total_size();
    let created_at = now();
    let res =
        sqlx::query("INSERT INTO versions(file_id, size, created_at, comment) VALUES (?, ?, ?, ?)")
            .bind(file_id.0)
            .bind(size as i64)
            .bind(created_at)
            .bind(comment)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    let version_rowid = res.last_insert_rowid();
    for (seq, chunk) in chunk_list.iter().enumerate() {
        sqlx::query(
            "INSERT INTO chunks(version_id, seq, hash, offset, length) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(version_rowid)
        .bind(seq as i64)
        .bind(&chunk.hash.as_bytes()[..])
        .bind(chunk.offset as i64)
        .bind(chunk.length as i64)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    }
    Ok(version_rowid)
}

/// 树级提交核心（在已开启的 BEGIN IMMEDIATE 事务内执行）。
async fn tree_commit_inner(
    conn: &mut sqlx::SqliteConnection,
    parent_tree_version: i64,
    ops: &[TreeOp],
) -> Result<TreeCommitOutcome, TreeCommitError> {
    let current_tree: i64 = read_tree_version_conn(conn)
        .await
        .map_err(|e| TreeCommitError::Other(db_err(e)))?;
    if current_tree != parent_tree_version {
        return Err(TreeCommitError::Conflict {
            current_tree_version: current_tree,
            path: None,
            current_version: None,
        });
    }
    let mut results: Vec<TreeOpResult> = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            TreeOp::Put {
                path,
                chunk_list,
                parent_version,
                comment,
            } => {
                let segs = path_segs(path);
                if segs.is_empty() {
                    return Err(TreeCommitError::Other(FolioError::metadata(
                        "empty path in tree put",
                    )));
                }
                let file_id = match resolve_path_conn(conn, &segs)
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?
                {
                    Some((id, false)) => {
                        let cur = current_version_conn(conn, id)
                            .await
                            .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                        if let Some(pv) = parent_version {
                            if *pv != cur {
                                return Err(TreeCommitError::Conflict {
                                    current_tree_version: current_tree,
                                    path: Some(path.clone()),
                                    current_version: Some(cur),
                                });
                            }
                        }
                        id
                    }
                    Some((_, true)) => {
                        return Err(TreeCommitError::Other(FolioError::metadata(format!(
                            "is a directory: {path}"
                        ))));
                    }
                    None => {
                        if let Some(pv) = parent_version {
                            if *pv != 0 {
                                return Err(TreeCommitError::Conflict {
                                    current_tree_version: current_tree,
                                    path: Some(path.clone()),
                                    current_version: Some(0),
                                });
                            }
                        }
                        let parent = resolve_or_create_parent_conn(conn, &segs[..segs.len() - 1])
                            .await
                            .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                        let name = segs.last().expect("non-empty");
                        let r = sqlx::query(
                            "INSERT INTO files(name, parent_id, is_dir, created_at) VALUES (?, ?, 0, ?)",
                        )
                        .bind(name)
                        .bind(parent)
                        .bind(now())
                        .execute(&mut *conn)
                        .await
                        .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                        r.last_insert_rowid()
                    }
                };
                let vid =
                    insert_version_conn(conn, FileId(file_id), chunk_list, comment.as_deref())
                        .await
                        .map_err(TreeCommitError::Other)?;
                // 覆盖/恢复后清除该文件的回收站记录
                sqlx::query("DELETE FROM trash WHERE file_id = ?")
                    .bind(file_id)
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                results.push(TreeOpResult {
                    path: path.clone(),
                    version_id: vid,
                });
            }
            TreeOp::Delete {
                path,
                parent_version,
            } => {
                let segs = path_segs(path);
                let Some((file_id, false)) = resolve_path_conn(conn, &segs)
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?
                else {
                    return Err(TreeCommitError::Other(FolioError::metadata(format!(
                        "file not found: {path}"
                    ))));
                };
                let cur = current_version_conn(conn, file_id)
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                if let Some(pv) = parent_version {
                    if *pv != cur {
                        return Err(TreeCommitError::Conflict {
                            current_tree_version: current_tree,
                            path: Some(path.clone()),
                            current_version: Some(cur),
                        });
                    }
                }
                let created_at = now();
                let r = sqlx::query(
                    "INSERT INTO versions(file_id, size, created_at, comment, deleted) \
                     VALUES (?, 0, ?, NULL, 1)",
                )
                .bind(file_id)
                .bind(created_at)
                .execute(&mut *conn)
                .await
                .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                let vid = r.last_insert_rowid();
                let full = path_for_file(conn, FileId(file_id))
                    .await
                    .unwrap_or_else(|_| path.clone());
                sqlx::query(
                    "INSERT INTO trash(file_id, path, deleted_at, version_id) VALUES (?, ?, ?, ?) \
                     ON CONFLICT(file_id) DO UPDATE SET path = excluded.path, \
                        deleted_at = excluded.deleted_at, version_id = excluded.version_id",
                )
                .bind(file_id)
                .bind(&full)
                .bind(created_at)
                .bind(vid)
                .execute(&mut *conn)
                .await
                .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                results.push(TreeOpResult {
                    path: path.clone(),
                    version_id: vid,
                });
            }
            TreeOp::Rename {
                from,
                to,
                parent_version,
            } => {
                let fsegs = path_segs(from);
                let tsegs = path_segs(to);
                if fsegs.is_empty() || tsegs.is_empty() {
                    return Err(TreeCommitError::Other(FolioError::metadata(
                        "empty path in tree rename",
                    )));
                }
                let Some((file_id, is_dir)) = resolve_path_conn(conn, &fsegs)
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?
                else {
                    return Err(TreeCommitError::Other(FolioError::metadata(format!(
                        "file not found: {from}"
                    ))));
                };
                let cur = current_version_conn(conn, file_id)
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                if let Some(pv) = parent_version {
                    if *pv != cur {
                        return Err(TreeCommitError::Conflict {
                            current_tree_version: current_tree,
                            path: Some(from.clone()),
                            current_version: Some(cur),
                        });
                    }
                }
                if resolve_path_conn(conn, &tsegs)
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?
                    .is_some()
                {
                    return Err(TreeCommitError::Conflict {
                        current_tree_version: current_tree,
                        path: Some(to.clone()),
                        current_version: None,
                    });
                }
                if is_dir && (to == from || to.starts_with(&format!("{from}/"))) {
                    return Err(TreeCommitError::Other(FolioError::metadata(
                        "cannot move directory into itself",
                    )));
                }
                let new_parent = resolve_or_create_parent_conn(conn, &tsegs[..tsegs.len() - 1])
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                let new_name = tsegs.last().expect("non-empty");
                sqlx::query("UPDATE files SET parent_id = ?, name = ? WHERE id = ?")
                    .bind(new_parent)
                    .bind(new_name)
                    .bind(file_id)
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| TreeCommitError::Other(db_err(e)))?;
                let _ = sqlx::query("UPDATE trash SET path = ? WHERE file_id = ?")
                    .bind(to)
                    .bind(file_id)
                    .execute(&mut *conn)
                    .await;
                results.push(TreeOpResult {
                    path: to.clone(),
                    version_id: cur,
                });
            }
        }
    }
    let new_tree = bump_tree_conn(conn)
        .await
        .map_err(|e| TreeCommitError::Other(db_err(e)))?;
    Ok((new_tree, results))
}

/// 清理过期的回收站条目：删文件的所有版本与块引用、删 files 行与 trash 行（不删块文件）。
async fn purge_trash_inner(
    conn: &mut sqlx::SqliteConnection,
    cutoff_ts: i64,
) -> Result<u64, FolioError> {
    let rows = sqlx::query("SELECT file_id FROM trash WHERE deleted_at < ?")
        .bind(cutoff_ts)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
    let mut n = 0u64;
    for r in rows {
        let file_id: i64 = r.try_get("file_id").map_err(db_err)?;
        sqlx::query(
            "DELETE FROM chunks WHERE version_id IN (SELECT id FROM versions WHERE file_id = ?)",
        )
        .bind(file_id)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
        sqlx::query("DELETE FROM versions WHERE file_id = ?")
            .bind(file_id)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
        sqlx::query("DELETE FROM trash WHERE file_id = ?")
            .bind(file_id)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
        sqlx::query("DELETE FROM files WHERE id = ?")
            .bind(file_id)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDb(PathBuf);

    impl TempDb {
        fn new() -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let mut p = std::env::temp_dir();
            p.push(format!(
                "folio-meta-test-{}-{seq}.sqlite",
                std::process::id()
            ));
            TempDb(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            // 清理 WAL 附属文件。
            let _ = std::fs::remove_file(self.0.with_extension("sqlite-wal"));
            let _ = std::fs::remove_file(self.0.with_extension("sqlite-shm"));
        }
    }

    fn hash(b: u8) -> BlockHash {
        let mut raw = [0u8; 32];
        raw[0] = b;
        BlockHash::from_bytes(raw)
    }

    fn sample_chunks() -> ChunkList {
        let mut cl = ChunkList::new();
        cl.push(ChunkRef::new(hash(1), 0, 100));
        cl.push(ChunkRef::new(hash(2), 100, 200));
        cl
    }

    #[tokio::test]
    async fn purge_trash_removes_old_versions_and_releases_blocks() {
        let store = SqliteMetadataStore::open_in_memory().await.unwrap();
        let f = store.create_file("x.txt", None, false).await.unwrap();
        let mut cl = ChunkList::new();
        cl.push(ChunkRef::new(hash(1), 0, 5));
        let v1 = store.create_version(f.id, cl, None).await.unwrap();
        let d = store.delete_version_cas(f.id, v1.id.0, None).await.unwrap();
        assert!(d.deleted);
        let cutoff = now() + 1;
        assert_eq!(store.purge_expired_trash(cutoff).await.unwrap(), 1);
        assert!(store.get_manifest(f.id).await.unwrap().is_none());
        assert!(store.list_trash().await.unwrap().is_empty());
        assert!(store.list_children(None).await.unwrap().is_empty());
        assert!(
            !store
                .referenced_hashes()
                .await
                .unwrap()
                .contains(hash(1).as_bytes())
        );
    }

    #[tokio::test]
    async fn list_children_with_head_returns_sizes() {
        let store = SqliteMetadataStore::open_in_memory().await.unwrap();
        let f = store.create_file("a.txt", None, false).await.unwrap();
        let mut cl = ChunkList::new();
        cl.push(ChunkRef::new(hash(1), 0, 42));
        let v = store.create_version(f.id, cl, None).await.unwrap();
        let list = store.list_children_with_head(None).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].version_id, v.id.0);
        assert_eq!(list[0].size, 42);
        assert!(!list[0].deleted);
    }

    #[tokio::test]
    async fn tree_commit_is_atomic_and_rename_preserves_version() {
        let store = SqliteMetadataStore::open_in_memory().await.unwrap();
        let f = store.create_file("a.txt", None, false).await.unwrap();
        let mut cl = ChunkList::new();
        cl.push(ChunkRef::new(hash(1), 0, 10));
        let v1 = store.create_version(f.id, cl, None).await.unwrap();
        let tv = store.tree_version().await.unwrap();

        // rename + put 一次提交
        let ops = vec![
            TreeOp::Rename {
                from: "/a.txt".into(),
                to: "/a2.txt".into(),
                parent_version: Some(v1.id.0),
            },
            TreeOp::Put {
                path: "/b.txt".into(),
                chunk_list: ChunkList::new(),
                parent_version: None,
                comment: None,
            },
        ];
        let (ntv, res) = store.commit_tree_cas(tv, ops).await.unwrap();
        assert!(ntv > tv);
        assert_eq!(res.len(), 2);
        let root = store.list_children(None).await.unwrap();
        assert!(root.iter().any(|x| x.name == "a2.txt"));
        assert!(root.iter().any(|x| x.name == "b.txt"));
        // rename 保留版本与块引用
        let a2 = root.iter().find(|x| x.name == "a2.txt").unwrap();
        let m = store.get_manifest(a2.id).await.unwrap().unwrap();
        assert_eq!(m.id, v1.id);
        assert_eq!(
            m.chunk_list,
            ChunkList::from_vec(vec![ChunkRef::new(hash(1), 0, 10)])
        );

        // 原子性：第二个 op 冲突 → 第一个 op 也不生效
        let tv2 = store.tree_version().await.unwrap();
        let ops2 = vec![
            TreeOp::Put {
                path: "/c.txt".into(),
                chunk_list: ChunkList::new(),
                parent_version: None,
                comment: None,
            },
            TreeOp::Delete {
                path: "/b.txt".into(),
                parent_version: Some(999_999),
            },
        ];
        assert!(matches!(
            store.commit_tree_cas(tv2, ops2).await,
            Err(TreeCommitError::Conflict { .. })
        ));
        let root = store.list_children(None).await.unwrap();
        assert!(!root.iter().any(|x| x.name == "c.txt"));

        // 树版本过期 → 冲突
        let ops3 = vec![TreeOp::Put {
            path: "/d.txt".into(),
            chunk_list: ChunkList::new(),
            parent_version: None,
            comment: None,
        }];
        assert!(matches!(
            store.commit_tree_cas(0, ops3).await,
            Err(TreeCommitError::Conflict { .. })
        ));
        let root = store.list_children(None).await.unwrap();
        assert!(!root.iter().any(|x| x.name == "d.txt"));
    }

    #[tokio::test]
    async fn migrations_run_on_empty_db() {
        let db = TempDb::new();
        let store = SqliteMetadataStore::open(db.path())
            .await
            .expect("open applies migrations on empty db");
        let f = store
            .create_file("a.txt", None, false)
            .await
            .expect("create file");
        assert_eq!(f.name, "a.txt");
    }

    #[tokio::test]
    async fn create_and_list_children() {
        let store = SqliteMetadataStore::open_in_memory().await.unwrap();
        let dir = store.create_file("docs", None, true).await.unwrap();
        store
            .create_file("a.txt", Some(dir.id), false)
            .await
            .unwrap();
        store
            .create_file("b.txt", Some(dir.id), false)
            .await
            .unwrap();
        store.create_file("root.txt", None, false).await.unwrap();

        let children = store.list_children(Some(dir.id)).await.unwrap();
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].name, "a.txt");
        assert_eq!(children[1].name, "b.txt");

        let root = store.list_children(None).await.unwrap();
        assert_eq!(root.len(), 2); // docs + root.txt
    }

    #[tokio::test]
    async fn version_roundtrip_and_delete() {
        let store = SqliteMetadataStore::open_in_memory().await.unwrap();
        let f = store.create_file("v.bin", None, false).await.unwrap();
        let cl = sample_chunks();
        let v = store
            .create_version(f.id, cl.clone(), Some("v1".into()))
            .await
            .unwrap();
        assert_eq!(v.size, 300);

        let manifest = store.get_manifest(f.id).await.unwrap().expect("manifest");
        assert_eq!(manifest.id, v.id);
        assert_eq!(manifest.chunk_list, cl);
        assert_eq!(manifest.comment.as_deref(), Some("v1"));

        store.delete_version(v.id).await.unwrap();
        assert!(store.get_manifest(f.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn create_file_with_version_is_atomic() {
        let store = SqliteMetadataStore::open_in_memory().await.unwrap();
        let cl = sample_chunks();
        let (file, version) = store
            .create_file_with_version("new.bin", None, cl.clone(), Some("first".into()))
            .await
            .unwrap();

        assert_eq!(file.name, "new.bin");
        assert!(!file.is_dir);
        assert_eq!(version.file_id, file.id);
        assert_eq!(version.size, 300);

        // 首版本即当前 manifest。
        let manifest = store
            .get_manifest(file.id)
            .await
            .unwrap()
            .expect("manifest");
        assert_eq!(manifest.id, version.id);
        assert_eq!(manifest.chunk_list, cl);

        // 根目录可列出该文件。
        let root = store.list_children(None).await.unwrap();
        assert!(root.iter().any(|f| f.id == file.id));
    }

    #[tokio::test]
    async fn delete_current_version_falls_back_to_previous() {
        let store = SqliteMetadataStore::open_in_memory().await.unwrap();
        let f = store.create_file("multi.bin", None, false).await.unwrap();
        let v1 = store
            .create_version(f.id, sample_chunks(), Some("v1".into()))
            .await
            .unwrap();
        let mut cl2 = ChunkList::new();
        cl2.push(ChunkRef::new(hash(9), 0, 42));
        let v2 = store
            .create_version(f.id, cl2, Some("v2".into()))
            .await
            .unwrap();

        // 当前是 v2。
        assert_eq!(store.get_manifest(f.id).await.unwrap().unwrap().id, v2.id);

        // 删除 current(v2) 后应回退到 v1。
        store.delete_version(v2.id).await.unwrap();
        assert_eq!(store.get_manifest(f.id).await.unwrap().unwrap().id, v1.id);

        // 删除唯一版本后无 manifest（文件行仍在）。
        store.delete_version(v1.id).await.unwrap();
        assert!(store.get_manifest(f.id).await.unwrap().is_none());
    }
}
