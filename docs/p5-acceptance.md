# P5 验收记录 — 块级同步 MVP（单目录双向）

- 日期：2026-11-08
- 范围：folio-protocol 实现块级同步（AuthProvider/TokenAuth + manifest/commit-CAS/blocks/missing/put-block）+ 客户端引擎；服务端 folio-server 暴露同步 HTTP API。
- 结论：**通过**（1GB 改 1MB 传输 **1.12 MiB ≤ 2MB**；并发同文件 **产生冲突副本不覆盖**；commit 单事务 **无半提交**；HTTP 端点/鉴权实测通过）。

## 前置约束落实

| 约束 | 落实 |
|---|---|
| AuthProvider + TokenAuth | `src/auth.rs`：`AuthProvider` trait 签名为 `fn authenticate(&self, creds: &Credentials) -> Result<Principal, AuthError>`；`Credentials = Bearer(token) | Basic{username,password} | Missing`；`TokenAuth` 实现（预共享 Bearer，常量时间比较）。**已容纳 LDAP 的 (username,password)**，P6 加 `LdapAuth` 无需改 trait。 |
| commit 用 parent_version 乐观并发，不依赖锁 | `SyncService::commit` → `MetadataStore::commit_version_cas`（SQLite `BEGIN IMMEDIATE` 单写事务内“校验 master + 插入版本 + 插入块引用”）。**不触碰 LockSystem**。 |
| parent_version 不匹配返回 409 | `CommitError::Conflict{current_version}` → HTTP **409** `{error:"version conflict", current_version}`。 |
| 同步 vs WebDAV 以版本链为准 | 同一 `versions` 表；同步只经 CAS，WebDAV 锁仅约束 WebDAV 客户端之间。 |
| 断点续传不依赖 Range | 按**块级粒度**：`blocks/missing` 只上传服务器缺失块；`ReadFile` 未加 Range。P7 再评估。 |

## 协议端点（folio-server `src/sync_http.rs`，需 sync Bearer token）

| 端点 | 行为 |
|---|---|
| `GET /manifest?path=&version=` | 返回 `{path, version_id, size, chunk_list}`（version 缺省=当前 master；0=无） |
| `POST /commit?path=` body `{parent_version, chunk_list}` | CAS 提交；成功 `{version_id}`；冲突 **409**；文件不存在且 parent=0 则创建 |
| `POST /blocks/missing` body `{hashes}` | 返回 `{missing:[...]}`（服务器缺失子集） |
| `PUT /blocks/{hash}` (raw) | 校验 BLAKE3==hash 后**中转落块**；不符 400 |
| `GET /blocks/{hash}` | 取块（供拉取/续传） |

> **commit 端点只写元数据**（版本 + 块引用），块数据只经 `PUT /blocks/:hash` 上传——符合禁止项。

## 客户端节奏（`src/sync_client.rs`）

本地扫描 → `StreamingCdc` 流式 FastCDC（不整文件入内存）→ `blocks/missing` → 只上传缺失块 → 拉远端 manifest → （MVP 三方判定）→ `commit`。
冲突时生成副本 `name (conflict from <host> <ts>).ext` 并提交为**新文件**，远端 master 不被覆盖；已上传块按 hash 去重、重启不重传；未提交的 chunk_list 整体重试（不做部分提交）。

## 验收实测

### 1) 1GB 改 1MB，传输 ≤ 2MB（`#[ignore]` 手动跑）
```
首次推送 uploaded=1073741824 bytes
改 1MB 后推送 uploaded=1169557 bytes (1.12 MiB), status=Committed
```
→ **1.12 MiB ≤ 2MB** ✅（仅上传变化块 + 少量边界块）。

### 2) 两客户端同改同一文件 → 冲突副本而非覆盖（`conflict_creates_copy_not_overwrite`）
A 基于 v1 改为 `"A changed this"` 提交 v2；B 基于 v1 改为 `"B changed differently"` → `sync_push` 返回 `ConflictCopy`；
- 远端原文件 `/doc.txt` 仍为 A 的内容（**未被 B 覆盖**）；
- 冲突副本内容为 B 的内容。✅

