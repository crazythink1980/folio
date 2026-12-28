# P1 验收记录 — 工程骨架与基础设施

- 日期：2026-11-08
- 结论：**通过**（构建 / clippy `-D warnings` / 测试 / 指标端点均本地实测通过）。
- 范围：仅工程底座，**无业务逻辑**（无 File/Version/ChunkList 模型、无 BlockStore fs 新实现、无 WebDAV handler、无同步协议；无 Redis/MQ/外部服务）。

## 验收对照

| 验收项 | 结果 | 证据 |
|---|---|---|
| `cargo build --workspace` | 通过 | 编译全部 5 个 crate + 依赖，0 error |
| `cargo clippy --all-targets -- -D warnings` | 通过 | 全 workspace 0 warning（cli 0.1.99 / rustc 1.99.1） |
| `cargo test` | 通过 | **15 个测试全绿**（domain 7 + store 8；含 `put_batch` 默认实现） |
| `curl /metrics` 返回 200 | 通过 | HTTP 200，body 含 `folio_server_startups_total` / `folio_server_up` |
| 非测试代码 `unwrap()` 为零 | 通过 | 仅 `#[cfg(test)]` 模块与基准 example 中有（example 已注释说明 fail-fast） |
| CI 全绿脚本 | 就绪 | `.github/workflows/ci.yml`（fmt/clippy/test/build/迁移/缓存） |
| 许可证白名单、禁 GPL | 就绪 | `deny.toml`（allow-list，未列出的 GPL/LGPL/AGPL 一律拒绝） |

## 1) Workspace 根配置

- `[workspace.dependencies]` 集中声明：tokio、serde、toml、thiserror、anyhow、tracing、
  tracing-subscriber、metrics、metrics-exporter-prometheus、blake3、fastcdc、dav-server、
  opendal、sqlx、rusqlite；各成员只写 `{ workspace = true }`。
- `edition = "2024"`，`rust-version = "1.85"`。
- `rustfmt.toml`：`edition = "2024"`、`max_width = 100`。
- `deny.toml`：许可证 allow-list + `unlicensed = "deny"`，GPL 系因不在白名单被拒。

依赖取舍说明：
- `metrics-exporter-prometheus` 关闭默认特性、仅开 `http-listener`，避免默认的
  `push-gateway` 拉入 `hyper-rustls → aws-lc-sys`（C 构建）。
- `opendal` / `sqlx` / `rusqlite` 仅在 workspace 层声明版本，**未被任何成员引用**，
  因此不进入构建图（`cargo build` 不会拉取它们）。
- `dav-server` 固定 `0.7`，与 P0 流式验证所用版本一致（最新为 0.11，待升级时单独评估）。

## 2) folio-domain 基础设施

- `error.rs`：`FolioError`（thiserror），五类变体 Storage / Metadata / Auth / Protocol / Config，
  含便捷构造器与 Display 测试。
- `config.rs`：`Config`（serde + toml），字段 listen_addr / database_url / block_root //
  auth_mode（AuthMode: none/local/token）/ metrics_addr；实现
  `from_file`、`from_env`、`load`（文件 + 环境变量合并，`FOLIO_*` 覆盖）。
- `BlockStore::put_batch`：新增**默认实现**，逐个调用 `put` 并返回新增写入数量，
  所有实现自动获得（可被后端覆盖为批量事务）；已加单元测试覆盖去重语义。
- 未引入 sqlx / axum / opendal（`cargo tree -p folio-domain` 只有 thiserror/serde/toml）。
- 测试用内存 BlockStore：`#[cfg(test)] mod test_support` 中的
  `InMemoryBlockStore`（`HashMap + Mutex`），仅在测试编译。

## 3) 各 crate 最小骨架

- `folio-store` / `folio-protocol`：提供 `init_tracing()` + `bootstrap(&Config)`
  （tracing 初始化 + 配置摘要日志），无业务逻辑。folio-store 保留 P0 已验证的
  `FsBlockStore`（P0 产物，未新增业务代码）。
- `folio-server`（`foliod`）：tracing 初始化 + 读取 Config + 初始化 Prometheus exporter
  （端口由 `metrics_addr`/`FOLIO_METRICS_ADDR` 配置）+ 启动日志；`/metrics` 可 curl。
- `folio-ctl`（`folio`）：tracing 初始化 + 读取 Config + 启动日志后退出。

## 实测输出

### 构建
```
cargo build --workspace   -> Finished dev profile ... 0 error
```

### 测试
```
cargo test --workspace
  folio-domain: 7 passed
  folio-store : 8 passed
  合计 15 passed; 0 failed
```

### /metrics
```
HTTP 200
# TYPE folio_server_startups_total counter
folio_server_startups_total 1
# TYPE folio_server_up gauge
folio_server_up 1
```
服务端日志：
```
INFO foliod starting (P1 skeleton) listen=127.0.0.1:8080 db=sqlite://folio.db
     block_root=./data/blocks auth=Local metrics=127.0.0.1:9000
```

## 工具链说明（环境限制，非方案问题）

- 本机 `~/.cargo` **只读**：新增依赖通过 workspace 内可写 `CARGO_HOME`
  （`.scratch/cargo-home`，已 gitignore）+ 网络获取；常规开发机 / GitHub CI 有可写
  `~/.cargo` 与网络，标准 `cargo build` 即可。
- `clippy` 组件已可用（`/usr/bin/cargo-clippy` 0.1.99，匹配 rustc 1.99.1），
  已本地执行 `cargo clippy --all-targets -- -D warnings` **全 workspace 0 warning**。
  期间修复了测试辅助代码的一处 `clippy::type_complexity`（用类型别名）。
- `metrics-exporter-prometheus` 关闭默认 `push-gateway`、仅开 `http-listener`：
  `cargo tree --workspace` 中无 `aws-lc-sys/rustls/ring/openssl/cmake`，**纯 Rust、无 C/系统依赖**。

## 备注

- 启动期 `unwrap/expect`：仅存在于基准 example，已注释为 fail-fast（非生产路径）。
- 未移除 P0 的 `FsBlockStore` 与 `probes/`；P1 未在其上新增任何业务逻辑。
