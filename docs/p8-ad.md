# AD / LDAP 认证与 WebDAV 认证（P8）

## 行为
- `auth_mode = "ldap"` 时：
  - **WebDAV**：启用认证中间件——从 `Authorization: Basic` 取 `username/password` → `AuthProvider(LdapAuth)` bind；无凭据/错误 → **401**（`WWW-Authenticate: Basic`）。**仅 ldap 模式启用**（其它模式不拦，避免误锁）。
  - **同步 API**：`sync_auth = LdapAuth`，客户端用 `username` + `FOLIOSYNCD_PASSWORD`（Basic）。
  - **AD 同步任务**：每 `FOLIO_AD_SYNC_SECS`（默认 3600）拉 `list_users()` 写 `users_cache`（失败写 `audit_log` + `folio_ad_sync_failures_total` 指标）。
- 其它 `auth_mode`（token/local/none）：同步仍用 `sync_token`（Bearer），WebDAV 不启用认证（同现状）。

## 假后端（无 AD 环境联调，已实现并验证）
`FOLIO_FAKE_USERS="alice:pw:dev,ops;bob:pw2:dev"`（用户名:口令:组1,组2;…）。
```bash
FOLIO_AUTH_MODE=ldap FOLIO_FAKE_USERS="alice:pw:dev,ops;bob:pw2:dev" FOLIO_AD_SYNC_SECS=60 \
FOLIO_LISTEN_ADDR=127.0.0.1:4918 FOLIO_SYNC_ADDR=127.0.0.1:8082 FOLIO_ADMIN_ADDR=127.0.0.1:8081 \
FOLIO_ADMIN_TOKEN=<adm> FOLIO_DATABASE_URL=/var/lib/folio/folio.db FOLIO_BLOCK_ROOT=/var/lib/folio/blocks \
foliod
# WebDAV：无凭据 401 / -u alice:pw 207
curl -s -o /dev/null -w '%{http_code}\n' -X PROPFIND -H 'Depth: 0' http://127.0.0.1:4918/
curl -s -u alice:pw -o /dev/null -w '%{http_code}\n' -X PROPFIND -H 'Depth: 0' http://127.0.0.1:4918/
```
实测：WebDAV 无凭据 401、`alice:pw` 207、错误 401；同步 Basic 生效；`foliosyncd`（username+FOLIOSYNCD_PASSWORD）推送成功；`/admin/users` 出现 alice/bob。

## 真实 ldap3 后端（已实现，feature = `ldap`）
- 代码：`crates/folio-server/src/directory_ldap.rs`（`Ldap3Backend`，用 `ldap3` 的 **sync** + **tls-rustls**）。
- 逻辑：bind 时先用服务账号搜索出用户 DN 与组（`memberOf`），再用**用户 DN + 口令**做一次 SimpleBind 验证；绝不记录口令。`list_users()` 用服务账号按 `base_dn` 搜索写 `users_cache`。
- 依赖：`folio-server` 的 `Cargo.toml` 有 `ldap3`（optional）+ feature `ldap`，**默认不编译**。
- 启用：
  ```bash
  cargo build -p folio-server --features ldap      # 或发布构建
  export FOLIO_AUTH_MODE=ldap \
    FOLIO_LDAP_URL="ldaps://dc.corp:636" \
    FOLIO_LDAP_BASE_DN="DC=corp,DC=example,DC=com" \
    FOLIO_LDAP_BIND_DN="svc-folio@corp.example.com" FOLIO_LDAP_BIND_PW="***" \
    FOLIO_LDAP_USER_FILTER="(sAMAccountName={user})" FOLIO_LDAP_GROUP_ATTR="memberOf" \
    FOLIO_AD_SYNC_SECS=3600
  foliod
  ```
- `directory::build()` 优先真实后端（feature=ldap 且 env 齐全），否则回退到 FakeDirectory（`FOLIO_FAKE_USERS`）/ DenyDirectory。
- **运行验证**：真实 AD 登录（WebDAV + 同步）需企业 AD 环境实测；无 AD 时用假后端验证接线（已通过）。
- 禁止：口令不入日志/users_cache。

## 389 端口 / 明文 ldap 能不能用？（安全建议）

- **能**。`folio.toml [ldap] url = "ldap://dc01.corp.example.com:389"` 可以工作：`ldap3` 对 `ldap://` 走**明文 TCP**（默认不启 TLS）。我们的代码没有强制 `ldaps://`。
- **但不建议直接 389 明文**：认证走简单 bind（口令随 bind 请求明文经过网络），域内嗅探即可拿到域账号口令。
- **推荐**：`ldaps://…:636`；或 `ldap://…:389` + **StartTLS**（`ldap3` 需在 URL 或设置里开启 StartTLS —— 我们近期会补 `[ldap] starttls = true` 开关）。
- **AD 内部 CA**：`ldap3` 的 rustls 后端用**系统信任库**（`rustls-native-certs`）校验证书，所以 AD 用公司内部 CA 时，必须先把该 CA 装进系统信任（`/etc/pki/ca-trust/source/anchors/` + `update-ca-trust`），否则 `ldaps`/StartTLS 会握手失败。
- **仅内网/临时测试** 可以用 389 明文；上生产请 636 或 StartTLS。

