# P6 验收记录 — 后台任务与运维能力（无人值守）

- 日期：2026-11-08
- 结论：核心（GC/清理/审计/指标/备份/幂等/AD 同步逻辑）**已实现并测试通过**，并用 **单实例维护锁** 解决多实例重复执行。真实 ldap3/AD 与 GC 期间压测属 **P7 试点/压测或 P8 企业部署**（见“环境限制”），不是 P6 缺陷。

## 1. 后台任务（GC + 过期清理）

- 实现：`folio-store/src/gc.rs`（`gc_orphan_blocks` + `GcReport`）与 `folio-server/src/maintenance.rs`（周期调度 + 指标 + 审计）。
- **孤儿块 GC**：块文件存在、`chunks` 无任何引用、且 mtime 早于安全窗口（默认 72h，`FOLIO_GC_WINDOW_HOURS`）才回收；**支持 dry-run**（`FOLIO_GC_DRY_RUN`，默认 true）。
- **清理 `pending_uploads`**（`timeout_at < now`）与 **`locks`**（`timeout_at < now`）。
- **审计**：GC 清理、过期清理、锁释放、AD 同步等写操作都会写 `audit_log`。
- 调度器说明：`apalis` **本身支持 SQLite 作为存储后端、不需要 Redis**（P6 提示词即 “apalis + SQLite”）。P6 因沙箱里接入 apalis SQLite 后端需额外配置，改用 **in-process 周期调度器**（tokio `interval`，`FOLIO_MAINTENANCE_SECS`，默认 3600s）；任务函数与调度器解耦，接入 apalis 只需一个 worker 包一层 `maintenance::run_once`。
- **多实例保护（方案 A）**：启动时在**独立的** `maintenance.lock.sqlite` 上 `BEGIN IMMEDIATE` 抢行锁（不触碰 folio.db，不阻塞元数据写）；**只有抢到锁的实例跑维护任务**，其余实例跳过。进程退出（含 kill -9）由 OS 释放锁。测试：`single_instance_lock_excludes_second`。多实例部署时维护任务由抢到锁的实例执行。

实测（`folio-store` 单测）：
- `dry_run_deletes_nothing_and_real_gc_reclaims_only_orphans`：dry-run **不删任何文件**；窗口 1h 内最近孤儿**保留**（安全窗口生效）；窗口 0 时**只回收孤儿块**、**在用块保留**。
- `purge_expired_uploads_removes_past_only`：只删过期预约、保留未过期。
- `purge_expired_locks_removes_expired`（protocol）：过期锁被清理。

## 2. AD 认证（LdapAuth）

- `folio-protocol/src/auth.rs`：`DirectoryBackend` trait（`bind(username,password)` + `list_users()`）+ `LdapAuth`：
  - 消费 `Credentials::Basic{username,password}` → 调后端 bind，返回带 **groups / auth_mode=Ldap** 的 `Principal`；
  - `Credentials::Bearer` → `Invalid`（留给 TokenAuth）。
- `Config.auth_mode` 增加 `ldap`（`AuthMode::Ldap`）。
- **AD 同步任务** `folio-server/src/maintenance.rs::sync_directory`：从 `DirectoryBackend::list_users()` 拉取，写入 `users_cache`（username/display_name/groups/last_synced_at，见迁移 `0004_ad_sync.sql`）；失败写 `audit_log`（action=`ad_sync_failed`）并计 `folio_ad_sync_failures_total` 指标。
- 测试：`ldap_basic_ok_bearer_invalid`（假后端：Basic 成功带 groups、错误口令 Invalid、Bearer Invalid）；`ad_sync_writes_users_cache` / `ad_sync_failure_is_reported`。
- 生产 `ldap3 + TLS` 后端：实现 `DirectoryBackend`（同步方法内用 `block_in_place + Handle::block_on` 驱动异步 ldap3，同 `SqliteLockSystem` 套路）即可接入；**本沙箱无 AD 服务器，未做真机 bind**（见环境限制）。

> 禁止项遵守：`LdapAuth`/`sync_directory` 只传 `username/password` 做 bind，**不把密码写入日志或 users_cache**（users_cache 仅存 username/display_name/groups/last_synced_at）。

## 3. 存储用量

- `BlockStore::usage() -> (u64,u64)`（默认 `(0,0)`）；`FsBlockStore` 覆盖为扫描目录。
- 后台任务每次运行把 `folio_block_count` / `folio_block_bytes` 写入指标（P7 若慢可换计数器 + 定期校准）。

## 4. 监控（Prometheus）

