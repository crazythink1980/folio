//! 本地 `sync_state` 持久化（**独立 SQLite**，与 folio.db 无关）。

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow};
use rusqlite::{Connection, params};

/// 单个路径的同步状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncState {
    /// 上次同步到的远端版本号。
    pub version_id: i64,
    /// 上次同步内容的整文件 BLAKE3。
    pub content_hash: String,
}

/// sync_state 存储。
pub struct StateStore {
    conn: Mutex<Connection>,
}

impl StateStore {
    /// 打开（或创建）本地状态库。
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).context("open sync_state db")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sync_state (\
                path TEXT PRIMARY KEY, version_id INTEGER NOT NULL, \
                content_hash TEXT NOT NULL, updated_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS local_deletions (
                path TEXT PRIMARY KEY, parent_version INTEGER NOT NULL, deleted_at INTEGER NOT NULL);",
        )
        .context("init sync_state schema")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow!("sync_state lock poisoned"))
    }

    /// 读取某远端路径的状态。
    pub fn get(&self, path: &str) -> Result<Option<SyncState>> {
        let conn = self.lock()?;
        let mut stmt =
            conn.prepare("SELECT version_id, content_hash FROM sync_state WHERE path = ?1")?;
        let mut rows = stmt.query(params![path])?;
        if let Some(row) = rows.next()? {
            Ok(Some(SyncState {
                version_id: row.get(0)?,
                content_hash: row.get(1)?,
            }))
        } else {
            Ok(None)
        }
    }

    /// 写入/更新状态。
    pub fn set(&self, path: &str, version_id: i64, content_hash: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO sync_state(path, version_id, content_hash, updated_at) \
             VALUES (?1, ?2, ?3, strftime('%s','now')) \
             ON CONFLICT(path) DO UPDATE SET version_id = excluded.version_id, \
                content_hash = excluded.content_hash, updated_at = excluded.updated_at",
            params![path, version_id, content_hash],
        )?;
        Ok(())
    }

    /// 记录本地删除（待推送到远端），parent_version 为删除前已知远端版本。
    pub fn mark_local_delete(&self, path: &str, parent_version: i64) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO local_deletions(path, parent_version, deleted_at) VALUES (?1, ?2, strftime('%s','now')) \
             ON CONFLICT(path) DO UPDATE SET parent_version = excluded.parent_version",
            params![path, parent_version],
        )?;
        Ok(())
    }

    /// 待推送的本地删除列表（路径 → parent_version）。
    pub fn pending_deletes(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT path, parent_version FROM local_deletions")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 删除推送成功后清除墓碑及 sync_state。
    pub fn clear_local_delete(&self, path: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM local_deletions WHERE path = ?1", params![path])?;
        conn.execute("DELETE FROM sync_state WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// 该路径是否有待推送的本地删除墓碑。
    pub fn has_local_delete(&self, path: &str) -> Result<bool> {
        let conn = self.lock()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM local_deletions WHERE path = ?1",
            params![path],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// 删除某路径的状态（远端已删除时清理）。
    pub fn remove(&self, path: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM sync_state WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// 列出全部状态（供 pull 遍历已知路径）。
    pub fn all(&self) -> Result<Vec<(String, SyncState)>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare("SELECT path, version_id, content_hash FROM sync_state")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                SyncState {
                    version_id: r.get(1)?,
                    content_hash: r.get(2)?,
                },
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_roundtrip() {
        let dir = std::env::temp_dir().join(format!("folio-client-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.sqlite");
        let store = StateStore::open(&db).unwrap();
        assert!(store.get("/a.txt").unwrap().is_none());
        store.set("/a.txt", 3, "deadbeef").unwrap();
        let s = store.get("/a.txt").unwrap().unwrap();
        assert_eq!(s.version_id, 3);
        assert_eq!(s.content_hash, "deadbeef");
        store.set("/a.txt", 4, "cafe").unwrap();
        assert_eq!(store.get("/a.txt").unwrap().unwrap().version_id, 4);
        assert_eq!(store.all().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
