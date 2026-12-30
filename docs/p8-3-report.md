# P8.3 验收记录 — 块大小调优 / 并发上传 / keep-alive

- 日期：2026-12-30
- 结论：**通过**。1GB 改 1MB 仍 ≤2MB（1.92 MiB），耗时从 47.8s 降到 **19.7s**（2.4×）；64MB 推送 0.5s；所有测试与 clippy 全绿。

## 1. 块大小调优（统一 CDC 参数）
- 新增 `crates/folio-domain/src/cdc.rs` 共享常量：`MIN=256K / AVG=512K / MAX=2M`（此前 16K/64K/256K）。
- 服务端 `folio-protocol/src/cdc.rs` 与客户端 `folio-client/src/chunk.rs` 均引用同一常量，**保证两侧分块一致**（否则内容寻址去重失效）。
- 效果：1GB 文件块数从 ~1.6 万降到 ~2 千，请求数/元数据行大幅下降；64MB 实测 48 块；1GB 改 1MB 上传 **1.92 MiB ≤ 2MB**（CDC 边界漂移所致，仍满足验收）。
- 单元测试随之更新：`put_get_multichunk` 改用 6MiB 数据、`delta_transfer_and_resume` 阈值 3MB。

## 2. 并发块上传
- `engine.rs::push_file`：按 `Config.upload_concurrency`（默认 4，CLI `--upload-concurrency` 可覆盖）把缺失块分组，在 `std::thread::scope` 中并发 `put_block`。
- 任一块失败整体返回 `Err`，**不提交元数据事务**（无半提交版本）；限速 `upload_limit_bps` 按线程近似生效。
- `SyncClient` 的连接 `Mutex` 串行化读写，并发安全（`ReadWrite: Send`）。

## 3. 客户端 keep-alive
- `http.rs`：持久连接 `Mutex<Option<Box<dyn ReadWrite>>>` 复用 TCP/TLS 连接，`Connection: keep-alive`；按响应头 `Content-Length` 精确读取 body（不再 `read_to_end` 靠 EOF）。
- 连接过期/被服务端关闭时自动丢弃并重连重试一次。
- 效果：消除每请求新建 TCP + TLS 握手，1GB 大文件（~2 千块）收益显著。

## 4. 验证
| 项 | 结果 |
|---|---|
| `gb_change_1mb_transfer_under_2mb`（1GB 改 1MB） | ✅ 1.92 MiB ≤ 2MB，19.7s（此前 47.8s） |
| e2e：64MB 首次 push（并发+keep-alive） | ✅ 48 块，0.5s；改 1MB 后 v2；再次 push UpToDate |
| `cargo test --workspace --exclude folio-client` | ✅ 59 passed, 0 failed |
| `cargo test -p folio-client --no-default-features` | ✅ 5 passed |
| clippy（domain/protocol/server/ctl/client headless+desktop） | ✅ 全 0 |
| `fmt --check`、`build --all-targets --locked` | ✅ |

## 5. 后续（P9）
- 删除传播 + 树级原子提交 + journal v2（见 `docs/sync-roadmap-nextcloud-seafile.md`）。
- `upload_limit_bps` 严格全局限速（当前按线程近似）。
