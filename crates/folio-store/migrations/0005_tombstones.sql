-- 0005_tombstones.sql — P9 删除传播：墓碑版本 + 回收站表。
-- 删除不物理删文件行，而是提交一个 deleted=1 的“墓碑版本”：
--   * version_id 单调递增，对端可据此发现删除；
--   * 旧块不被删除（GC 负责），可随时恢复至上一版本；
--   * files 行保留原路径，以便恢复与审计。
ALTER TABLE versions ADD COLUMN deleted INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS idx_versions_deleted ON versions(file_id, deleted);

CREATE TABLE IF NOT EXISTS trash (
    file_id     INTEGER PRIMARY KEY,
    path        TEXT    NOT NULL,
    deleted_at  INTEGER NOT NULL,
    version_id  INTEGER NOT NULL
);
