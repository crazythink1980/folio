# P10 验收记录 — 可达性 GC、PROPFIND 优化、选择性同步

- 日期：2026-12-31
- 结论：**通过**。三项均实现并测试。

## P10-1 回收站保留期 + 可达性 GC
- 问题：P9-1 删除文件只写墓碑版本，旧版本仍引用块 → GC 永不回收已删文件的块。
- `Config.trash_retention_days`（默认 30，env `FOLIO_TRASH_RETENTION_DAYS`，0=不清理）。
- `MetadataStore::purge_expired_trash(cutoff_ts)`：删除回收站中 `deleted_at < cutoff` 的文件的**全部版本 + 块引用 + files 行 + trash 行**（不删块文件）→ 块成为孤儿 → 现有 GC（引用集合 + mtime 窗口）回收。
- 维护任务 `run_once` 最前面执行（写 audit `purge_trash` + 指标 `folio_purge_trash_total`），之后才是孤儿块 GC。
- 单测：`purge_trash_removes_old_versions_and_releases_blocks`（清理后 manifest 为空、files 行删除、trash 清空、块不再被引用）。

## P10-3 PROPFIND / 目录列表去 N+1
- `MetadataStore::list_children_with_head(parent)`：一条 SQL（`LEFT JOIN versions ON v.id = (SELECT MAX(id) ...)`）返回子项 + 最新版本 `(version_id, size, deleted)`。
- `FolioFs::read_dir` 改用该接口（200 文件从 1+N 查询变 1 次），**并隐藏墓碑（已删除）文件**（之前 WebDAV 会列出墓碑文件，已修）。
- `SyncService::list` 同样改用该接口。
- 单测：`list_children_with_head_returns_sizes`。

## P10-2 选择性同步（客户端）
- `Config.include: Vec<String>`（默认空 = 全部）；`exclude` 语义保持向后兼容（无通配符按子串），新增通配符：`*` 不跨 `/`，`**` 跨 `/`，`?` 单字符；不含 `/` 的通配模式匹配任意路径段（如 `*.tmp` 命中 `dir/b.tmp`）；`dir/**` 可整目录剪枝。
- `scan_local`（push）与 `pull_tree`（pull，含远端删除检测）都按 `path_selected` / `dir_pruned` 过滤；`.foliosyncd`/`.foliotmp` 始终排除。
- 单测：`selective_sync_rules`。

## E2E 验证
```
A（include=["docs"]）本地 docs/a.txt、docs/b.tmp、other/b.txt：
  仅推送 /docs/a.txt（b.tmp 被默认 exclude，other 不在 include）
B（无过滤）推送 /remote.txt、/other/r2.txt：
  A pull 不下载（A 本地文件不变）
PROPFIND /docs/ → 207 列 a.txt
维护任务 1s 周期运行 3 次（gc done），无错误
```

## 质量门
`cargo test --workspace --exclude folio-client` **62 passed**；client **6 passed**；clippy（domain/store/protocol/server/`--features ldap`/client headless+desktop）**全 0**；`fmt --check`、`build --all-targets --locked` 通过。

## 说明
- 选择性同步规则是客户端行为（服务端仍保存全部文件）；不同客户端可配置不同 include/exclude。
- GC 仍保留 mtime 安全窗口（默认 72h，`FOLIO_GC_WINDOW_HOURS`）与 dry-run 默认开启。
- PROPFIND 大目录已由 N+1 降为单查询；200 文件 PB 级实测见后续压测。
