-- 0002_p3.sql — P3 WebDAV 桥接所需的约束与表。
-- 1) 文件名在 (parent, name) 上唯一，用于并发 PUT 同路径时的胜负判定（数据库保证）。
-- 2) pending_uploads：并发 PUT 同路径的“占位/预约”，保证一个成功、一个冲突(409)。
-- 3) locks：WebDAV LockSystem 的持久化后端。

-- 非根目录下同一父目录内名称唯一。
CREATE UNIQUE INDEX IF NOT EXISTS ux_files_child_name
    ON files(parent_id, name) WHERE parent_id IS NOT NULL;
-- 根目录（parent_id IS NULL）内名称唯一（SQLite 中 NULL 之间不相等，需单独索引）。
CREATE UNIQUE INDEX IF NOT EXISTS ux_files_root_name
    ON files(name) WHERE parent_id IS NULL;

-- 并发上传预约表：path 主键即唯一约束；timeout_at 为绝对过期时间（Unix 秒）。
-- 过期记录由“方案 A”在下次预约时顺带清理，P6 后台任务再做全局清理。
CREATE TABLE IF NOT EXISTS pending_uploads (
    path       TEXT    PRIMARY KEY,
    timeout_at INTEGER NOT NULL
);

-- WebDAV 锁表：token 主键；共享锁之外，同一 path 最多一个排它锁（部分唯一索引）。
CREATE TABLE IF NOT EXISTS locks (
    token      TEXT    PRIMARY KEY,
    path       TEXT    NOT NULL,
    principal  TEXT,
    timeout_at INTEGER,
    shared     INTEGER NOT NULL DEFAULT 0,
    deep       INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS ux_locks_exclusive
    ON locks(path) WHERE shared = 0;
