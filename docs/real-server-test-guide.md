# Folio 真实服务器测试指南（深信服超融合 + 真实 AD）

目标：在深信服超融合上开 3 台虚拟机，跑通 **AD 域认证（LDAP/LDAPS）→ WebDAV 挂载 → 同步客户端 → 会话 token → AD 同步 / users_cache → TLS → 故障演练** 全流程。

## 0. 拓扑与规划

| 虚拟机 | 系统 | 规格 | IP（示例） | 角色 |
|---|---|---|---|---|
| **DC01** | Windows Server 2022 | 2 vCPU / 4 GB / 60 GB | 192.168.10.10 | AD DS + DNS（+ AD CS 发证书） |
| **FOLIO01** | Rocky Linux 9（或 Ubuntu 22.04） | 4 vCPU / 8 GB / 100 GB（SSD 存储池，XFS） | 192.168.10.20 | `foliod` 服务端 |
| **CLIENT01** | Windows 11/10（或 Windows Server） | 2 vCPU / 4 GB / 60 GB | 192.168.10.30 | 加域客户端：WebDAV 映射 + Office + foliosyncd |

- 域：`corp.example.com`（NetBIOS `CORP`）；DNS 指向 DC01（`192.168.10.10`）。
- 主机名：`dc01.corp.example.com`、`folio01.corp.example.com`（在 DC01 的 DNS 里加 A 记录：`Add-DnsServerResourceRecordA -Name folio01 -ZoneName corp.example.com -IPv4Address 192.168.10.20`）。
- 端口（FOLIO01）：WebDAV `4918`、同步 API `8082`（**TLS**）；Admin `127.0.0.1:8081`、metrics `127.0.0.1:9000`（仅回环）。
- 账户/组（第 2 步创建）：组 **`folio-users`**；用户 **alice**（在组）、**charlie**（在组）、**bob**（**不在组**，用于验证被拒）；服务账号 **svc-folio**（服务端搜 AD 用）。
- 所有虚拟机开启时间同步（NTP）；FOLIO01 的数据盘用 **XFS/ext4 + SSD**（btrfs 并发 fsync 退化）。

---

## 1. 深信服超融合上开虚拟机

1. 登录 HCI 控制台 → **虚拟机 → 新建**。
2. 上传 ISO 到 ISO 库（Windows Server 2022、Rocky Linux 9 / Ubuntu 22.04）。
3. 每台按上表配 CPU/内存/磁盘；磁盘类型选 **virtio**（Windows 若无 virtio 驱动，安装时挂 `virtio-win` ISO，或先改 SATA/IDE 装完再换）。
4. 网络：桥接到业务网（192.168.10.0/24），静态 IP 按上表；DNS 指向 `192.168.10.10`。
5. 安装系统（Windows 装 Desktop Experience；Linux 最小安装 + `openssh-server`）。
6. 打开各 VM 的远程控制台/SSH，确认互相 `ping` 通、`nslookup dc01.corp.example.com` 正常。

---

## 2. AD 域控（DC01，Windows Server 2022）

### 2.1 装 AD DS + DNS
管理员 PowerShell：
```powershell
# 改主机名并设静态 IP（网卡名按实际改）
Rename-Computer -NewName "DC01" -Restart
# 重启后：
New-NetIPAddress -InterfaceAlias "Ethernet" -IPAddress 192.168.10.10 -PrefixLength 24 -DefaultGateway 192.168.10.1
Set-DnsClientServerAddress -InterfaceAlias "Ethernet" -ServerAddresses 127.0.0.1

Install-WindowsFeature AD-Domain-Services -IncludeManagementTools
Install-ADDSForest -DomainName "corp.example.com" -DomainNetbiosName "CORP" -InstallDns:$true -Force
# 自动重启；重启后登录验证：
Get-ADDomain | Select Name, DNSRoot, NetBIOSName
```
加 DNS 记录：
```powershell
Add-DnsServerResourceRecordA -Name folio01 -ZoneName corp.example.com -IPv4Address 192.168.10.20
Add-DnsServerResourceRecordA -Name client01 -ZoneName corp.example.com -IPv4Address 192.168.10.30
```

