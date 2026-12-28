# P3 验收记录 — folio-protocol WebDAV 桥接

- 日期：2026-11-08
- 范围：在 `folio-protocol` 实现 `dav-server` 的 `FileSystem` / `LockSystem`（GET/PUT/PROPFIND/MKCOL/DELETE/MOVE/COPY）。
- 结论：**通过**（协议层用 `DavHandler` 进程内集成测试全覆盖；1GiB PUT RSS 实测 1.28×；并发 409、DELETE 语义实测通过；rclone lsd/copy 中文路径实测通过；**Windows 资源管理器真机挂载的 读写 / 目录 / 重命名 / 移动 / 删除 / 中文路径 均实测通过**）。macOS Finder 与 `rclone mount` 待有 GUI / `/dev/fuse` 的机器补跑（见 §7）。

## 1. 实现一览

| 文件 | 作用 |
|---|---|
| `crates/folio-protocol/src/fs.rs` | `FolioFs`：`DavFileSystem` 实现 + 路径解析 + 元数据/目录项 + MOVE/COPY/DELETE |
| `crates/folio-protocol/src/file.rs` | `ReadFile`（GET 按块读）/ `WriteFile`（PUT 流式分块写、flush 提交元数据） |
| `crates/folio-protocol/src/cdc.rs` | 有界内存流式 FastCDC（16K/64K/256K） |
| `crates/folio-protocol/src/lock.rs` | `SqliteLockSystem`：SQLite `locks` 表 + 数据库唯一约束 |
| `crates/folio-protocol/examples/serve.rs` | 可运行 WebDAV 服务器（供 rclone/资源管理器/Finder 手动挂载） |
| `crates/folio-store/migrations/0002_p3.sql` | 唯一名索引、`pending_uploads`、`locks` 表 |
| `crates/folio-domain/src/store.rs` + `sqlite_meta.rs` | 新增 `list_versions` / `delete_file` / `rename_file` / 预留(`try_reserve_upload`,`release_upload`) |

方法映射：GET→`open(read)`；PUT→`open(write)`；PROPFIND→`metadata`/`read_dir`；MKCOL→`create_dir`；DELETE→`remove_file`/`remove_dir`；MOVE→`rename`；COPY→`copy`。

## 2. PUT（流式分块）

- **流式**：`WriteFile::write_bytes/write_buf` 收到每个 body 分片即喂入 `StreamingCdc`，达到块边界即 `blake3` 求哈希并 `BlockStore::put` 落块；**不落整文件临时盘、不整体缓冲**（待定缓冲 ≤ `max≈256KiB`）。
- **提交时机**：块写完后在 `flush()` 里提交元数据；**直接解构** `create_file_with_version(...)->(File,Version)`（新路径，单事务）或 `create_version(...)->Version`（已存在路径），**不做二次查询**。
- **块写失败不提交**：任一 `BlockStore::put` 失败即 `write_bytes` 返回错误，`flush` 不会被调用 → 元数据事务不提交；已写块成为孤儿，**由 P6 的 GC 回收**。
- 1GiB PUT 实测：HTTP 201，GET `Content-Length=1073741824`（内容一致）；服务端 `VmHWM` 11.5MB→14.7MB（**1.28× < 2×**），RSS 稳定在 ~14MB。

## 3. DELETE（顺序与已知限制）

`remove_file` / `remove_dir` 走 `delete_tree`，**严格按序**：

1. 遍历子树收集所有 file id；
2. 对每个 id `list_versions` → 逐个 `delete_version`（删版本行 + 块引用）；
3. 最后 `delete_file` 删 `files` 行（目录由外键级联删除子行）；
4. **绝不删除块文件**（GC 负责）。

**顺序理由**：先删版本、后删 files 行，崩溃时最多留下“版本变少”，而**不会**出现“files 已删但版本仍引用 → 孤儿版本”。

**已知限制（非原子）**：整个删除跨多个事务（每个 `delete_version` 一个事务 + 最后 `delete_file`），不是单一原子操作；进程中途崩溃可能留下“部分版本已删、files 行尚在”的中间态（可安全重试删除，幂等）。若需原子删除，后续可用单事务批量删除优化。

验收（`delete_multiversion_keeps_blocks` 测试）：多版本文件 DELETE 后 `get_manifest == None`，且各版本引用的块 `blocks.exists == true`。

## 4. PROPFIND（简单实现 + P99）