## 服务端 AD 域设置（systemd / 环境变量）

`auth_mode=ldap` 时，AD 连接参数放在 **`folio.toml` 的 `[ldap]` 表**（`Config.ldap`）；环境变量 `FOLIO_LDAP_*` 可覆盖（便于用 env/secret 注入密码）。字段：

```toml
auth_mode = "ldap"
[ldap]
url         = "ldaps://dc01.corp.example.com:636"   # 域 corp.example.com
base_dn     = "DC=corp,DC=example,DC=com"
bind_dn     = "svc-folio@corp.example.com"          # 服务账号(只读)
# bind_pw   = "***"          # 可写此处(文件 0600)；或改用 env FOLIO_LDAP_BIND_PW
user_filter = "(sAMAccountName={user})"             # 用户用 UPN 时改 (userPrincipalName={user})
group_attr  = "memberOf"
starttls    = true                                   # 389 + StartTLS（需 AD 开启 LDAP over SSL/StartTLS）
```

等价的 **systemd 环境变量覆盖**写法（`/etc/folio/folio.env`，`chmod 600`；有则覆盖 `[ldap]`）：

`/etc/folio/folio.env`（`chmod 600`，root:root）：
```bash
FOLIO_AUTH_MODE=ldap
# ---- AD / LDAP 连接 ----
# 域：corp.example.com → base DN：DC=corp,DC=example,DC=com
FOLIO_LDAP_URL=ldaps://dc01.corp.example.com:636
FOLIO_LDAP_BASE_DN=DC=corp,DC=example,DC=com
# 服务账号（只读即可）：UPN 或完整 DN
FOLIO_LDAP_BIND_DN=svc-folio@corp.example.com
FOLIO_LDAP_BIND_PW=CHANGE_ME
# 用户过滤：按“用户如何登录”选
#  用户填纯账号 alice → (sAMAccountName={user})
#  用户填 alice@corp.example.com（UPN）→ (userPrincipalName={user})
FOLIO_LDAP_USER_FILTER=(sAMAccountName={user})
# 组属性（AD 用 memberOf，返回的是组 DN）
FOLIO_LDAP_GROUP_ATTR=memberOf
# AD 同步周期（秒）
FOLIO_AD_SYNC_SECS=3600
```
`folio.toml` 里也可设 `auth_mode = "ldap"`（等价于上面的 `FOLIO_AUTH_MODE`；两者任一即可）。

构建与启动：
```bash
cargo build --release -p folio-server --features ldap
# 证书/TLS 端口仍由 tls_cert/tls_key + listen/sync/admin 配置控制
systemctl enable --now foliod
```

### AD 行为
- **WebDAV**：启用 Basic 认证中间件——`Authorization: Basic user:pass` → LDAP bind；无/错→401。**仅 ldap 模式强制**。
- **同步 API**：`sync_auth = LdapAuth`；`foliosyncd` 用 `username` + `FOLIOSYNCD_PASSWORD`（Basic）。
- **AD 同步任务**：每 `FOLIO_AD_SYNC_SECS` 用服务账号 `list_users()` 写 `users_cache`（`sAMAccountName`→username、`displayName`、`memberOf`→groups）；失败写 `audit_log` + `folio_ad_sync_failures_total`。
- **Admin API** 仍用 `admin_token`（与 AD 无关）。

### 排障 / 注意（重要）
- **信任 AD 证书（二选一）**：
  1) 系统信任库：把 AD 根 CA 装进 foliod 所在机器的系统信任（见下）；
  2) 只给 foliod：在 `folio.toml` 的 `[ldap]` 设 `ca_cert = "/etc/folio/ca/corp-root-ca.crt"`（PEM；只信任该文件内的 CA，不依赖系统信任库；env `FOLIO_LDAP_CA_CERT`）。
