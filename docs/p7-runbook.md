# Folio 运维 Runbook（P7）

## 普通用户首次使用（foliosyncd 桌面版）
1. 双击/运行 `foliosyncd`（默认构建含桌面能力）：无配置时**自动打开配置向导**（浏览器表单：服务器地址 / Token 或账号密码 / 本地文件夹）。
2. 提交后配置写入 `~/.config/foliosyncd/foliosyncd.toml`（**口令单独存 `~/.foliosyncd/…secret`，0600，不写主配置**），程序常驻**系统托盘**（状态图标：绿=完成/蓝=同步中/红=错误）。
3. 托盘右键：打开文件夹 / 暂停·恢复 / **设置…（重开向导）** / 退出；或命令行 `foliosyncd config` 修改。
4. 开机自启：`foliosyncd install`（Linux）；卸载：`foliosyncd uninstall`。
5. 服务器/无 GUI 环境用 `--no-default-features` 构建纯 daemon，配 `--config` 指向 TOML。


## 进程 / 端口 / 配置
- `foliod`（服务端）：WebDAV `listen_addr`、Admin `admin_addr`（仅回环）、同步 `sync_addr`、指标 `metrics_addr`。
- 配置：环境变量 `FOLIO_*` 或 `FOLIO_CONFIG=<toml>`。关键：`FOLIO_ADMIN_TOKEN`(≥32字符强随机)、`FOLIO_SYNC_TOKEN`、`FOLIO_DATABASE_URL`、`FOLIO_BLOCK_ROOT`。
- 维护任务开关：`FOLIO_MAINTENANCE_SECS`(默认3600)、`FOLIO_GC_WINDOW_HOURS`(默认72)、`FOLIO_GC_DRY_RUN`(默认 true；生产设 false)。

## 启动 / 停止
```bash
# 前台
FOLIO_CONFIG=/etc/folio/folio.toml /usr/local/bin/foliod
# 后台
setsid env FOLIO_CONFIG=/etc/folio/folio.toml /usr/local/bin/foliod >/var/log/folio/foliod.log 2>&1 < /dev/null &
echo $! > /run/foliod.pid
kill $(cat /run/foliod.pid)          # 停止
```
建议用 systemd 管理（服务端）：`/etc/systemd/system/foliod.service`，`ExecStart=/usr/local/bin/foliod`，`Restart=on-failure`。
客户端开机自启：`foliosyncd install --config /path/foliosyncd.toml`（Linux systemd user unit）。

## TLS（WebDAV / sync / admin 三端口）
- 生成测试证书（CA+服务器叶子，SAN=localhost,127.0.0.1）：`bash scripts/gen-cert.sh certs` → `certs/ca.crt`(CA)、`certs/cert.pem`(叶子)、`certs/key.pem`、`certs/ca.key`。
- 服务端配置（`folio.toml` 或 env）：`tls_cert = "certs/cert.pem"`、`tls_key = "certs/key.pem"`（env `FOLIO_TLS_CERT`/`FOLIO_TLS_KEY`）。**三端口同时启用 TLS**；未配置则明文（会告警），生产必须配置。
- 客户端：`server_url = "https://host:8082"`，`ca_cert = "certs/ca.crt"`（指向签发服务器证书的 CA）。
- 替换为企业证书：把 `tls_cert`/`tls_key` 指向企业签发的叶子证书与私钥，客户端 `ca_cert` 指向企业 CA 即可，无需改代码。
- 自检：`curl -k https://host:4918/ -X PROPFIND -H 'Depth: 0'`（-k 仅测试时跳过自签校验）。

## 备份 / 恢复
见 [backup-restore.md](backup-restore.md)。要点：
- 在线全量：`sqlite3 folio.db "VACUUM INTO '/backup/folio-YYYYMMDD.db'"`；**先备份块、后备份 db**（rsync 保留 mtime）。
- locks.sqlite 只备份 schema + 当前锁：`sqlite3 locks.sqlite ".dump locks" > locks.sql`。
- 恢复：停服务 → 放回 folio.db + blocks → 启动 → PROPFIND / `folio storage status` 校验。

## GC 手动触发
GC 是 foliod 内的**后台维护任务**（无独立 HTTP 触发）。手动触发方式：
1. 先 dry-run 看会删多少（安全）：
   `FOLIO_MAINTENANCE_SECS=60 FOLIO_GC_WINDOW_HOURS=72 FOLIO_GC_DRY_RUN=true` 启动 foliod，观察日志与 `/metrics` 的 `folio_gc_reclaimable_blocks`。
2. 确认后真实执行：`FOLIO_GC_DRY_RUN=false` 启动（启动即跑一次，随后按 interval）。
3. 结果核对：`audit_log` 里 `action='gc_orphan'` 的 detail（scanned/orphan/reclaimed/bytes）。
> 生产建议：先用 dry-run 评估，再在低峰期设 `FOLIO_GC_DRY_RUN=false` 跑一轮。

## 锁强制释放
```bash
FOLIO_ADMIN_URL=http://127.0.0.1:8081 FOLIO_ADMIN_TOKEN=<adm> folio lock list
FOLIO_ADMIN_URL=http://127.0.0.1:8081 FOLIO_ADMIN_TOKEN=<adm> folio lock release <opaquelocktoken:...>
```
释放写 `audit_log`（`action='lock_release'`）。

## 日志位置
- 服务端：stdout/`foliod.log`（建议 systemd journal 或重定向文件）；审计：`folio.db` 的 `audit_log` 表（`folio audit tail` / `GET /admin/audit`）。
- 客户端：stdout/journal；错误落本地日志（按需重定向）。
- **日志脱敏**：代码从不打印 token/password；排障时也勿把 `FOLIO_*_TOKEN` 贴入工单。

## ~/.foliosyncd/deleted 清理
远端删除的本地文件被移到 `~/.foliosyncd/deleted/<unix_ts>/`（目录 700）。按保留策略人工清理：
```bash
ls -1 ~/.foliosyncd/deleted/            # 各批次（unix 时间戳）
find ~/.foliosyncd/deleted -mindepth 1 -maxdepth 1 -type d -mtime +30 -exec rm -rf {} +
```
建议保留 ≥30 天。

## 压测脚本（在目标硬件运行；本机数字仅指示）
> 注意：用 `pkill -x foliod`（按进程名），**不要** `pkill -f 'target/debug/foliod'`（会匹配到脚本自身命令行而自杀）。
```bash
# 100 并发 4K PUT（目录 /w），PROPFIND（小目录 /p）
curl -s -o /dev/null -X MKCOL http://HOST:PORT/w; curl -s -o /dev/null -X MKCOL http://HOST:PORT/p
head -c 4096 /dev/urandom > /tmp/4k.bin
seq 1 300 | xargs -P100 -I{} curl -s --max-time 20 -o /dev/null -w "%{time_total}\n" \
  -X PUT --data-binary @/tmp/4k.bin http://HOST:PORT/w/{}.bin > put.txt
seq 1 300 | xargs -P100 -I{} curl -s --max-time 20 -o /dev/null -w "%{time_total}\n" \
  -X PROPFIND -H "Depth: 1" http://HOST:PORT/p/ > propf.txt
# 用 awk/sort 或 python 计算 P50/P95/P99（ms），并同时采集 /proc/<foliod>/status 的 VmHWM、pidstat 的 CPU/IO
```
1GB 同步：在 10 台客户端各自 `foliosyncd sync-once`（各自独立 config 目录与 state），用 `time` 记录并采集服务端 CPU/IOPS。
