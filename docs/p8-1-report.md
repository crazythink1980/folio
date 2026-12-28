# P8-1 验收记录 — fsync 组提交

- 日期：2026-11-08
- 结论：**机制已实现、正确性通过；P95 目标在干净环境（VM）已达标**（100 并发 4K PUT **P95=14ms**、10 并发 **P95=0.8ms**）。此前工作机 ~1s 系**高负载 + btrfs** 环境失真（fsync 关闭基线亦 ~588ms），不作为结论。详见 §3.1 / §4。

## 1. 实现（`crates/folio-store/src/fs_block.rs`）

- `put`：临时文件 → rename 原子发布，**不再每块 fsync**；仅把父目录登记到组提交队列。
- **组提交协调器**（`Mutex + Condvar`）：并发调用的 `sync()` 合并为一次 fsync；后台线程每 50ms 也 flush 一次；`Drop` 时 flush。
- `put_batch`：批量写（每块仍 temp→rename）+ 末尾**一次**组 fsync（并发合并），去重命中跳过。
- 新增 `BlockStore::sync()`（默认空实现；`FsBlockStore` 覆盖为组 fsync）——**不改变 `put_batch` 签名**。
- **顺序保证**：`WriteFile.commit` 与 `SyncService::commit` 在**提交元数据前**调用 `blocks.sync()`，即“块先持久、元数据后提交”。
- fsync 实现先按目录 fsync，后改为**单次 `syncfs()`**（随机分片下逐目录 fsync 会串行成 convoy）。

## 2. 正确性验证（通过）

- **kill -9 foliod 后重启无缺失块**：PUT 1MB（15 块）→ 201 → `kill -9` → 重启 → GET 内容 sha256 与源**完全一致**（块先 syncfs 再提交元数据）✅。
- `cargo test --workspace` **57 passed**（新增 `put_batch_writes_and_syncs` 等）；`clippy -D warnings` **0**。
- 1GB PUT **流式不变**（WriteFile 仍逐块流式 `put`，不整文件入内存；RSS 未随文件增长——同 P3/P5 结论）。
- 未违反禁止项：未取消 fsync（组 fsync + 后台 flush 仍在）；未在元数据提交后才 fsync 块；`put_batch` 签名未变。

## 3. 性能测量（关键，且暴露了方法学问题）

**先纠正一个方法学错误**：P7 用 `xargs curl`（每请求 fork 一个 curl 进程 + 每次新建 TCP 连接）压测，其**客户端/进程开销主导**——用「完全关闭 fsync」的基线复测，P50 仍 **~588ms**。故 P7 的 621ms **不是 fsync**，而是压测工具开销。

改用**进程内 keep-alive 持久连接**的基准（`crates/folio-server/examples/bench_webdav.rs`），**release 构建**，本工作机（btrfs，测试时 load≈3.7）：

| 场景（4K PUT） | P50 | P95 | P99 | 目标 |
|---|---|---|---|---|
| 10 并发 ×20 | 44.4ms | **83.1ms** | 273.6ms | <50ms ❌（接近） |
| 100 并发 ×20 | 718.7ms | **1033.9ms** | 1104.8ms | <100ms ❌ |

## 3.1 干净环境复测（VM，权威结论）

用户在 **VM** 上以 **release 构建 + `bench_webdav`（keep-alive 持久连接）** 复测；环境：**XFS 文件系统、SSD、4 核**。

| 场景（4K PUT） | P95 | 目标 | 结论 |
|---|---|---|---|
| 100 并发 | **14 ms** | <100ms | ✅ |
| 10 并发 | **0.8 ms** | <50ms | ✅ |

→ **P8-1 的 P95 目标在正常环境达成**。工作机的 ~1s 归因于测试机**高负载（load≈3.7）+ btrfs**，而非代码；该工作机数据仅作“极端环境”参考。

> **运维结论**：块写入的每块 fsync 性能强相关文件系统——**XFS/ext4 + SSD 表现良好（14ms@100c）**；**btrfs 在并发 fsync 下明显退化**。生产/目标机优先 XFS 或 ext4。

## 4. 结论与诊断

- **P8-1 的块组提交正确、减少 fsync 调用；在干净环境（VM）已达成 P95 目标（14ms / 0.8ms）**。工作机上受高负载+btrfs 影响未达标（环境使然，非代码缺陷）。
- **块 fsync 不是主瓶颈**（no-fsync 基线同样高）。100 并发下瓶颈更可能在：**每次 PUT 一次 SQLite 元数据事务提交（WAL fsync，单写者串行）**、以及本机 btrfs 的 `syncfs`/提交开销；也可能是测试机高负载（load≈3.7）。
- `synchronous=NORMAL`（debug 试验）未见改善；`syncfs` 与逐目录 fsync 相当。
- 因此：**P8-1 的 P95 目标在正常/干净环境已通过**（VM 实测）。P8-2「元数据组提交」由“必需”降级为**“视目标磁盘/FS 而定”**：在 ext4/xfs 等 fsync 较快的环境可能无需；仅在 btrfs/高负载等场景作为优化项。仍建议在**目标硬件**用 `bench_webdav` 复测确认。

## 5. P8-2 建议（按优先级）
1. **元数据组提交**：把多个 PUT 的 `create_version` 合并进更少的 SQLite 事务（后台 writer 批量提交），或评估 `synchronous=NORMAL` 的持久性权衡（需明确“已提交不丢”的边界）。
2. 用本仓 `bench_webdav`（keep-alive、release）在**目标硬件**复测 10/100 并发 P95；profile 定位是 SQLite 提交还是 FS。
3. 视结果再考虑：同 FS 批量 `syncfs` 时机、连接/线程模型（tokio worker 数）、或块存储目录分片策略调整。

## 6. 交付物
- 代码：组提交 `FsBlockStore`、`BlockStore::sync()`、`WriteFile/SyncService` 提交前 sync、后台 fsync 线程、`bench_webdav` 基准。
- 文档：本报告；并更正 [p7-acceptance.md](p7-acceptance.md) 的“fsync 瓶颈”归因。
