# P7 验收记录 — 压测、故障演练、安全、试点、上线

- 日期：2026-11-08
- **环境声明（重要）**：以下压测在本**工作机**（Linux 桌面，/tmp btrfs、NVMe，测试时 load≈3.7）上完成，**非生产目标硬件**，数字仅作**指示性**参考，不能替代目标硬件压测（遵守“不用开发机数据冒充压测”）。
- **结论：P7 未通过（不能上线）**。功能与故障演练达标，但**小文件写 P95 不达标（真实瓶颈待 P8 profile；非单纯块 fsync，见 p8-1）**、**TLS 未实现**、**目标硬件全量压测 / 试点 / 打包未完成**。详见 §7 阻断项与 P8 建议。

## 1. 压测（指示性，工作机）

目录结构含至少两层子目录（WebDAV `/d1/d2`）。foliosyncd 已支持**子目录递归同步**（本表压测仍在根目录做，子目录同步另有 e2e 验证）。

| 场景 | 结果 |
|---|---|
| WebDAV **PROPFIND**（100 并发×3，小目录） | **P50 17.8ms / P95 36.3ms / P99 41.2ms**（✅ <100ms） |
| WebDAV **PUT 4K**（100 并发×3，工作机 curl） | P50 568 / P95 621 / P99 817ms（工作机高负载失真）；**VM release+keep-alive 实测 P95=14ms ✅**（见 p8-1 §3.1） |
| 服务端峰值 RSS（上述负载） | ~25 MB |
| 100 并发 × 2000（PUT+PROPFIND，目录随 PUT 增长） | **>150s 未完成**（PROPFIND 目录项增长 O(N) + 每块 fsync 串行） |

**方法学更正（见 [p8-1-report.md](p8-1-report.md)）**：本表用 `xargs curl`（每请求 fork curl + 新建连接）压测，**客户端/进程开销主导**——用“完全关闭 fsync”的基线复测 P50 仍 ~588ms。故 621ms **不是块 fsync** 造成；release+keep-alive 复测 100 并发 P95 ~1034ms，真正瓶颈更可能在**每次 PUT 一次 SQLite 提交(WAL fsync，单写者串行)** 或 btrfs 提交，待 P8 进一步 profile。

未在本环境跑（需目标硬件 + 更长时长）：**10 客户端 × 1GB 同步 P95<60s**、**PUT /blocks 单独 P99**、**GC 运行期 API P99 ≤1.5×**。这些必须在目标硬件执行（见 §7）。

## 2. 故障演练（本机 **全部 PASS**）

| 演练 | 结果 |
|---|---|
| kill -9 foliod，重启后版本链完整、无半提交 | ✅ 版本号 kill 前后一致(2→2)、内容正确（SQLite 单事务） |
| kill -9 foliosyncd，重启不重传/不重复版本 | ✅ `big.bin` 版本 first=4/second=4，再跑 UpToDate、缺失块为空不重传 |
| 从备份恢复 folio.db 到新目录→启动可读文件列表 | ✅ `VACUUM INTO` 恢复后 PROPFIND 列出 `/a.txt /b.txt /big.bin …` |
| 删除 locks.sqlite → 锁全部释放、读写正常 | ✅ 删库重启后 PUT=201、再次 LOCK=200 |
| 远端删除文件 → 本地移 `~/.foliosyncd/deleted/`（非物理删） | ✅ P6.5 e2e：本地文件移入备份，未静默删、未复活 |

## 3. 安全

| 项 | 状态 |
|---|---|
| admin_token 强度检查（<32 字符启动 warning） | ✅ 已实现（server main：`len<32` 告警） |
| `~/.foliosyncd/` 与 `deleted/` 权限 700 | ✅ 已实现（engine 创建设 0700，deleted 继承） |
| 日志脱敏：AD 密码 / Bearer token 不入日志 | ✅ 代码审计：`grep` 无 token/password 写入日志；客户端通知仅含路径/计数 |
| **强制 TLS（WebDAV / sync / admin 三端口），客户端 http→https** | ✅ 已实现（自签 CA+叶子；`tls_cert`/`tls_key` + 客户端 `ca_cert`；三端口与客户端 https 实测通过；生产替换企业证书） |

## 4. 试点（10–20 用户 / 2 周）

- **未执行**（需真实用户 + 两周，本会话无法进行，且禁止“跳过试点直接上线”）。
- 试点计划见 [p7-pilot-plan.md](p7-pilot-plan.md)。试点前必须补：**macOS Finder 挂载**、**rclone mount**（P3 遗留）、TLS。
- 子目录同步**已支持**（递归）；试点中若发现深层/大目录性能问题再优化。

## 5. 上线 checklist

见 [p7-launch-checklist.md](p7-launch-checklist.md)。当前**多项未签字**（容量/监控告警/回滚演练/TLS/打包/目标硬件压测/试点），**不可上线**。

## 6. 打包

- 当前提供：**二进制 + `foliosyncd install/uninstall`（systemd user unit）** + 源码构建说明（见 runbook）。
- Windows MSI / macOS DMG / Linux deb/AppImage **未制作**（阻断项，见 checklist）。

## 7. 阻断项（P7 不通过的原因 / P8 输入）

1. **服务端块写入 fsync 瓶颈**（最重要）：小文件 PUT 100 并发 P95 621ms。**P8 首优：group-commit / 批量 fsync 或放宽每块 fsync**（如每次 put 事务批量 fsync、或 `O_DSYNC` 合并、或按块大小分级策略）。压测复跑见 runbook 的压测脚本。
2. **TLS 未实现**：需在 WebDAV/sync/admin 三端口启用（建议 `tokio-rustls` + `rcgen` 自签/企业 CA），客户端 `https://`。
3. **目标硬件全量压测未做**：10 客户端 × 1GB、PUT /blocks P99、GC 期 P99；本机数字仅指示。
4. **试点未做**（微软/苹果 GUI + Office + 反馈）。
5. **打包未做**（MSI/DMG/deb/AppImage）。
6. **macOS Finder、rclone mount 未补**（P3 遗留，试点前置）。

## 8. 质量门（代码）
`cargo test --workspace` 56 passed；`clippy -D warnings` 0；`fmt` 通过；`build --all-targets --locked` 通过（本轮新增：token 强度告警、`~/.foliosyncd` 0700）。
