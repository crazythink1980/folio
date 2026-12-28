# P0 技术验证报告 — Folio 块存储与 WebDAV 流式

- 日期：2026-11-08
- 结论：**方案成立（4/4 项技术假设验证通过）**，其中 2 项存在需要记录的环境/性能风险。
- 范围：仅做技术验证，不写业务代码。严格遵守禁令：**无同步引擎、无 PostgreSQL、无 WebDAV 完整方法集**。

## 环境

| 项 | 值 |
|---|---|
| cargo / rustc | 1.99.1（Fedora 1.99.1-2.fc45） |
| 平台 | Linux x86_64，Btrfs（`/dev/nvme0n1p3`，NVMe） |
| `/tmp` | tmpfs（内存盘，3.8G）——对磁盘基准有重大影响，见第 3 项 |
| Cargo 缓存 | `~/.cargo` **只读**（沙箱以 workspace-write 运行）；主 workspace 依赖全部命中本地缓存可离线构建；`dav-server` 及 tokio/hyper 未预缓存，需网络 |

## 验收总览

| # | 项目 | 结论 |
|---|---|---|
| 1 | 5-crate workspace 空骨架 | **通过** |
| 2 | `FsBlockStore` put/get/exists/delete + 临时文件→fsync→rename→竞态回退 + 单测 | **通过**（8 个单元测试全绿） |
| 3 | 并发写入 benchmark：4K/64K/1M 随机写 P99 | **通过**（已测出真实磁盘 P99；fsync 是延迟主导项，见风险） |
| 4 | `dav-server` 最小 FileSystem：100MB PUT 不整体缓存（观察 RSS） | **通过**（峰值 RSS 增量 ≈ 1.3MB ≪ 100MB） |

---

## 1. 5-crate workspace 骨架 — 通过

在仓库根建立 `Cargo.toml` workspace，成员 5 个 crate（`crates/` 下）：

```
folio-domain   lib  领域模型 + BlockStore trait + StoreError（仅依赖 thiserror）
folio-store    lib  BlockStore 的 fs 实现 + 写基准 example（依赖 folio-domain）
folio-protocol lib  WebDAV / 同步协议骨架（依赖 folio-domain）
folio-server   bin=foliod  组装（依赖 domain + store + protocol）
folio-ctl      bin=folio   CLI（依赖 domain）
```

依赖方向与 `AGENTS.md` 一致，无反向依赖。二进制命名符合约定（`foliod` / `folio`）。

验证命令与结果：

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | 通过，格式已一致 |
| `cargo check --workspace --all-targets --offline` | 通过（0 warning） |
| `cargo test --workspace --offline` | 通过（见第 2 项） |
| `cargo doc --workspace --no-deps --offline` | 通过 |

> `clippy` 组件在本工具链中**未安装**（`no such command: clippy`）。降级方案：以 `cargo check`（0 warning）替代，并在 CI 中安装 `clippy` 后补跑 `-D warnings`。这是环境缺失，不是方案问题。

---

## 2. `FsBlockStore` 与写入管道 — 通过

实现（`crates/folio-store/src/lib.rs`）：块按 BLAKE3 哈希（`BlockHash`，32 字节）为键，按前 4 个十六进制字符分两级目录存放。

写入管道严格按 `AGENTS.md`：

1. **去重**：`final.is_file()` 已存在则直接 `Ok(false)`，不写盘。
2. **临时文件**：在**同一目录**创建 `.tmp-<pid>-<seq>`，`create_new(true)`。
3. **fsync**：`write_all` 后 `File::sync_all()`，确保数据落盘。
4. **rename**：`fs::rename` 原子发布，随后对目录 `sync_all()`（尽力而为）。
5. **竞态回退**：若 rename 失败而目标已被其他写入者发布 → `Ok(false)` 视为成功。

`get` / `exists` / `delete`（幂等，缺失即成功）均已实现。

单元测试（`cargo test -p folio-store`，共 **8 个，全部通过**）：

| 测试 | 覆盖点 |
|---|---|
| `put_get_roundtrip` | put→get 内容一致 |
| `put_is_deduplicated` | 第二次 put 返回 false |
| `delete_is_idempotent` | 重复删除不报错 |
| `get_missing_returns_not_found` | 缺失返回 `NotFound` |
| `put_leaves_no_temp_files` | rename 后无 `.tmp-` 残留 |
| `commit_race_fallback_treats_existing_as_success` | **竞态回退分支**：目标已存在→Ok(false) |
| `commit_errors_when_target_absent` | 失败且目标不存在→Err |
| `concurrent_put_same_hash_is_safe` | 8 线程并发写同一块不失败、内容正确、无临时残留 |

> 说明：Linux 上 `rename` 覆盖通常成功，真实并发中回退分支较少命中，故用“源文件缺失 + 目标已存在”构造确定性用例覆盖该分支；并发用例则验证真实竞态下不 panic、不损坏、不留垃圾。

---

## 3. 并发写入 P99 benchmark — 通过（有性能风险）

实现：`crates/folio-store/examples/write_p99.rs`，仅依赖 std；8 线程并发，对 `FsBlockStore::put`（含 fsync）逐次计时，汇总后取近秩分位数。

```bash
BENCH_DIR=/path/on/real/disk \
  cargo run --release -p folio-store --example write_p99 --offline
```

**真实磁盘（Btrfs / NVMe，`BENCH_DIR` 指向块设备）两次运行：**