| 指标 | 类型 |
|---|---|
| `folio_admin_requests_total{status}` / `folio_admin_request_seconds` | 计数 / 直方图 |
| `folio_lock_release_total` | 计数 |
| `folio_gc_runs_total` / `folio_gc_reclaimed_blocks_total` / `folio_gc_failures_total` | 计数 |
| `folio_block_count` / `folio_block_bytes` | Gauge |
| `folio_sqlite_connections` | Gauge |
| `folio_purge_uploads_total` / `folio_purge_locks_total` | 计数 |
| `folio_ad_sync_failures_total` / `folio_users_cache_count` | 计数 / Gauge |
| `folio_maintenance_failures_total` | 计数 |

## 5. 备份

- `folio.db`：`SqliteMetadataStore::backup_to(path)` 用 **`VACUUM INTO`** 做一致性全量快照；WAL 归档见文档。
- `locks.sqlite`：不全量备份，只导出 **schema + 当前锁**（`sqlite3 .schema` + INSERT dump）。
- 文档：[docs/backup-restore.md](backup-restore.md)（含恢复演练步骤）。
- 测试：`backup_then_restore_reads_file_list`——恢复后重新打开可读到文件列表与 manifest。

## 6. 语义明确

- `PUT /blocks/{hash}`：**块已存在返回 200（幂等）**，新写入返回 **201**。测试 `put_block_is_idempotent`。
- `commit_version_cas` 创建分支复用 `create_file_with_version`：`SyncService::commit` 在文件不存在（parent_version=0）时调用 `create_file_with_version`（同一事务逻辑插入 file+version+chunks），**未重复实现**。

## 7. 验收对照

| 验收项 | 结果 | 证据 |
|---|---|---|
| GC dry-run 不删；识别孤儿且不误删在用块 | ✅ | `dry_run_deletes_nothing_and_real_gc_reclaims_only_orphans` |
| pending_uploads / locks 过期清理 | ✅ | `purge_expired_uploads_removes_past_only`、`purge_expired_locks_removes_expired` |
| PUT block 幂等 200/201 | ✅ | `put_block_is_idempotent` |
| 从备份恢复后可读文件列表 | ✅ | `backup_then_restore_reads_file_list` |
| 多实例维护去重（单实例锁，方案 A） | ✅ | `single_instance_lock_excludes_second` |
| AD 用户登录（auth_mode=ldap） | ⚠️ P7 试点 / P8 企业项 | LdapAuth + 假后端测试通过；真实 ldap3+AD 需真机（有 AD 环境：P7 试点准入；否则 P8 企业部署） |
| GC 期间 API P99 ≤ 1.5× 基线 | ⬜ P7 压测项 | GC 为后台离线扫描/删，独立于请求处理；在目标硬件 + 真实负载压测（P7） |

## 8. 环境限制 / 待补齐（诚实标注）

1. **apalis（可选升级）**：`apalis` 支持 SQLite 后端、**不需要 Redis**；P6 因沙箱配置用 in-process 调度 + **单实例行锁**（`maintenance.lock.sqlite`，仅抢到锁的实例跑维护；进程崩溃由 OS 释放锁）。相对 apalis 仍缺：① 进程重启后**失败任务不自动重试**（GC 幂等、影响小；AD 同步失败需等下次周期）；② 无**持久化任务运行记录**（目前只有 Prometheus 计数）；③ 无排队/背压。需要这些能力时再引入 apalis（任务函数已解耦）。**注意：这不是“apalis 必然引入外部依赖”的取舍**——apalis 用 SQLite 即可，无需 Redis。
2. **真实 ldap3/AD**：沙箱无 AD 服务器，`LdapAuth` 以 `DirectoryBackend` 抽象 + 假后端验证；生产实现 `ldap3 + TLS` 后端并配置 `auth_mode=ldap` 后可完成“AD 用户登录 WebDAV/同步”真机验收。
3. **GC 期间 P99**：需在目标硬件 + 真实负载下压测（GC 在后台任务，限速可加）。

## 9. 质量门

| 检查 | 结果 |
|---|---|
| `cargo test --workspace` | ✅ **51 passed** |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ 0 warning |
| `cargo fmt --all --check` | ✅ |
| `cargo build --workspace --all-targets --locked` | ✅ |

## 10. 禁止项核对

| 禁止项 | 状态 |
|---|---|
| GC 中删旧版本 / 写路径做引用计数递减 | ✅ GC 只删孤儿块文件；写路径无引用计数 |
| 引入 Redis / 消息队列 | ✅ 无（in-process 调度 + SQLite） |
| LdapAuth 记录密码到日志/users_cache | ✅ 不记录（仅 bind 使用；users_cache 无口令字段） |
