# P2 验收记录 — folio-domain 模型 + folio-store BlockStore / MetadataStore

- 日期：2026-11-08
- 结论：**通过**（构建 / 测试 / clippy / 空库迁移全部本地实测绿）。
- 范围：实现领域模型与两种存储；无 WebDAV handler、无同步协议；无 Redis/MQ/外部服务。

## 前置检查（已完成）

| 检查 | 结果 |
|---|---|
| 根 `Cargo.toml` 的 `dav-server` 精确为 `"=0.7.0"` | ✅ `Cargo.toml:39` |
| `FsBlockStore` 错误类型统一为 `FolioError::Storage` | ✅ 已移除旧 `StoreError`；`impl From<std::io::Error> for FolioError` → `Storage`；块缺失返回 `Storage("block not found: …")` |

## 1) folio-domain（模型 + 契约，无外部存储依赖）

- `model.rs`：`BlockHash`、`FileId`、`VersionId`、`File`、`Version`、`ChunkRef`、`ChunkList`
  （`ChunkList` 提供 `push/len/iter/total_size/from_vec`）。
- `store.rs`：`BlockStore` trait（`put` / `put_batch` 默认实现 / `get` / `exists` / `delete`）
  与 **异步** `MetadataStore` trait（`create_file` / `create_version` / `get_manifest` /
  `list_children` / `delete_version`，返回 `BoxFuture`，std-only、dyn 兼容）。
- 依赖纯度：`cargo tree -p folio-domain` 仅 `thiserror / serde / toml`，
  **无 sqlx / axum / opendal**。

## 2) folio-store（实现）

- `fs_block.rs` — `FsBlockStore`：P0 原子写管道迁移到此（临时文件 → fsync → rename →
  竞态回退），两级哈希分片目录；实现 `BlockStore`（同步 fs I/O），错误统一 `FolioError::Storage`。
- `sqlite_meta.rs` — `SqliteMetadataStore`：基于 **sqlx 原生 async SQLite**（`SqlitePool`）
  实现异步 `MetadataStore`，无需 `spawn_blocking` 样板。
  - `create_version` / `get_manifest` / `list_children` / `create_file` / `delete_version`。
  - 连接池 `max_connections(1)` 串行化写，避免 `database is locked`；错误统一 `FolioError::Metadata`。
- `migrations/0001_init.sql`：`files` / `versions` / `chunks` 三表 + 索引；
  通过 `include_str!` 内嵌，`open` 在**空库**上自动执行（带 `schema_migrations` 台账）。
- **选型决定**：元数据层选 sqlx（原生 async），移除未用的 `rusqlite` 声明；
  sqlx 的 SQLite 后端自带 bundled SQLite（`libsqlite3-sys`），**不依赖系统 libsqlite3**。

## 3) 集成测试

`crates/folio-store/tests/version_lifecycle.rs::version_lifecycle_keeps_blocks`：
写 10 个不同大小的块 → `create_version` → `get_manifest`（校验 10 块、总大小、内容一致）
→ `delete_version` → **断言这 10 个块仍然存在且内容可读**（GC 负责，不在事务中删除）。

## 验收结果

| 验收项 | 结果 | 证据 |
|---|---|---|
| `cargo test` 全绿 | ✅ | **21 个测试**：domain 9 + store 11 + 集成 1 |
| `cargo clippy --all-targets -- -D warnings` | ✅ | 0 warning |
| 空库可执行迁移 | ✅ | `sqlite_meta::tests::migrations_run_on_empty_db` 通过（空文件库打开即建表并可写入） |
| 禁止项：`create_version` 删除旧块 | ✅ 未违反 | 集成测试断言创建/删除版本后块仍在 |
| 禁止项：domain 引入外部存储依赖 | ✅ 未违反 | domain 依赖仅 thiserror/serde/toml |

## 备注

- 存储错误从专用 `StoreError` 统一收敛到 `FolioError::Storage`（按前置检查要求）；
  `get` 未命中以 `Storage("block not found: …")` 表达。
- `put_batch` 保留为 `BlockStore` 默认方法（P1 预留），语义不变并在测试中覆盖。
- 构建/测试在沙箱内经可写 `CARGO_HOME`（`.scratch/cargo-home`，gitignore）+ 网络完成；
  常规机器/CI 标准 `cargo` 即可。
