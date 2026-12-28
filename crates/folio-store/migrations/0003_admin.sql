-- 0003_admin.sql — P4 Admin API 所需表（users_cache / audit_log）。
-- users_cache：AD 同步结果缓存（P4 仅含本地占位数据，无用户登录系统）。
-- audit_log：管理操作审计（如强制释放锁）。

CREATE TABLE IF NOT EXISTS users_cache (
    username     TEXT    PRIMARY KEY,
    display_name TEXT,
    quota_bytes  INTEGER,          -- NULL = 不限
    synced_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS audit_log (
    id     INTEGER PRIMARY KEY AUTOINCREMENT,
    ts     INTEGER NOT NULL,
    actor  TEXT    NOT NULL,
    action TEXT    NOT NULL,
    target TEXT,
    detail TEXT
);
CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_log(ts);
