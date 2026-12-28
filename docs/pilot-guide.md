# Folio 试点指南（10–20 用户 / 2 周）

目标：在真实用户、真实机器上验证“可用”，把阻塞问题与 P8 输入收集齐；**不跳过试点直接全量上线**。

## 0. 试点准入（开始前必须全部满足）
- [ ] **TLS 已上线**（三端口证书已配；客户端 `https` + `ca_cert`）。
- [ ] **性能达标**：目标硬件 WebDAV 小文件 P95 < 100ms（已知 VM/XFS/SSD 实测 14ms@100c）。
- [ ] **1GB×10 客户端同步 P95 < 60s**、**GC 期 API P99 ≤ 1.5× 基线**（目标硬件压测记录）。
- [ ] **故障演练通过**（kill -9 foliod/foliosyncd、备份恢复、删 locks.sqlite、远端删除→备份）。
- [ ] **macOS Finder 挂载** 与 **rclone mount** 已验通（P3 遗留）。
- [ ] 安装包就绪（Linux tar.gz/rpm；Windows MSI 或 zip；macOS pkg/dmg）。
- [ ] 监控告警接入（`/metrics` 关键指标 + 磁盘水位）、**回滚方案**（旧文件服务器保留只读）。

## 1. 时间线
| 阶段 | 内容 |
|---|---|
| 试点前 1 周 | 满足准入；装 1 台服务器 + 2 台内部试机（Win/mac）先自测走通 |
| 第 1 周 | 10–20 用户接入；每日收集反馈 + 监控；**只修阻塞问题，不改大功能** |
| 第 2 周 | 稳态观察；整理 P8 输入；出试点结论 |

## 2. 服务端部署（管理员）
1. 按 [build-and-package.md](build-and-package.md) 编译/安装 `foliod`；写 `/etc/folio/folio.toml`（token、路径、TLS 证书）。
2. `systemctl enable --now foliod`；防火墙放行 **4918(WebDAV)**、**8082(sync)**；**admin 8081 仅回环**。
3. 生成/配置证书（`scripts/gen-cert.sh` 或企业证书）；确认 `https://SERVER:4918/` PROPFIND 返回 207。
4. **备份**：定时 `VACUUM INTO` folio.db + `rsync` blocks（见 [backup-restore.md](backup-restore.md)，顺序：先块后 db）。
5. 监控：抓 `folio_block_bytes / gc_failures / admin_requests / sqlite_connections` 等指标；磁盘水位告警。

## 3. 用户端接入
- **Windows**：安装 `foliosyncd`（MSI 或解压运行）→ 双击走配置向导（服务器 `https://SERVER:8082` + token，或 AD 账号密码）→ 托盘常驻；资源管理器 `net use Z: https://SERVER:4918/`（WebDAV，输入凭据）。
- **macOS**：运行 `foliosyncd` 走向导；Finder「连接服务器」`https://SERVER:4918/`。
- **Linux**：`foliosyncd`（桌面版）双击/运行走向导；或 `rclone mount` 走 WebDAV。
- 开机自启：`foliosyncd install`（Linux systemd user unit；Windows/macOS 按其平台设置）。

## 4. 每个用户要走的测试场景（发成一页清单）
1. 挂载/同步基础：本地新建文件 → 2s 内同步到服务器；另一台设备能看到。
2. 双向更新：A 改文件 → B 的 foliosyncd 在周期内下载替换 + 通知。
3. **冲突**：两端同时改同一文件 → 本地生成**冲突副本**（不覆盖远端），确认副本命名清晰。
4. **删除**：远端删除 → 本地文件移到 `~/.foliosyncd/deleted/`（不静默删）；本地删除 → 第一版不传播到远端（是否困惑？）。
5. **子目录**：在多层子目录建/改/删文件，确认递归同步正常。
6. **Office（Windows）**：用 Office 打开/编辑/保存文档，观察是否报错、`~$` 临时文件是否被同步、保存后版本推进/冲突。
7. 稳定性：长时间挂载、断网重连、大文件（1GB）传输。
8. WebDAV 与同步客户端**同时**操作同一文件 → 期望冲突副本而非覆盖。

## 5. 反馈收集
- 用 [pilot-feedback.md](pilot-feedback.md) 模板逐用户记录：挂载稳定性、同步速度体感、冲突提示是否清晰、`~/.foliosyncd/deleted/` 是否让用户困惑、Office 保存、评分。
- 每周汇总：**阻塞问题**（无法挂载/丢数据/Office 无法保存属阻塞，需当周修）+ 非阻塞体验项 + 子目录/深层性能。

## 6. 成功标准
- 无**阻塞性**问题（能稳定挂载、无数据丢失、Office 可正常保存）。
- 非阻塞问题整理为 **P8 输入**（按优先级），子目录/深层目录性能、告警项优先。

## 7. 回滚与应急
- 保留旧文件服务器**只读**，试点期不删除旧数据；出严重问题时给用户切回旧地址。
- 服务器故障：按 [p7-runbook.md](p7-runbook.md) 备份恢复；锁异常用 `folio lock release <token>`；GC 用 dry-run 先评估。

## 8. 输出
`docs/pilot-feedback.md` 汇总 + 试点结论（放行 / 需整改项）+ P8 backlog。