- 当前实现：`read_dir` 对每个子项**逐文件 `get_manifest`** 求大小（简单、正确）。
- 大目录（200 文件）实测（进程内 `read_dir`，50 次采样）：

  | 指标 | 值 |
  |---|---|
  | P50 | **≈ 47.9 ms** |
  | P99 | **≈ 54.6 ms** |

- 结论：O(N) 次 `get_manifest` 查询，200 文件已到 ~50ms 量级。**记录给 P7 压测**决定是否优化（如一次批量加载 manifest / 目录摘要缓存）。本阶段按任务要求保持简单实现。

## 5. LockSystem（SQLite，唯一约束由数据库保证）

- `locks(token PK, path, principal, timeout_at, shared, deep)`，并对排它锁在 `path` 上建**部分唯一索引** `WHERE shared=0`（数据库保证同路径至多一个排它锁）。
- `dav-server` 的 `DavLockSystem` 是**同步**接口：单个方法用 `block_in_place + Handle::block_on` 驱动 sqlx 查询（要求多线程 Tokio 运行时，`foliod`/示例/测试均满足）。
- 实现 `lock/unlock/refresh/check/discover/delete`；`check` 在锁后端异常时放行（避免锁故障拖垮全部请求）。
- 说明：锁库默认独立文件（`locks.sqlite`），与元数据库分离以免锁写放大影响元数据。

## 6. 并发同路径 PUT → 一个成功、一个 409，无半写入版本

- 新建路径：`open()` 在确认目标不存在且 `create` 后，先 `try_reserve_upload(path)`（`pending_uploads.path` 主键唯一）。并发的第二个 PUT 预约失败 → `open` 返回 `FsError::Exists` → PUT handler 映射为 **409 Conflict**。预约成功后，`flush()` 用 `create_file_with_version` 单事务提交，并释放预约。
- 若两写者都在目标“已存在”后到达，则各自走 `create_version`（追加版本），不产生半写入；`create_*` 的事务保证文件+版本+块引用要么全提交要么全不提交。
- 测试 `concurrent_put_same_path_conflict_409`：预约占位时再次 PUT 得 **409**；释放后 PUT 成功且 `list_versions==1`（无半写入版本）。
- **清理机制（方案 A）**：`try_reserve_upload` 在插入前先 `DELETE FROM pending_uploads WHERE timeout_at < now()` —— 过期预约在**下一次预约时被顺带清理**，无后台任务。因此空闲路径下过期行会残留、表会缓慢膨胀（不影响功能）。**P6 后台任务需补一条统一清理**：`pending_uploads` 与 `locks` 中 `timeout_at < now()` 的记录（两表都有 `timeout_at` 绝对过期列，清理逻辑可复用）。

## 7. 真实客户端验收

服务器启动方式（供手动挂载）：

```bash
cargo run -p folio-protocol --example serve -- ./folio-data 127.0.0.1:4918
```

### 7.1 rclone（已在沙箱实测，通过）

rclone v1.75.2，`vendor=other` 连接上面的服务器：

- `rclone lsd foliodav:` 初始为空；上传后列出中文目录 `备份`。
- `rclone copy ./src foliodav:/备份`（源含中文目录 `子目录`、中文文件 `报告.txt`、`README.txt`、`子目录/数据.bin`）退出 0。
- `rclone lsf -R foliodav:/备份` 输出：
  ```
  README.txt
  子目录/
  报告.txt
  子目录/数据.bin
  ```
  → 中文目录名 / 文件名正确。
- `rclone copy foliodav:/备份 ./back` 退出 0，`报告.txt`、`子目录/数据.bin` 与源 **字节一致（IDENTICAL）** → 完整 PUT/GET 往返 + 中文路径 OK。
- `rclone mount`：**本沙箱无法执行**——无 `/dev/fuse`（`fusermount3: fuse device /dev/fuse not found`），属环境限制而非代码问题。有 FUSE 的机器：`rclone mount foliodav: /mnt --vfs-cache-mode writes`。

结论：**rclone lsd / copy（上传 + 下载往返）/ 中文路径 = 通过**；`rclone mount` 待有 `/dev/fuse` 的环境补跑。

### 7.2 Windows 资源管理器（真机实测，通过）

- 环境：Linux 机跑 `foliod`（WebDAV 绑 `0.0.0.0:4918`，LAN IP `192.168.8.111`）；Windows 以
  **映射网络驱动器** `Z:` → `http://192.168.8.111:4918/`。