### 2.2 建 OU / 组 / 用户 / 服务账号
```powershell
$base = "DC=corp,DC=example,DC=com"
New-ADOrganizationalUnit -Name "Folio" -Path $base
$ou = "OU=Folio,$base"
New-ADGroup -Name "folio-users" -SamAccountName "folio-users" -GroupScope Global -GroupCategory Security -Path $ou

function New-DomainUser($n, $p) {
  New-ADUser -Name $n -SamAccountName $n -UserPrincipalName "$n@corp.example.com" `
    -AccountPassword (ConvertTo-SecureString $p -AsPlainText -Force) `
    -Enabled $true -Path $ou -PasswordNeverExpires $true
}
New-DomainUser "alice"   "P@ssw0rd-Alice"
New-DomainUser "charlie" "P@ssw0rd-Charlie"
New-DomainUser "bob"     "P@ssw0rd-Bob"
New-DomainUser "svc-folio" "Svc-P@ssw0rd-Folio"

Add-ADGroupMember -Identity "folio-users" -Members "alice","charlie"
# 记下组 DN（后面 user_filter 要用）：
Get-ADGroup "folio-users" | Select-Object -ExpandProperty DistinguishedName
# 期望：CN=folio-users,OU=Folio,DC=corp,DC=example,DC=com
```

### 2.3 DC 服务器证书（LDAPS 636 / StartTLS 需要）
**方案 A（推荐）：装 AD CS 企业根 CA，DC 自动注册 DC 证书**
```powershell
Install-WindowsFeature ADCS-Cert-Authority -IncludeManagementTools
Install-AdcsCertificationAuthority -CAType EnterpriseRootCA -CACommonName "Corp-Root-CA" `
  -CryptoProviderName "RSA#Microsoft Software Key Storage Provider" -KeyLength 2048 `
  -HashAlgorithmName SHA256 -ValidityPeriod Years -ValidityPeriodUnits 10
gpupdate /force
Restart-Service NTDS -Force     # 或重启 DC01
Get-ChildItem Cert:\LocalMachine\My | Select-Object Subject, NotAfter
```
导出 CA 证书（给 FOLIO01 / CLIENT01 信任）：
```powershell
$ca = Get-ChildItem Cert:\LocalMachine\Root | Where-Object { $_.Subject -like "*Corp-Root-CA*" } | Select-Object -First 1
Export-Certificate -Cert $ca -FilePath C:\corp-root-ca.cer -Type CERT
# 拷贝到 FOLIO01/CLIENT01 后转 PEM：
#   openssl x509 -inform DER -in corp-root-ca.cer -out corp-root-ca.crt
```
> 已有企业 CA 的话，直接给 DC 签发一张含 `dc01.corp.example.com` 的服务器证书即可（或用企业 CA 的根证书替换上面导出的 CA）。
> 只做临时测试：也可以 `ldap://...:389` + StartTLS（同样需要 DC 有服务器证书）。

### 2.4 验证 LDAPS / StartTLS 与 bind
在 DC01：`ldp.exe` → Connection → Connect → `dc01.corp.example.com`，端口 `636` + SSL（或 389 + Start TLS）→ 成功。
在 FOLIO01（Linux，**先完成 3.2 信任 CA**）：
```bash
openssl s_client -connect dc01.corp.example.com:636 -showcerts </dev/null 2>/dev/null | grep -E "Verify return code|subject="
# 期望 Verify return code: 0 (ok)
openssl s_client -connect dc01.corp.example.com:389 -starttls ldap -showcerts </dev/null 2>/dev/null | grep "Verify return code"

ldapsearch -H ldaps://dc01.corp.example.com:636 -x -D "svc-folio@corp.example.com" -W \
  -b "DC=corp,DC=example,DC=com" \
  "(&(sAMAccountName=alice)(memberOf:1.2.840.113556.1.4.1941:=CN=folio-users,OU=Folio,DC=corp,DC=example,DC=com))" \
  dn memberOf
```
期望：alice 查到（含 memberOf）；把过滤里 `alice` 换 `bob` 应**无结果**（bob 不在组）。

