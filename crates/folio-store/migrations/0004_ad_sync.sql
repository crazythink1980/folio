-- 0004_ad_sync.sql — P6 AD 同步所需字段（扩展 users_cache）。
-- P4 的 0003 已建：username(PK) / display_name / quota_bytes / synced_at。
-- 这里补 groups（JSON 数组字符串）与 last_synced_at（最近一次 AD 同步时间，Unix 秒）。
-- 使用 ALTER ADD COLUMN：对既有库无损、幂等（由 schema_migrations 保证只执行一次）。
ALTER TABLE users_cache ADD COLUMN groups TEXT;
ALTER TABLE users_cache ADD COLUMN last_synced_at INTEGER;
CREATE INDEX IF NOT EXISTS idx_users_last_synced ON users_cache(last_synced_at);
