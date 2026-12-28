# P7 试点计划（10–20 用户 / 2 周）

## 前置（试点开始前必须完成）
1. **TLS 上线**（WebDAV/sync/admin + 客户端 https）。
2. **小文件写 P95 达标**（先解决 fsync 瓶颈，否则日常 Office 小文件保存会很卡）。
3. **macOS Finder 挂载** 与 **rclone mount** 验证（P3 遗留）。
4. 安装包（至少二进制 + `foliosyncd install` 说明；最好 deb/AppImage/MSI/DMG）。
5. 备份/告警/回滚演练完成（见上线 checklist）。

## 试点用户与范围
- 10–20 名用户，2 周；**支持子目录递归同步**。
- 分两组：A) Windows 资源管理器挂载 + Office；B) macOS Finder 挂载 + rclone mount。

## 必测场景
- Windows 资源管理器挂载 + **Office 打开/编辑/保存**（观察锁冲突、临时文件 `~$*`、保存后版本推进）。
- macOS Finder 挂载（连接 `http(s)://host:port/`）。
- rclone mount（有 FUSE 的机器）。
- **同步客户端与 WebDAV 客户端同时改同一文件** → 期望**冲突副本**、远端 master 不被覆盖。
- 挂载稳定性（长时间、断网重连）、同步速度、备份目录是否让用户困惑。
- 若用户有**子目录需求** → 记录为 **P8 第一优先级**。

## 反馈采集（结构化）
每个用户记录：挂载稳定性（掉线/重连次数）、同步延迟体感、冲突提示是否清晰、`~/.foliosyncd/deleted/` 是否困惑（是否误以为文件丢失）、Office 保存是否报错、整体 1–5 分。

## 成功标准
- 无**阻塞性**问题（无法挂载/丢数据/Office 无法保存属阻塞）。
- 非阻塞问题整理为 **P8 输入**（含深层目录性能、fsync/FS、告警项）。

## 输出
`docs/pilot-feedback.md`：逐用户结果 + 阻塞项清单 + P8 backlog（按优先级）。