---

## 3. FOLIO01（Linux 服务端）

### 3.1 系统准备
```bash
# Rocky Linux 9 示例
hostnamectl set-hostname folio01.corp.example.com
# 静态 IP / DNS（nmcli 或 /etc/NetworkManager）
# 防火墙放行 WebDAV + 同步（admin/metrics 仅回环不用放）
sudo firewall-cmd --permanent --add-port=4918/tcp --add-port=8082/tcp && sudo firewall-cmd --reload
# 依赖（构建需要 gcc/pkg-config/openssl；运行需要 openssl/sqlite）
sudo dnf install -y gcc pkgconf-pkg-config openssl sqlite
# 数据盘 XFS 挂到 /var/lib/folio（按实际设备名）
sudo mkfs.xfs /dev/vdb && sudo mkdir -p /var/lib/folio && sudo mount /dev/vdb /var/lib/folio
echo "/dev/vdb /var/lib/folio xfs defaults 0 0" | sudo tee -a /etc/fstab
```
时间同步：`chronyc sources` 确认有源（AD 的 LDAP simple bind 不依赖 Kerberos 时钟，但仍建议同步）。

### 3.2 信任 AD 的 CA
```bash
sudo cp corp-root-ca.crt /etc/pki/ca-trust/source/anchors/corp-root-ca.crt
sudo update-ca-trust
openssl s_client -connect dc01.corp.example.com:636 -showcerts </dev/null 2>/dev/null | grep "Verify return code"   # 0 (ok)
```
（Ubuntu：`/usr/local/share/ca-certificates/` + `sudo update-ca-certificates`。）

### 3.3 构建
```bash
# Rust >= 1.85（edition 2024）。装 rustup 或系统 rust：
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y && source "$HOME/.cargo/env"
cd folio
cargo build --release -p folio-server --features ldap      # 关键：--features ldap 才有真实 AD 后端
# 产物：target/release/foliod
```
> 便携 tar.gz（`scripts/build-dist.sh`）里的 `foliod` 默认**未**编 `ldap` feature；真实 AD 请用上面的 `--features ldap` 构建。

### 3.4 Folio 服务端 TLS 证书（可替换企业证书）
```bash
sudo mkdir -p /etc/folio/tls
# SAN 要含实际访问用的主机名/IP：
bash scripts/gen-cert.sh /etc/folio/tls "DNS:localhost,IP:127.0.0.1,DNS:folio01.corp.example.com,IP:192.168.10.20"
# 生产：把企业签发的叶子证书/私钥放成 cert.pem/key.pem，ca.crt 发给客户端信任
sudo chmod 600 /etc/folio/tls/key.pem
```

### 3.5 配置
`/etc/folio/folio.toml`：
```toml
listen_addr  = "0.0.0.0:4918"
sync_addr    = "0.0.0.0:8082"
admin_addr   = "127.0.0.1:8081"
metrics_addr = "127.0.0.1:9000"
database_url = "/var/lib/folio/folio.db"
block_root   = "/var/lib/folio/blocks"
auth_mode    = "ldap"
admin_token  = "请替换为>=32字符的强随机串"
tls_cert     = "/etc/folio/tls/cert.pem"
tls_key      = "/etc/folio/tls/key.pem"
session_ttl_secs = 43200          # 登录会话有效期（12h）

[ldap]
url         = "ldaps://dc01.corp.example.com:636"
base_dn     = "DC=corp,DC=example,DC=com"
bind_dn     = "svc-folio@corp.example.com"
# bind_pw 放 /etc/folio/folio.env（FOLIO_LDAP_BIND_PW），不要写进这个文件
group_attr  = "memberOf"
# 只允许 folio-users 组成员（含嵌套子组）；登录名用短名 alice
user_filter = "(&(sAMAccountName={user})(memberOf:1.2.840.113556.1.4.1941:=CN=folio-users,OU=Folio,DC=corp,DC=example,DC=com))"
# list_filter 不写：自动由 user_filter 推导（{user}→*），users_cache 只含该组成员
```
`/etc/folio/folio.env`（`chmod 600`，属主 `folio`）：
```bash
FOLIO_CONFIG=/etc/folio/folio.toml
FOLIO_LDAP_BIND_PW=Svc-P@ssw0rd-Folio
# 测试期可缩短 AD 同步周期（默认 3600s）：
FOLIO_AD_SYNC_SECS=60
# 维护任务（默认 3600s / GC 窗口 72h / dry-run=true）
# FOLIO_MAINTENANCE_SECS=3600
# FOLIO_GC_WINDOW_HOURS=72
# FOLIO_GC_DRY_RUN=true
```
> 用 **389 + StartTLS** 时：`url = "ldap://dc01.corp.example.com:389"` + `starttls = true`。
> 登录名用 UPN（`alice@corp.example.com`）时：把 `user_filter` 的 `sAMAccountName={user}` 改成 `userPrincipalName={user}`。