- **仅测试**可设 `[ldap] no_tls_verify = true`（env `FOLIO_LDAP_NO_TLS_VERIFY`）跳过证书校验——**生产不要开**（会在日志打警告）。
- **必须用 LDAPS/可信证书**：`FOLIO_LDAP_URL=ldaps://...:636`。ldap3(tls-rustls) 会校验证书；**AD 用内部 CA 时，请把该 CA 装入系统信任**（`cp ca.crt /etc/pki/ca-trust/source/anchors/ && update-ca-trust`）后再启动，否则 bind 报证书错误。
- **登录名与过滤器要匹配**：客户端若发 `DOMAIN\user`，`(sAMAccountName={user})` 不会命中；建议用户用纯账号或 UPN，并按登录形态设置 `FOLIO_LDAP_USER_FILTER`（如 `(userPrincipalName={user})`）。
- 认证每次请求做“服务账号搜索 + 用户 bind”两次 LDAP 往返（当前未加连接池/缓存，P8 可优化）。
- 组以 `memberOf` 的**完整 DN** 存入 users_cache；做权限判断时需映射为短组名（后续）。
- 无 AD 环境先用 `FOLIO_FAKE_USERS="alice:pw:dev,ops"`（不设真实 LDAP 变量）+ `FOLIO_AUTH_MODE=ldap` 联调。
- 确认连通性：`openssl s_client -connect dc01.corp.example.com:636 -showcerts`；用 `ldapsearch -H ldaps://... -D svc-folio@... -W -b "DC=corp,DC=example,DC=com" "(sAMAccountName=alice)"` 验证 bind 与 base DN。

## 会话 token（登录一次，之后用 Bearer；避免每请求 LDAP bind）

`auth_mode = "ldap"` 时同步服务提供登录接口，客户端启动时认证一次、换取**进程内会话 token**：

- `POST /auth/login`（`Authorization: Basic user:pass`，或 JSON `{"username","password"}`）→
  `200 {"token":"<64位hex>","expires_in_secs":N,"username":"alice"}`；凭据错误 → 401。
- 之后所有同步请求带 `Authorization: Bearer <token>`；服务端查内存会话表（不再做 LDAP bind）。
- `POST /auth/logout`（Bearer）→ 注销会话。
- 会话有效期 `session_ttl_secs`（`folio.toml`，默认 43200=12h；env `FOLIO_SESSION_TTL_SECS`）；过期或**服务重启**后 token 失效。
- 客户端 `foliosyncd`：配置 `username` + 口令（`FOLIOSYNCD_PASSWORD` 或 `.foliosyncd.secret`）时，启动即自动登录换 token；请求遇 401 自动**重新登录一次**再重试（服务重启/过期无需人工干预）。token 只在内存，进程退出即丢，重启重新登录。
- `token` 模式不变：直接用预共享 `sync_token`（Bearer），无 `/auth/login`。
- WebDAV 也接受该会话 Bearer token；WebDAV 客户端（资源管理器/Finder/rclone）仍走 Basic（每次请求 LDAP bind，后续可加缓存）。

> 会话表在内存：多实例部署时各实例各自签发/校验（无共享），跨实例不通用；需要共享可后续把会话表落到 SQLite/Redis（当前单实例足够）。

## 按组限制（只允许某个组的用户使用同步 / WebDAV）

AD 下“只有某组用户能用”用 `user_filter` 加组条件即可——认证时先在 `base_dn` 子树按此过滤器搜用户，搜不到就 401：

- **含嵌套子组**（AD 2008+ 的 `LDAP_MATCHING_RULE_IN_CHAIN`）：
  ```toml
  user_filter = "(&(sAMAccountName={user})(memberOf:1.2.840.113556.1.4.1941:=CN=folio-users,OU=Groups,DC=corp,DC=example,DC=com))"
  ```
- **仅直接成员**：
  ```toml
  user_filter = "(&(sAMAccountName={user})(memberOf=CN=folio-users,OU=Groups,DC=corp,DC=example,DC=com))"
  ```

要点：
- `{user}` 会被替换为转义后的用户名；组 DN 从 AD 取：`Get-ADGroup folio-users | Select -Expand DistinguishedName`（或 `dsquery group -name folio-users`）。
- 组外用户：搜索无结果 → 认证失败 → **同步与 WebDAV 均 401**（两者共用同一个 `LdapAuth` 后端；会话 token 只由已认证主体签发）。
- 登录名用 UPN 时把 `sAMAccountName={user}` 换成 `userPrincipalName={user}`。
- **AD 同步 / users_cache 的语义（已与授权对齐）**：`users_cache` 表示**本系统用户 = 当前有权认证的用户集合**（供 `/admin/users`、`folio user list/quota`、`folio_users_cache_count` 使用；不参与鉴权，鉴权仍走 `user_filter`）。
  - 列举过滤器 `list_filter` 默认**由 `user_filter` 推导**：把 `{user}` 换成 `*` 并 AND `(objectClass=person)`——所以上面按组限制时，`users_cache` 自动只包含该组成员。
  - 每次 AD 同步是**全量对齐**：目录里已不存在（或已移出授权组）的用户会从 `users_cache` **删除**（`prune_users`，审计 detail 记 `removed=`）。
  - 如需不同口径可显式设 `list_filter`，例如：
    ```toml
    list_filter = "(&(objectClass=person)(memberOf:1.2.840.113556.1.4.1941:=CN=folio-users,OU=Groups,DC=corp,DC=example,DC=com))"
    ```
