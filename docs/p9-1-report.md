# P9-1 验收记录 — 删除传播（墓碑版本 + 回收站）

- 日期：2026-12-30
- 结论：**通过**。本地删除→远端墓碑→对端备份→恢复→拉回全链路 e2e 打通；块始终未被删除（GC 负责）。

## 1. 模型与协议
- 迁移 `0005_tombstones.sql`：`versions.deleted`（默认 0）+ `trash` 表（file_id/path/deleted_at/version_id）。
- `Version.deleted: bool`；`MetadataStore` 新增 `delete_version_cas`（BEGIN IMMEDIATE 乐观并发）、`restore_deleted`、`list_trash`。
- `POST /commit` 支持 `{"delete": true, "parent_version": N}`：CAS 校验通过写墓碑版本（size=0、无 chunks、deleted=1），**不物理删文件行或块**；`parent_version` 不匹配返回 409。
- `GET /manifest` 返回 `deleted: true`；`GET /list` 过滤掉当前版本为墓碑的文件；新增 `POST /restore?path=` 恢复；Admin `GET /admin/trash` 列出回收站。

## 2. 客户端 journal（本地删除传播）
- `StateStore` 新增 `local_deletions` 表（path → parent_version）。
- 每轮：① 检测本地删除（`sync_state` 有、本地文件无）→ 记录墓碑；② pull（有本地墓碑的路径不拉回，远端删除仍移本地备份）；③ push 本地删除墓碑（CAS，冲突保留下轮重试）；④ push 本地新增/更新。

## 3. 安全语义
- **远端删除**：对端本地文件移到 `~/.foliosyncd/deleted/<ts>/`（不静默删）。
- **本地删除**：传播为远端墓碑版本，旧版本/块仍在，可 `POST /restore` 恢复；`/admin/trash` 可查。
- **不覆盖**：删除同样受 `parent_version` CAS 保护，冲突返回 409，不静默覆盖对端修改。

## 4. 验证（两客户端 e2e）
```
A/B push a.txt,b.txt → B pull (downloaded=2)
A 删除本地 a.txt → push 墓碑：/list 仅 b.txt；/manifest /a.txt deleted=true version=3；/admin/trash 有记录
B pull → 本地 a.txt 移到 ~/.foliosyncd/deleted/<ts>/（不静默删）
POST /restore?path=/a.txt → version_id=1；/list 恢复 a.txt；B pull 拉回
块数始终 1（未删除任何块）
```
质量门：tests 59 + 5、clippy（含 `--features ldap`、client desktop/headless）全 0、`fmt`、`build --all-targets --locked` 通过。

## 5. 后续（P9-2）
- 树级原子提交（`POST /commit/tree`）：多文件/目录一次 CAS 提交；目录级 rename 单 op，而非“删+建”。