### 3.6 安装 & 启动（systemd）
```bash
sudo useradd --system --home /var/lib/folio --shell /usr/sbin/nologin folio 2>/dev/null || true
sudo mkdir -p /var/lib/folio /etc/folio /etc/folio/tls
sudo chown -R folio:folio /var/lib/folio /etc/folio
sudo chmod 600 /etc/folio/folio.env
sudo install -m 0755 target/release/foliod /usr/local/bin/foliod
sudo cp packaging/systemd/foliod.service /etc/systemd/system/foliod.service
sudo systemctl daemon-reload
sudo systemctl enable --now foliod
sudo systemctl status foliod --no-pager
sudo journalctl -u foliod -n 50 --no-pager
```
期望日志：`auth_mode=ldap：使用真实 ldap3 后端`、`foliod started webdav=https://... admin=https://... sync=https://...`。

### 3.7 本机自检（认证）
```bash
ss -ltnp | grep -E ':(4918|8082|8081|9000)'      # admin/metrics 仅 127.0.0.1；4918/8082 为 0.0.0.0
B=https://folio01.corp.example.com:4918
# 1) 无凭据 → 401
curl -sk -o /dev/null -w '%{http_code}\n' -X PROPFIND -H 'Depth: 0' $B/
# 2) alice（在 folio-users）→ 207
curl -sk -u 'alice:P@ssw0rd-Alice' -o /dev/null -w '%{http_code}\n' -X PROPFIND -H 'Depth: 0' $B/
# 3) bob（不在组）→ 401
curl -sk -u 'bob:P@ssw0rd-Bob' -o /dev/null -w '%{http_code}\n' -X PROPFIND -H 'Depth: 0' $B/
# 4) 错误口令 → 401
curl -sk -u 'alice:wrong' -o /dev/null -w '%{http_code}\n' -X PROPFIND -H 'Depth: 0' $B/
# 5) 明文 http 应失败（已强制 TLS）
curl -s -o /dev/null -w '%{http_code}\n' -X PROPFIND -H 'Depth: 0' http://folio01.corp.example.com:4918/
```
> 注意：`user_filter` 用 `sAMAccountName={user}` 时，**登录名填短名 `alice`**，不要填 `CORP\alice` 或 UPN（要填 UPN 就改过滤器）。

### 3.8 会话 token（登录一次，之后 Bearer）
```bash
S=https://folio01.corp.example.com:8082
# 错误口令 → 401
curl -sk -o /dev/null -w '%{http_code}\n' -X POST -u 'alice:wrong' $S/auth/login
# 正确 → 200 + token
TOKEN=$(curl -sk -X POST -u 'alice:P@ssw0rd-Alice' $S/auth/login | python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])')
echo "token=${TOKEN:0:16}..."
# 用会话 token 访问 → 200
curl -sk -o /dev/null -w '%{http_code}\n' -H "Authorization: Bearer $TOKEN" "$S/list?path=/&depth=1"
# 无凭据 → 401
curl -sk -o /dev/null -w '%{http_code}\n' "$S/list?path=/&depth=1"
# 注销 → 200；再用旧 token → 401
curl -sk -o /dev/null -w 'logout=%{http_code}\n' -X POST -H "Authorization: Bearer $TOKEN" $S/auth/logout
curl -sk -o /dev/null -w '%{http_code}\n' -H "Authorization: Bearer $TOKEN" "$S/list?path=/&depth=1"
```
重启 foliod 后旧 token 也会 401（会话表在内存）。

