# P7 上线 Checklist（当前：**不可上线**）

格式：状态 ✅ 已完成 / ⬜ 未完成 / 🚫 阻断。签字栏上线前逐项签。

| # | 项 | 状态 | 说明 | 签字 |
|---|---|---|---|---|
| 1 | 压测达标（WebDAV 小文件 P95<100ms、1GB 同步 P95<60s） | ⬜ 部分 | WebDAV 4K PUT **VM 实测 P95=14ms(100并发)/0.8ms(10并发) ✅**；1GB 同步 P95 与目标硬件复测 ⬜ | |
| 2 | PUT /blocks P99、GC 期 API P99≤1.5× | ⬜ | 需目标硬件压测 | |
| 3 | 故障演练全部通过 | ✅ | kill -9 foliod/foliosyncd、备份恢复、锁库丢失、远端删除备份 全 PASS | |
| 4 | 强制 TLS（WebDAV/sync/admin + 客户端 https） | ✅ 已实现 | 自签 CA+叶子（`scripts/gen-cert.sh`），配置 `tls_cert`/`tls_key`，客户端 `ca_cert`；三端口+客户端 https 实测通过；生产替换企业证书即可（配置证书即三端口全 TLS，未配则明文告警，上线须配置） | |
| AD/LDAP 用户登录（WebDAV + 同步） | ✅ 实现 / ⬜真实AD运行验证 | 假后端验证通过（401/207/Basic/AD同步→users_cache）；真实 `ldap3` 后端已实现并 `--features ldap` 编译通过；真实 AD 运行验证待企业环境 | |
| 5 | admin_token ≥32 字符强随机 | ⬜ | 已加启动告警；上线须配置达标 | |
| 6 | 日志脱敏（无 token/password） | ✅ | 代码审计无泄露 | |
| 7 | `~/.foliosyncd` 权限 700 | ✅ | 已实现 | |
| 8 | 备份可恢复（含块）演练 | ✅ | VACUUM INTO 恢复验证 | |
| 9 | 监控告警（block usage/GC 失败/AD 同步失败/admin 延迟） | ⬜ | 指标已暴露，告警规则/接入监控系统未配 | |
| 10 | 容量水位评估（块增长/磁盘水位） | ⬜ | 需按目标容量评估 + 阈值 | |
| 11 | 回滚方案（保留旧文件服务器只读） | ⬜ | 需运维制定并演练 | |
| 12 | 运维文档齐全（备份恢复/GC 触发/锁释放/日志/deleted 清理） | ✅ | [p7-runbook.md](p7-runbook.md)、[backup-restore.md](backup-restore.md) | |
| 13 | 试点（10–20 用户 2 周）无阻塞问题 | 🚫 | 未进行（见 [p7-pilot-plan.md](p7-pilot-plan.md)） | |
| 14 | macOS Finder / rclone mount 验证 | ⬜ | P3 遗留，试点前置 | |
| 15 | 安装包 | ✅ 便携 tar.gz / ⬜ deb·rpm·AppImage·MSI·DMG | 已产出 `dist/folio-0.1.0-linux-x86_64.tar.gz`（三二进制+配置+systemd+安装脚本，冒烟通过）；其余平台构建说明见 [p7-packaging.md](p7-packaging.md) | |

> 结论：存在 🚫 阻断项（1/4/13）与多项 ⬜，**不得全量上线**。
