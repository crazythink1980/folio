# Folio 编译与打包指南

从源码编译 `foliod`（服务端）、`folio`（管理 CLI）、`foliosyncd`（同步客户端），并打包分发。

## 1. 环境与依赖

- **Rust**：`rustc ≥ 1.85`（项目为 edition 2024）。推荐最新 stable。
- **C 编译器**：`cc`/`gcc`（`rusqlite`/`sqlx` 的 bundled SQLite、`ring` 需要）。
- **pkg-config**：`pkg-config`（探测系统库）。

### Linux 桌面构建（编译 `foliosyncd` 桌面版需要 GUI 库）
- Fedora：`sudo dnf install gcc pkgconf-pkg-config gtk3-devel libappindicator-gtk3-devel`
- Debian/Ubuntu：`sudo apt-get install build-essential pkg-config libgtk-3-dev libayatana-appindicator3-dev`
> 仅部署**服务端**无需 GTK：只编译 `folio-server` / `folio-ctl` 即可（见下）。

### macOS / Windows
- macOS：装 Xcode Command Line Tools 即可；客户端托盘/通知用系统原生。
- Windows：装 MSVC Build Tools（“C++ 生成工具”）；`rusqlite` 自带 bundled SQLite。

## 2. 从源码编译（release）

```bash
# 全量 workspace（含桌面客户端，Linux 需上面的 GTK/AppIndicator）
cargo build --release

# 只做服务器/无 GUI 环境（不编译桌面客户端，不需要 GTK）
cargo build --release -p folio-server -p folio-ctl
cargo build --release -p folio-client --no-default-features   # 纯 daemon 客户端

# 启用“真实 LDAP/AD 后端”（可选，会拉 ldap3 依赖）
cargo build --release -p folio-server --features ldap
```
产物：`target/release/{foliod, folio, foliosyncd}`。

> 验证：`cargo test --workspace`、`cargo clippy --all-targets -- -D warnings`。
> 本仓 CI 对 `folio-client` 用 `--no-default-features` 校验（CI runner 无 GTK）；桌面版请在桌面机/发布机构建。

## 3. 配置

### 服务端 `folio.toml`（示例见 `packaging/config/folio.example.toml`）
```toml
listen_addr  = "0.0.0.0:4918"     # WebDAV（资源管理器/Finder/rclone）
sync_addr    = "0.0.0.0:8082"     # 同步 API（foliosyncd）
admin_addr   = "127.0.0.1:8081"   # 仅回环
metrics_addr = "127.0.0.1:9000"
database_url = "/var/lib/folio/folio.db"
block_root   = "/var/lib/folio/blocks"
auth_mode    = "token"            # none/local/token/ldap
admin_token  = "≥32字符强随机"
sync_token   = "随机串"
# TLS：配置证书即三端口 https（生产替换企业证书）
# tls_cert = "/etc/folio/tls/cert.pem"
# tls_key  = "/etc/folio/tls/key.pem"

# AD/LDAP（auth_mode="ldap" 时）：
# [ldap]
# url="ldaps://dc01.corp.example.com:636"  base_dn="DC=corp,DC=example,DC=com"
# bind_dn="svc-folio@corp.example.com"     user_filter="(sAMAccountName={user})" group_attr="memberOf"
# bind_pw 也可用 env FOLIO_LDAP_BIND_PW 注入
```
启动/服务端自启：见 systemd 单元 `packaging/systemd/foliod.service`（`User=folio`，`EnvironmentFile=/etc/folio/folio.env`）；`systemctl enable --now foliod`。

### 客户端 `~/.config/foliosyncd/foliosyncd.toml`（chmod 600；示例见 `packaging/config/foliosyncd.example.toml`）
```toml
server_url         = "http://SERVER_IP:8082"   # 配 TLS 用 https:// 并填 ca_cert
token              = "<与服务器 sync_token 一致>"
local_dir          = "/home/USER/Folio"
interval_secs      = 300
exclude            = ["~$", ".tmp", ".swp"]
upload_limit_bps   = 0
download_limit_bps = 0
upload_concurrency = 4
# ca_cert = "/home/USER/.config/foliosyncd/ca.crt"
```
普通人更简单：**双击/运行 `foliosyncd` → 首次自动弹配置向导**；改设置用 `foliosyncd config` 或托盘“设置…”。
- `auth_mode=ldap` 时客户端用 `username` + 环境变量 `FOLIOSYNCD_PASSWORD`（Basic）。
- 口令不写主配置：向导写到同目录 `.foliosyncd.secret`（0600）；也可用 `FOLIOSYNCD_PASSWORD`。

### TLS 证书
```bash
bash scripts/gen-cert.sh certs     # 生成 CA + 服务器叶子证书（测试用）
#   certs/ca.crt(CA) certs/cert.pem(叶子) certs/key.pem
# 服务端 tls_cert=certs/cert.pem  tls_key=certs/key.pem
# 客户端 ca_cert=certs/ca.crt
```
生产替换为企业 CA 签发的叶子证书 + 私钥 + 对应 CA 即可，无需改代码。

## 4. 打包分发

### Linux 便携 tar.gz（已内置脚本，最快）
```bash
bash scripts/build-dist.sh
# -> dist/folio-<ver>-linux-x86_64.tar.gz
#    bin/{foliod,folio,foliosyncd}  config/  systemd/  scripts/folio-gen-cert.sh  install.sh
sudo ./install.sh   # 解压后执行：装到 /usr/local/bin + /etc/folio + systemd
```

### deb / rpm / AppImage / Windows MSI / macOS DMG
详细步骤见 [p7-packaging.md](p7-packaging.md)。要点：
- **deb**：`dpkg-deb --build`（需 dpkg-deb）。
- **rpm**：`rpmbuild -ba folio.spec`（Fedora 自带 rpmbuild）。
- **AppImage**：`linuxdeploy` + `appimagetool` 打 `foliosyncd` 桌面版。
- **MSI**：WiX/Inno Setup，含 3 个 exe；服务用 `sc create`/WinSW；代码签名。
- **DMG**：`pkgbuild`→`productbuild`→`hdiutil`；codesign + notarytool 公证；LaunchAgent 自启。

## 5. 安装后自检
```bash
foliod --help || true                    # 二进制可运行
curl -k https://SERVER:4918/ -X PROPFIND -H 'Depth: 0'      # 207（TLS 配了用 -k 测试）
FOLIO_ADMIN_URL=http://127.0.0.1:8081 FOLIO_ADMIN_TOKEN=<adm> folio storage status
curl -k https://SERVER:9000/metrics 2>/dev/null | head      # 指标
```

## 6. 已知限制（分发时说明）
- `foliosyncd` **支持子目录递归同步**；第一版仅根级删除的“整目录远端删除→整目录移备份”等边界见 [sync-deletion-semantics.md](sync-deletion-semantics.md)。
- **TLS 需配置证书才启用**；未配则明文（仅可信网络）。
- 同步认证：`token` 模式用 Bearer；`ldap` 模式用账号密码（Basic）。WebDAV 认证仅 `ldap` 模式强制。
- 每块 fsync 性能强相关文件系统：**XFS/ext4 + SSD 佳，btrfs 并发下退化**。