### 3.9 AD 同步 / users_cache（只含有权用户）
```bash
ADM="Authorization: Bearer <admin_token>"
# 启动后立刻同步一次；等 FOLIO_AD_SYNC_SECS（测试设了 60s）再查
curl -sk -H "$ADM" https://127.0.0.1:8081/admin/users
```
期望：只含 `alice`、`charlie`（`folio-users` 成员），带 `groups`（memberOf DN 数组）与 `last_synced_at`；**bob 不出现**。
```bash
# 把 alice 移出组（在 DC01）：
#   Remove-ADGroupMember -Identity "folio-users" -Members "alice" -Confirm:$false
# 等下一次同步后：
curl -sk -H "$ADM" https://127.0.0.1:8081/admin/users      # 只剩 charlie
curl -sk -o /dev/null -w '%{http_code}\n' -u 'alice:P@ssw0rd-Alice' -X PROPFIND -H 'Depth: 0' https://folio01.corp.example.com:4918/   # 401
curl -sk -H "$ADM" 'https://127.0.0.1:8081/admin/audit?q=ad_sync'   # 看到 ad_sync（users=/removed=）
```
> 已签发的会话 token 在 TTL（`session_ttl_secs`）内仍有效；要立即生效可重启 foliod（内存会话清空）或把 TTL 调小。测完记得把 alice 加回组。

### 3.9b 每用户隔离（可选；服务端强制）
在 `folio.toml` 顶层打开（需 `auth_mode="ldap"`，且已解决真实 ldap3 认证）：
```toml
isolate_users = true          # 每个 AD 用户只能访问 /<username>/**（WebDAV + 同步 API 均强制）
admin_users   = ["admin"]     # 可选：管理员用户名，不受隔离限制
```
- 用户根目录 `/<username>` 在首次 WebDAV 请求或 `/auth/login` 时自动创建；
- WebDAV：alice 访问 `/alice/` 200/207，访问 `/` 或 `/charlie/` → **403**；MOVE/COPY 的 `Destination` 也受限；
- 同步 API：`POST /auth/login` 返回 `{"root":"/alice",...}`；`foliosyncd` 自动用该 root（无需额外配置），若需覆盖可在客户端配置 `remote_root = "/alice"`；
- `bob` 等非 `folio-users` 成员仍 401；管理员 `admin_users` 可访问全树。

### 3.10 管理接口（`folio` CLI 已支持 https / --ca-cert / --insecure）
```bash
# 推荐：信任 Folio 的 CA（自签场景用 /etc/folio/tls/ca.crt；企业 CA 已进系统信任时可省 --ca-cert）
folio --url https://127.0.0.1:8081 --ca-cert /etc/folio/tls/ca.crt --token <admin_token> storage status
folio --url https://127.0.0.1:8081 --ca-cert /etc/folio/tls/ca.crt --token <admin_token> user list
folio --url https://127.0.0.1:8081 --ca-cert /etc/folio/tls/ca.crt --token <admin_token> lock list
folio --url https://127.0.0.1:8081 --ca-cert /etc/folio/tls/ca.crt --token <admin_token> audit tail --limit 20
folio --url https://127.0.0.1:8081 --ca-cert /etc/folio/tls/ca.crt --token <admin_token> lock release <opaquelocktoken:...>

# 仅测试：跳过证书校验（不要在生产用）
folio --url https://127.0.0.1:8081 --insecure --token <admin_token> storage status

# 也可用环境变量：FOLIO_ADMIN_URL=https://127.0.0.1:8081 FOLIO_ADMIN_TOKEN=... FOLIO_ADMIN_CA_CERT=... folio storage status
# （未给 --ca-cert 时默认用系统 CA 存储；若 CA 不在系统信任且未 --insecure 会报证书错误）

# 等价 curl（-k 跳过校验）：
ADM="Authorization: Bearer <admin_token>"
curl -sk -H "$ADM" https://127.0.0.1:8081/admin/storage
```