### 3) kill -9 重启不产生半提交版本
- commit 在 **单个 SQLite 事务**内完成（`BEGIN IMMEDIATE` … `COMMIT`），中途崩溃由 SQLite/WAL 回滚，不会留下“有版本无块引用”或“有块引用无版本”的半提交。
- 测试 `concurrent_commit_cas_one_wins`：两个并发 commit（同 parent）→ **恰好一个成功、一个 409**，master 只前进一个版本（无半提交、无双写）。✅

### 4) HTTP 端点/鉴权冒烟（真实 foliod）
```
无 token → 401
blocks/missing(空块) → {"missing":["af13...3262"]}   （blake3("")）
PUT /blocks/<hash>（空 body）→ 200；再次 missing → []；GET 块大小=0
commit parent=0 → {"version_id":1}
再次 commit parent=0 → 409 {"current_version":1,"error":"version conflict"}
manifest /x → {"version_id":1,"size":0,"chunk_list":[]}
PUT 哈希不符 → 400
```

## 禁止项核对

| 禁止项 | 状态 |
|---|---|
| 引入 Git | ✅ 未引入 |
| commit 端点写块数据 | ✅ commit 只写元数据；块经 `PUT /blocks/:hash` |
| 冲突“时间较晚者胜” | ✅ 冲突生成副本、保留远端 master（版本链为准），无“较晚覆盖” |

## 质量门

| 检查 | 结果 |
|---|---|
| `cargo test --workspace` | ✅ **41 passed**（domain 9 + store 13 + store 集成 1 + protocol 单元 2（cdc/auth）+ WebDAV 集成 9 + sync 集成 4 + folio-server admin 3）；另有 1 个 `#[ignore]` 1GB 测试 |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ 0 warning |
| `cargo fmt --all --check` | ✅ |
| 1GB 增量测试 | ✅ 1.12 MiB |

## 已知限制（MVP）

- 三方合并为**文件/块粒度**：本地与远端都改则生成冲突副本，**不做文件内逐块内容合并**（P6+ 可加块级三方合并）。
- 认证仅 `TokenAuth`（预共享 Bearer）；简单 JWT / AD `LdapAuth` 留 P6（trait 已用 `Credentials`，可直接实现）。

## P6 前置确认（已落实，接口已定稿）

> `AuthProvider::authenticate(&self, creds: &Credentials)`，其中
> `Credentials = Bearer(String) | Basic { username, password } | Missing`。

- **P6 的 `LdapAuth` 直接实现该 trait 消费 `Credentials::Basic{username,password}` 即可**，无需改动 trait / `sync_http.rs` / WebDAV 认证中间件（它们已统一走 `Credentials::from_authorization(header)` → `AuthProvider::authenticate`）。
- `TokenAuth` 只接受 `Bearer`；`Basic` 返回 `Invalid`，留给 `LdapAuth`。
- **`Principal` 字段（已定稿）**：`username: String` / `display_name: Option<String>` /
  `groups: Vec<String>` / `auth_mode: AuthMethod { Token, Ldap }`。`TokenAuth` 返回
  `groups=[]`、`auth_mode=Token`；P6 的 `LdapAuth` 填充 `groups`/`display_name`、
  `auth_mode=Ldap`。
- **`users_cache` 表（已扩展）**：P4 的 `0003_admin.sql` 原有
  `username(PK)/display_name/quota_bytes/synced_at`；新增迁移
  `0004_ad_sync.sql` 加 `groups TEXT`(JSON 数组) 与 `last_synced_at INTEGER`（+ 索引），
  对既有库用 `ALTER TABLE ADD COLUMN`、由 `schema_migrations` 保证只执行一次、**无损**。
  P6 的 AD 同步任务直接写 `groups` / `last_synced_at`。
- 结论：**P6 可直接开始，无跨 crate 返工**（trait / Principal / users_cache schema 均已就绪）。
- 块上传经 API 中转（一期），未走对象存储直传。
- 未支持 HTTP Range（按块级重传即可）；P7 评估加 Range。
- 同步端点默认监听 `sync_addr`（可用 `FOLIO_SYNC_TOKEN` 鉴权）；未配置 token 时一律 401。