| 块大小 | 样本 | P50 | P99 | MAX | 吞吐 |
|---|---|---|---|---|---|
| 4 KiB | 4000 | 2.78–3.01 ms | **5.51–7.25 ms** | 8.8–9.2 ms | ~11 MB/s |
| 64 KiB | 3200 | 2.83–2.89 ms | **8.08–8.64 ms** | 10.4–50.1 ms | ~170–179 MB/s |
| 1 MiB | 800 | 6.35–6.57 ms | **13.42–15.95 ms** | 24.3–32.3 ms | ~1.16–1.21 GB/s |

**关键发现与风险：**

- 每块 `fsync` 是延迟主导项：4K 随机写吞吐仅约 11 MB/s、P50 已 3 ms，说明“**每块一次 fsync**”在 Btrfs 上 P99 偏高、抖动大（偶发 50ms 尖峰）。
- 若产品对写 P99 有硬指标，需要在后续阶段评估：批量/组提交（group commit）合并 fsync、或按可靠性与延迟做取舍；`BlockStore` trait 已预留实现空间，不改变域模型。
- 这是一个**性能结论**而非方案失败：块存储管道正确性成立，延迟特性需在目标硬件/文件系统上设定预期。

> ⚠️ 方法学陷阱（已规避）：`std::env::temp_dir()` 在本机是 **tmpfs**。首次基线跑在 tmpfs 上得到 P99≈0.29/1.5/6.0ms、4.6GB/s，明显是内存延迟而非磁盘 fsync。故 benchmark 增加 `BENCH_DIR`，上表为真实 Btrfs/NVMe 数据。做容量/延迟规划时务必指定真实块设备。

---

## 4. dav-server 最小 FileSystem：100MB PUT 流式验证 — 通过

实现：`probes/dav-put-rss/`（独立 crate，`exclude` 出主 workspace，避免把 tokio/hyper 拖入骨架）。

- `dav-server 0.7.0` + `hyper 1.x` + `tokio 1.x`。
- 自定义最小 `DavFileSystem`：`open()` 返回自实现 `DavFile`，`write_bytes` / `write_buf` **把每个 body 分片直接写入磁盘**，不整体缓冲；`metadata` 返回 `NotFound` 使 PUT 走新建（201）；其余方法 `NotImplemented`——**未实现 WebDAV 完整方法集**，符合禁令。
- 源码确认：dav-server 的 PUT 处理（`handle_put.rs`）以 `body.frame().await` 逐帧读取并逐帧 `file.write_bytes`，天然流式。

验证脚本：`probes/dav-put-rss/run_rss_test.sh`（curl PUT 100MB，采样 `/proc/<pid>/status` 的 `VmHWM`/`VmRSS`）。

**结果（多次一致）：**

| 指标 | 值 |
|---|---|
| HTTP 状态 | **201 Created** |
| 源文件 / 落盘大小 | 104857600 / 104857600 bytes（一致） |
| 启动后峰值 RSS（前） | ~7.0 MB |
| PUT 后峰值 RSS（后） | ~8.3–8.4 MB |
| **峰值 RSS 增量** | **≈1.3–1.5 MB** |

判定：RSS 增量 ≪ 100MB，**PUT 未将整个文件缓存在内存**，流式读取成立。

复现（本机 `~/.cargo` 只读，需网络 + 可写缓存目录）：

```bash
export CARGO_HOME="$PWD/.scratch/cargo-home"   # 可写、已在 .gitignore
export CARGO_TARGET_DIR="$PWD/probes/dav-put-rss/target"
bash probes/dav-put-rss/run_rss_test.sh
```

> 适用性边界：此处 SinkFile 直接在 async 任务里做阻塞写，仅用于验证；生产实现应使用 `tokio::fs` 或在 `spawn_blocking` 中落盘，避免阻塞 reactor。

---

## 风险 / 降级方案汇总

| 项 | 状态 | 说明与降级 |
|---|---|---|
| `dav-server` 依赖获取 | 环境降级 | 本机 `~/.cargo` 只读且未预缓存，需网络 + workspace 内可写 `CARGO_HOME`（脚本已内置）。常规开发/CI 机器可直连 crates.io，无此问题。 |
| `clippy` 缺失 | 工具降级 | 以 `cargo check`（0 warning）替代；CI 补装 clippy 后执行 `-D warnings`。 |
| 每块 fsync 的 P99 | 性能风险 | Btrfs 上 4K P99 5.5–7.3ms、抖动至 50ms。需在后续阶段评估组提交/批量 fsync；不改变 BlockStore 契约。 |
| benchmark 目录 | 方法约束 | 必须 `BENCH_DIR` 指真实块设备；否则 tmpfs 会虚高吞吐、掩盖 fsync 成本。 |

## 未做（按禁令/范围）

- 未实现同步引擎（manifest / commit 逻辑）。
- 未引入 PostgreSQL / SQLite 元数据（第 2 项按任务只做 fs 块存储）。
- WebDAV 仅实现 PUT 所需最小路径，未实现完整方法集。

## 交付物

- workspace：`Cargo.toml` + `crates/{folio-domain,folio-store,folio-protocol,folio-server,folio-ctl}`
- 存储实现与测试：`crates/folio-store/src/lib.rs`
- 基准：`crates/folio-store/examples/write_p99.rs`
- WebDAV 流式验证：`probes/dav-put-rss/`（`src/main.rs` + `run_rss_test.sh`）