---

## 4. 客户端测试

### 4.1 Windows 域内客户端（CLIENT01）
```powershell
# 加域（用域管理员），重启后用 CORP\alice 登录
Add-Computer -DomainName corp.example.com -Restart
```
1. **信任 Folio 的 CA**（否则 https 挂载/同步失败）：把 FOLIO01 的 `/etc/folio/tls/ca.crt` 拷到 `C:\ca.crt`
   ```powershell
   Import-Certificate -FilePath C:\ca.crt -CertStoreLocation Cert:\LocalMachine\Root
   ```
2. **启用 WebClient 并放开限制**（管理员 PowerShell）：
   ```powershell
   sc.exe config WebClient start= auto
   net start WebClient
   reg add "HKLM\SYSTEM\CurrentControlSet\Services\WebClient\Parameters" /v BasicAuthLevel /t REG_DWORD /d 2 /f
   reg add "HKLM\SYSTEM\CurrentControlSet\Services\WebClient\Parameters" /v FileSizeLimitInBytes /t REG_DWORD /d 4294967295 /f
   net stop WebClient & net start WebClient
   ```
3. **映射驱动器**（用户名用**短名** `alice`，与 `user_filter` 一致）：
   ```cmd
   net use Z: https://folio01.corp.example.com:4918/ /user:alice P@ssw0rd-Alice
   dir Z:\
   ```
   用 `bob` 应失败（401，不在 `folio-users` 组）。
4. **验收操作**：
   - 新建 `windows.txt` 写中文内容保存 → 在 FOLIO01 上 `curl -sk -u 'alice:P@ssw0rd-Alice' https://folio01...:4918/windows.txt` 核对内容；
   - 新建**中文文件名**、**中文子文件夹**；重命名/移动/删除；多层子目录里建文件；
   - 用 **Office** 打开/编辑/保存 `.docx/.xlsx`，观察 `~$` 临时文件（`exclude` 默认跳过 `~$`）与保存后版本推进；
   - 传一个大文件（几百 MB）看是否稳定。
5. **同步客户端 foliosyncd（Windows）**：在 Windows 上 `cargo build --release -p folio-client`（或拷贝构建产物）→ 运行 `foliosyncd.exe` → 首次自动弹配置向导：服务器地址 `https://folio01.corp.example.com:8082`、认证选「账号密码」`alice` / `P@ssw0rd-Alice`、本地文件夹；`ca_cert` 在配置文件里指向 `C:\ca.crt`（https 必需）。配置写入 `%USERPROFILE%\.config\foliosyncd\foliosyncd.toml`，口令单独存 `.foliosyncd.secret`（0600 语义）。
   > 手工 TOML：`server_url` / `username` / `local_dir` / `ca_cert`；口令用环境变量 `FOLIOSYNCD_PASSWORD`。

### 4.2 Linux 客户端（rclone / foliosyncd，可选）
```bash
sudo cp ca.crt /etc/pki/ca-trust/source/anchors/folio-ca.crt && sudo update-ca-trust
# rclone（WebDAV https）
rclone config create foliodav webdav url https://folio01.corp.example.com:4918/ vendor other \
  user alice pass "$(rclone obscure 'P@ssw0rd-Alice')"
rclone lsd foliodav:
rclone mount foliodav: /mnt/folio --vfs-cache-mode writes &     # 需要 /dev/fuse
```
```bash
# foliosyncd（Linux 桌面默认构建含向导/托盘；无 GUI 用 --no-default-features）
cargo build --release -p folio-client
./target/release/foliosyncd          # 首次运行弹向导；或 foliosyncd config 改设置
```
配置（`~/.config/foliosyncd/foliosyncd.toml`，chmod 600）：
```toml
server_url = "https://folio01.corp.example.com:8082"
username   = "alice"
local_dir  = "/home/alice/Folio"
ca_cert    = "/etc/folio/tls/ca.crt"
interval_secs = 60
```
口令：`export FOLIOSYNCD_PASSWORD='P@ssw0rd-Alice'` 或让向导写 `.foliosyncd.secret`。

