# 备份与恢复演练

本文说明 Folio 的数据布局、备份方式与**恢复演练步骤**。代码实现：`SqliteMetadataStore::backup_to`
（`VACUUM INTO` 全量快照，见 `crates/folio-store/src/sqlite_meta.rs`），并有自动化测试
`crates/folio-store/tests/backup.rs::backup_then_restore_reads_file_list`。

## 数据布局

| 组件 | 位置 | 说明 |
|---|---|---|
| 元数据库 | `folio.db`（+ `folio.db-wal`） | files / versions / chunks / users_cache / audit_log 等（SQLite，WAL 模式） |
| 块存储 | `block_root/`（两级哈希分片） | 按 BLAKE3 内容寻址，**不可变**（写入后不再改内容） |
| 锁库 | `locks.sqlite` | WebDAV 锁（可重建，无需全量备份） |

## 1. folio.db 全量备份（在线一致）

推荐用 SQLite `VACUUM INTO` 生成一致性快照（会把已提交的 WAL 内容并入目标文件）：

```bash
# 方式 A：应用内（folio-store 提供）
#   SqliteMetadataStore::backup_to("/backup/folio-20261108.db")   —— 见测试
# 方式 B：运维直接对在线库执行（与 foliod 共用同一文件时安全，SQLite 会加锁）
sqlite3 /path/to/folio.db "VACUUM INTO '/backup/folio-20261108.db'"
```

WAL 归档（若采用“拷贝文件”的冷备而非 VACUUM INTO）：
```bash
sqlite3 /path/to/folio.db "PRAGMA wal_checkpoint(TRUNCATE);"   # 把 WAL 合并进主库
cp /path/to/folio.db /backup/folio-20261108.db
# 需要时连同 -wal 一起归档
```

> 关键：**块存储要与 folio.db 一起/提前备份**。块内容不可变，用 `rsync` 增量同步 block_root 即可。
> 恢复“较旧元数据 + 较新块”→ 多余块成为孤儿，由 GC 回收（安全）；
> 恢复“较新元数据 + 较旧块”→ 缺块（危险），所以请**先备份块、后备份 db**。

## 2. locks.sqlite（只备份 schema + 当前锁，不做全量）

```bash
# 用 .dump 导出 schema + 当前锁（正确处理引号转义）
sqlite3 /path/to/locks.sqlite ".dump locks" > /backup/locks-20261108.sql
```
恢复：`sqlite3 /path/to/new-locks.sqlite < /backup/locks-20261108.sql`（含建表 + INSERT）。

> ⚠️ **不要**用 `printf(...)` 手工拼接 INSERT：`path` 可能含单引号（如 `/it's.txt` 是合法文件名），
> 手工拼接会语法错误或 SQL 注入。`.dump` 会正确转义单引号，务必用它。

## 3. 恢复演练步骤（恢复 folio.db 到新目录）

1. **停服务**（避免写入）：`kill $(cat foliod.pid)` 或 Ctrl-C。
2. **准备新目录**并放置备份：
   ```bash
   mkdir -p /restore/{blocks}
   cp /backup/folio-20261108.db /restore/folio.db
   rsync -a /path/to/block_root/ /restore/blocks/     # 块与 db 对应
   ```
   > **mtime 注意**：GC 用块文件 mtime 判断是否早于安全窗口。`rsync -a` 会**保留 mtime**；
   > 若用不带 `-p` 的 `cp` 恢复，所有块 mtime 会变成“恢复时间”，GC 会在安全窗口过后才把它们
   > 当作可回收的“旧块”——**结果是延迟回收而不是误删**（安全方向），但运维需知悉：恢复后想尽快
   > 恢复 GC 行为，请用 `rsync -a` / `cp -p` 保留原始 mtime。
3. **用恢复后的数据启动**（独立端口，避免影响生产）：
   ```bash
   FOLIO_CONFIG=... FOLIO_DATABASE_URL=/restore/folio.db FOLIO_BLOCK_ROOT=/restore/blocks \
   FOLIO_LISTEN_ADDR=127.0.0.1:14918 FOLIO_ADMIN_ADDR=127.0.0.1:18081 ...
   ./target/release/foliod
   ```
4. **验证**：
   - WebDAV：`curl -X PROPFIND -H 'Depth: 1' http://127.0.0.1:14918/` 能看到原文件列表；
   - Admin：`folio storage status` 的 `file_count/version_count` 与备份时一致；
   - 抽查 GET 一个文件，内容正确（块齐备）。
5. 通过后用恢复实例替换生产（切换端口/流量），旧库保留只读一段时间。

## 4. 自动化验证

`cargo test -p folio-store --test backup`：建库→建文件+版本→`backup_to` 到新目录→
从备份**重新打开**并读取文件列表与 manifest，证明“从备份恢复后可正常读取文件列表”。
