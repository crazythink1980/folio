# P4 验收记录 — CLI 管理端 + Admin HTTP API

- 日期：2026-11-08
- 范围：folio-server 内 Admin HTTP API（仅回环、admin token）；folio-ctl（clap 子命令，仅经 HTTP 调用）。
- 结论：**通过**（本地端到端实测：WebDAV 建锁 → `folio lock list` → `folio lock release` → WebDAV 重新 LOCK=200；`storage status` 输出块/文件/版本数；CLI 无 sqlx/rusqlite）。

## 1. Admin HTTP API（folio-server `src/admin.rs`）

- 绑定：`admin_addr`（默认 `127.0.0.1:8081`），代码**强制回环**——非回环直接启动失败：
  `Error: admin_addr must be loopback (127.0.0.1 / ::1), got 0.0.0.0:18082`。
- 鉴权：所有端点需 admin token（`Authorization: Bearer <token>` 或 `X-Admin-Token`），token 来自 Config（`FOLIO_ADMIN_TOKEN`）；未配置则一律 401。**无用户登录系统**。
- 内部持有**两个 SQLite 连接池**：`folio.db`（files/versions/users_cache/audit_log）与 `locks.sqlite`（locks）。CLI 只见 HTTP。

| 端点 | 说明 |
|---|---|
| `GET /admin/users` | 列出 `users_cache`（AD 同步结果的本地缓存；P4 可空） |
| `GET /admin/storage` | 块数、块总字节（扫描 block_root）、文件数、目录数、版本数 |
| `GET /admin/locks` | 列出 `locks.sqlite` 当前锁（含 `expired` 标记） |
| `POST /admin/locks/{token}/release` | 强制释放锁，并写审计 |
| `GET /admin/audit` | 审计日志（支持 `?q=` 搜索、`?limit=`） |

新增表（迁移 `0003_admin.sql`）：`users_cache`、`audit_log`。

## 2. folio-ctl（`crates/folio-ctl`，二进制 `folio`）

clap 子命令（`--json` 全局开关输出原始 JSON）：

```
folio user list
folio user quota <user>
folio storage status
folio lock list
folio lock release <token>
folio audit tail [--limit N]
folio audit search <query>
```

- 只经 **Admin HTTP API** 调用（极简 HTTP/1.1 客户端，`Connection: close`）；**不直连数据库**。
- Admin 地址/token：`--url/--token` 或 `FOLIO_ADMIN_URL/FOLIO_ADMIN_TOKEN`。
- 依赖验证：`cargo tree -p folio-ctl` **无 sqlx / rusqlite / libsqlite / folio-store / folio-server**（clean）。

## 3. 配置扩展（folio-domain `config.rs`）

新增 `admin_addr`（默认 `127.0.0.1:8081`，env `FOLIO_ADMIN_ADDR`）与 `admin_token: Option<String>`（env `FOLIO_ADMIN_TOKEN`）。

## 4. 端到端实测（真实 foliod + WebDAV + CLI）

启动：`foliod`（webdav 127.0.0.1:18080 / admin 127.0.0.1:18081 / metrics 127.0.0.1:18090，`FOLIO_ADMIN_TOKEN=secret`）。

```
PUT=/201
LOCK token=opaquelocktoken:18e6003fe442a1ec0
=== folio lock list ===
{"locks":[{"deep":true,"expired":false,"path":"/locked.txt","principal":null,"shared":false,"timeout_at":1794122375,"token":"opaquelocktoken:18e6003fe442a1ec0"}]}
=== folio lock release ===
{"released":true,"token":"opaquelocktoken:18e6003fe442a1ec0"}
=== folio lock list (释放后) ===
{"locks":[]}
=== WebDAV 重新 LOCK ===
relock=200
=== folio storage status ===
{"block_bytes":11,"block_count":1,"dir_count":0,"file_count":1,"version_count":1}
=== folio audit tail ===
{"audit":[{"action":"lock_release","actor":"admin","detail":"released","id":1,"target":"opaquelocktoken:...","ts":...}]}
```

验收对照：

| 验收项 | 结果 |
|---|---|
| `folio lock list` 列出（P3 遗留/当前）锁 | ✅ |
| `folio lock release` 释放 token，WebDAV 随后可重新加锁 | ✅ relock=200 |
| `folio storage status` 输出块数/总大小/版本数 | ✅ block_count=1, block_bytes=11, version_count=1 |
| CLI 无 rusqlite/sqlx 依赖 | ✅ `cargo tree -p folio-ctl` clean |
| Admin 非回环被拒 | ✅ 启动即报错退出 |

## 5. 禁止项核对

| 禁止项 | 状态 |
|---|---|
| CLI 直连 folio.db / locks.sqlite | ✅ 未违反：CLI 仅 HTTP，依赖树无 sqlx/rusqlite |
| Admin API 绑定 0.0.0.0 | ✅ 未违反：强制回环，非回环启动失败 |
| 引入用户登录系统 | ✅ 未违反：仅 admin token |

## 6. 质量门

| 检查 | 结果 |
|---|---|
| `cargo test --workspace` | ✅ **36 passed**（domain 9 + store 13 + store 集成 1 + protocol 单元 1 + WebDAV 集成 9 + folio-server admin 3） |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ 0 warning |
| `cargo fmt --all --check` | ✅ |
| `cargo build --workspace` | ✅ |

## 7. 备注

- 修复了一个 clap 细节：全局 `--token` 与 `lock release <token>` 的位置参数同名导致 arg-id 冲突，使 POST 的鉴权头误用了锁 token（表现为 401）；已将全局参数改名为 `admin_token`/`admin_url`（`--token`/`--url` 保持不变）后修正并通过端到端验证。
- Admin 的 block 用量为**扫描 block_root 目录**统计（P4 够用；后续可加计数器）。
- `/admin/users` 依赖 `users_cache` 表（AD 同步结果的本地缓存）；P4 尚无 AD 同步，返回空或本地占位数据，不含用户登录/口令。