- 操作与**服务端核验**（本地绕开客户端缓存直接读服务端）：

  | 操作 | 服务端证据 | 结论 |
  |---|---|---|
  | 新建 `windows.txt` 写入「此文件是windows所建立并写入。」 | GET 200、`size=40`(UTF-8)、内容 **IDENTICAL**；版本 `v4`，1 个块 `eae0649d…100e26d len=40` | ✅ PUT/GET 往返 |
  | 新建中文名子文件夹「新建文件夹」 | PROPFIND 出现 `/新建文件夹/` | ✅ MKCOL + 中文目录名 |
  | 重命名 `hello.txt` → `hello windows.txt` | 原内容 `hello-windows`(13B) 未变 | ✅ MOVE/重命名 |
  | 移动 `windows.txt` → `新建文件夹/windows.txt` | GET 内容 40B **IDENTICAL**（跨目录 + 中文目录） | ✅ MOVE |
  | 删除文件 | 执行成功，服务端无遗留；块保留待 GC | ✅ DELETE |
  | 版本链为准 | MOVE/重命名不改版本（`version_id` 仍=4） | ✅ 无多余版本 |

- 存储统计：`block_count=2, file_count=2, dir_count=1, version_count=4`。
- 结论：**Windows 资源管理器：挂载 + 读写 + MKCOL + PROPFIND + 重命名 + 移动 + 删除 + 中文路径 = 通过**。

### 7.2b macOS Finder（待补）

需一台有 GUI 的 macOS 机器，Finder「连接服务器」`http://<host>:4918/`，跑一次 MKCOL → PUT → GET → MOVE → DELETE → LOCK（协议一致，预期与 Windows 相同），在 P5 前/试点阶段补跑。

### 7.3 Office 临时文件行为（P7 试点）

若 P3 无法覆盖，记录为 **P7 试点阶段验收项**：试点用户用 Office 打开 / 编辑 / 保存文档，观察是否出现锁冲突或文件损坏。

**协议层补充证据**：百分号编码 URI（`/资料/报告.txt`）经 `DavHandler` MKCOL→PUT→GET 内容一致且元数据解码为中文（`chinese_path_roundtrip` 测试）。

## 8. 禁止项核对

| 禁止项 | 状态 |
|---|---|
| 整文件落临时盘再分块 | ✅ 未违反：边收边分块、边写块，无整文件临时文件 |
| 用 `std::sync::Mutex` 做跨请求锁 | ✅ 未违反：并发新建用**数据库预约**（`pending_uploads` 唯一约束），锁系统用 SQLite `locks` 表；无跨请求 `Mutex` |
| 在 DELETE handler 里直接删块文件 | ✅ 未违反：只删版本与 files 行，块由 GC 回收（测试断言块仍在） |

## 9. 质量门

| 检查 | 结果 |
|---|---|
| `cargo build --workspace` | ✅ |
| `cargo test --workspace` | ✅ **32 passed**（domain 9 + store 13 + store 集成 1 + protocol 单元 1 + protocol WebDAV 集成 8） |
| `cargo clippy --workspace --all-targets -- -D warnings` | ✅ 0 warning |
| `cargo fmt --all --check` | ✅ |
| 空库迁移（含 0002：唯一名索引/锁表/预约表） | ✅ 迁移测试通过 |

## 10. 已知限制汇总

- PROPFIND 大目录 O(N) 查询（P99 ~55ms @200 文件），P7 评估优化。
- DELETE 非原子（多事务）；崩溃可留“版本变少”中间态，可重试。
- COPY 目录为递归复制元数据（块共享）；目标已存在时的覆盖语义未特化。
- MOVE 覆盖已存在目标未特化（依赖唯一约束报冲突）。
- 分段/范围写（Content-Range/PATCH）未实现，仅支持整文件 PUT。
- 锁库与元数据库默认分文件。
- 过期记录清理为**方案 A（懒清理）**：`pending_uploads` 在 `try_reserve_upload` 时按 `timeout_at < now()` 清理；`locks` 在 `lock()` 时清理过期锁，`check()/discover()` 用 `WHERE timeout_at IS NULL OR timeout_at > now` 过滤过期。空闲时两表过期行仍需 **P6 后台任务**按 `timeout_at < now()` 统一清理（两表均含 `timeout_at` 列，逻辑可复用）。
