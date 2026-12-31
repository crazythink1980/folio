-- 0006_tree.sql — P9-2 树级原子提交：全局树版本号与变更日志。
-- tree_state: 单行全局版本，每次元数据变更 +1；树级 commit 用 parent_tree_version 做 CAS。
CREATE TABLE IF NOT EXISTS tree_state (
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    version INTEGER NOT NULL
);
INSERT OR IGNORE INTO tree_state(id, version) VALUES (1, 0);