### 4.3 同步功能验收
| 场景 | 操作 | 期望 |
|---|---|---|
| 本地新增 | 本地目录新建文件 | 2s 内 push；服务端 `/list?path=/` 可见 |
| 远端新增 | 另一客户端或 WebDAV 新建 | 本端 pull 周期内下载（`downloaded=` 日志） |
| 远端修改 | 改文件保存 | 本端替换为最新 |
| 远端删除 | WebDAV `DELETE` 或另一客户端删 | 本地文件移到 `~/.foliosyncd/deleted/<ts>/`（不静默删） |
| 冲突 | 两端同时改同一文件 | 本地生成 `xxx (conflict from <host> <ts>).ext` 副本；远端 master 不被覆盖 |
| 子目录 | 多层子目录新建/改/删 | 递归同步 |
| 会话 | 重启 foliod 后同步 | 旧 token 401 → foliosyncd 自动重新登录，同步继续 |
| 退出重开 | 杀掉 foliosyncd 再启动 | 重新登录（token 只在内存），已上传块不重传 |

---

## 5. 故障 / 安全 / 运维演练

```bash
# 1) kill -9 foliod 后重启：版本链完整、无半提交
sudo kill -9 $(pidof foliod); sudo systemctl start foliod
curl -sk -H "Authorization: Bearer $TOKEN" "https://folio01.corp.example.com:8082/manifest?path=/a.txt"   # version 不变，内容可读

# 2) 备份恢复（先备份块，后备份 db）
sudo rsync -a /var/lib/folio/blocks/ /backup/blocks/
sqlite3 /var/lib/folio/folio.db "VACUUM INTO '/backup/folio.db'"
#   用 /backup/folio.db + /backup/blocks 在新目录起一个实例，PROPFIND / 能列出原文件

# 3) 删 locks.sqlite → 重启 → 锁全部释放、读写正常
sudo rm -f /var/lib/folio/locks.sqlite*; sudo systemctl restart foliod
curl -sk -u 'alice:P@ssw0rd-Alice' -o /dev/null -w '%{http_code}\n' -X PUT --data-binary 'x' https://folio01.corp.example.com:4918/after.txt

# 4) 日志脱敏：确认口令/token 不出现在日志
sudo journalctl -u foliod | grep -iE 'password|P@ssw0rd|Bearer|token' | grep -v 'token 长度\|has_token\|sync_token' | head   # 应无敏感值
# 5) 权限：~/.foliosyncd 与 deleted 700；admin/metrics 仅 127.0.0.1
stat -c '%a %n' ~/.foliosyncd ~/.foliosyncd/deleted 2>/dev/null
ss -ltnp | grep -E ':(8081|9000)'        # 仅 127.0.0.1
```

性能冒烟（可选，release）：`cargo build --release -p folio-server --example bench_webdav`，对 `https://folio01...:4918` 用 keep-alive 打 100 并发 4K PUT（注：bench_webdav 是 http 客户端，若要打 TLS 请用 rclone/自定义客户端；或在测试环境临时用明文验证后切回 TLS）。

---

## 6. 验收清单（逐项打勾）
- [ ] DC01：域 `corp.example.com` 建好；`folio-users` 组含 alice/charlie，不含 bob；`svc-folio` 可 bind
- [ ] DC01：LDAPS 636（或 389+StartTLS）可用；`openssl s_client` Verify return code 0
- [ ] FOLIO01：`foliod`（`--features ldap`）启动，日志显示 ldap 后端 + https 三端口
- [ ] WebDAV：无凭据 401 / alice 207 / bob 401 / 错误口令 401 / 明文 http 失败
- [ ] 会话 token：登录 200 + token；Bearer 访问 200；logout 后 401；错误口令 401
- [ ] AD 同步：`/admin/users` 只有 alice/charlie（带 groups、last_synced_at）；把 alice 移出组后同步被移除、登录 401
- [ ] Windows 客户端：CA 信任 → `net use Z:` 成功；中文文件/目录、重命名/移动/删除、Office 保存、大文件
- [ ] foliosyncd：登录（会话 token）→ 新增/修改/删除/冲突/子目录 全部符合 §4.3
- [ ] 服务重启后 foliosyncd 自动重登；退出重开不重传
- [ ] 故障演练（kill -9 / 备份恢复 / 删 locks.sqlite / 远端删除→备份）通过
- [ ] （如启用隔离）alice 只能访问 /alice/，跨用户路径 WebDAV/同步均 403；admin_users 可访问全树
- [ ] 安全：日志无口令/token；admin 仅回环；`~/.foliosyncd` 700

