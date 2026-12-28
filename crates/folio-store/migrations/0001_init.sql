-- 0001_init.sql — Folio 元数据初始 schema（文件树 / 版本 / 块引用）。
-- 迁移由 SqliteMetadataStore 在打开空库时自动执行。

CREATE TABLE IF NOT EXISTS files (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT    NOT NULL,
    parent_id  INTEGER REFERENCES files(id) ON DELETE CASCADE,
    is_dir     INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_files_parent ON files(parent_id);

CREATE TABLE IF NOT EXISTS versions (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id    INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    size       INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    comment    TEXT
);
CREATE INDEX IF NOT EXISTS idx_versions_file ON versions(file_id);

CREATE TABLE IF NOT EXISTS chunks (
    version_id INTEGER NOT NULL REFERENCES versions(id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    hash       BLOB    NOT NULL,
    offset     INTEGER NOT NULL,
    length     INTEGER NOT NULL,
    PRIMARY KEY (version_id, seq)
);