---

## 7. 常见问题排查

| 现象 | 原因 / 处理 |
|---|---|
| `ldaps` 握手失败 / 证书校验错 | FOLIO01 未信任 AD 的 CA（§3.2）；或 DC 无服务器证书/SAN 不含 `dc01.corp.example.com`（§2.3） |
| 所有 AD 登录 401 | 服务账号 `bind_dn`/`bind_pw` 错；`base_dn` 错；`user_filter` 与登录名格式不符（短名 vs UPN）；组 DN 写错 |
| 组外用户也能登录 | `user_filter` 没带 `memberOf` 条件，或组 DN 写错；检查 §3.7 的 bob 测试 |
| 在组用户也 401 | `memberOf:1.2.840.113556.1.4.1941:=` 的组 DN 是否与 `Get-ADGroup` 输出完全一致（大小写/空格） |
| `foliosyncd` 连不上 / 401 | `server_url` 应为 **sync 端口 8082**（不是 WebDAV 4918）；https 必须配 `ca_cert`；用户名/口令错误 |
| Windows `net use` 失败 | CA 未装到「受信任的根」；WebClient 服务未启；`BasicAuthLevel`/`FileSizeLimitInBytes` 未设；用户名用了 `CORP\alice`（应短名 `alice`） |
| 服务重启后同步 401 | 会话表在内存，重启即失效 → foliosyncd 会自动重新登录；手工 curl 需重新 `/auth/login` |
| `folio` CLI 报证书错误 | https 需信任 CA：`--ca-cert <pem>`（自签用 `/etc/folio/tls/ca.crt`）或把企业 CA 装进系统信任；仅测试可用 `--insecure`。`folio --help` 可见 `--ca-cert`/`--insecure` |
| AD 同步没更新 | 默认 `FOLIO_AD_SYNC_SECS=3600`；测试设 60 并重启 foliod；或看 `journalctl` / `admin/audit?q=ad_sync` |
| 用户被移出组后还能用 | 已签发会话 token 在 `session_ttl_secs` 内有效；重启 foliod 或调小 TTL |
| 大文件/并发慢 | 数据盘用 XFS/ext4 + SSD（btrfs 并发 fsync 退化）；确认 `block_root` 在数据盘 |

---

## 8. 附：FOLIO01 一键冒烟脚本（示例，按实际口令/主机改）
```bash
#!/usr/bin/env bash
set -u
H=https://folio01.corp.example.com
W=$H:4918; S=$H:8082; A=https://127.0.0.1:8081
ADM="Authorization: Bearer ${ADMIN_TOKEN:-}"
code(){ curl -sk -o /dev/null -w '%{http_code}' "$@"; }
echo "WebDAV no-auth        : $(code -X PROPFIND -H 'Depth: 0' $W/)            (期望 401)"
echo "WebDAV alice          : $(code -u "alice:${ALICE_PW}" -X PROPFIND -H 'Depth: 0' $W/)   (期望 207)"
echo "WebDAV bob            : $(code -u "bob:${BOB_PW}" -X PROPFIND -H 'Depth: 0' $W/)      (期望 401)"
TOKEN=$(curl -sk -X POST -u "alice:${ALICE_PW}" $S/auth/login | sed -E 's/.*"token":"([^"]+)".*/\1/')
echo "sync login token len  : ${#TOKEN}                                        (期望 64)"
echo "sync bearer /list     : $(code -H "Authorization: Bearer $TOKEN" "$S/list?path=/&depth=1")  (期望 200)"
echo "admin /admin/users    : $(curl -sk -H "$ADM" $A/admin/users)"
echo "admin /admin/storage  : $(curl -sk -H "$ADM" $A/admin/storage)"
```
