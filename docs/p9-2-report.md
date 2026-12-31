# P9-2 验收记录 — 树级原子提交（/commit/tree）

- 日期：2026-12-31
- 结论：**通过**。`POST /commit/tree` 单事务应用 put/delete/rename，整批原子；rename 保留版本与块（目录 rename 为单行更新）；客户端识别本地重命名并用树提交批量下发删除/重命名。

## 1. 协议
- 迁移 `0006_tree.sql`：`tree_state` 单行全局树版本；每次元数据变更 +1。
- `GET /tree` → `{"tree_version": N}`。
- `POST /commit/tree` body：
  ```json
  {"parent_tree_version": 5, "ops": [
    {"op":"rename","from":"/a.txt","to":"/a2.txt","parent_version":1},
    {"op":"delete","path":"/b.txt","parent_version":2},
    {"op":"put","path":"/d.txt","chunk_list":[...],"parent_version":null}
  ]}
  ```
  200 → `{"tree_version":6,"results":[{"path":"/a2.txt","version_id":1},...]}`；
  409 → `{"error":"tree conflict","current_tree_version":..,"path":..,"current_version":..}`（**整批未生效**）。
- 语义：单事务（`BEGIN IMMEDIATE`）；先校验 `parent_tree_version`；每个 op 可选 `parent_version` 校验对应文件当前版本（不匹配整批回滚）；put 自动创建父目录链；delete 写墓碑并记 `trash`；rename 更新 `files` 行（**保留版本与块**，目标已存在/目录移动到自身子树→冲突/错误）；每用户隔离校验所有 op 路径。

## 2. 客户端（journal）
- 检测本地重命名：待删文件与本地新文件 **BLAKE3 内容一致** → 配对为 `rename` op（而非删+建）；
- 每轮将待删 + 重命名以**一次**树提交下发（`GET /tree` 取 parent_tree_version）；
- 冲突（树版本过期）→ 回退为逐文件删除（现有语义，下轮重试）；
- 成功后更新本地 `sync_state`（rename 目标继承旧 version_id 与内容哈希 → 后续 push 判定 UpToDate，不重传块）。

## 3. 验证
### 服务端（curl）
- 一次提交 rename + delete + put：`/list` 结果正确；`/manifest /a2.txt` `version_id` 仍为原值、块清单不变。
- 原子性：第二个 op `parent_version` 冲突 → 409，**第一个 op（put /e.txt）未生效**。
- 树版本过期（parent_tree_version=0）→ 409，不生效。

### 客户端 e2e
```
A push a.txt,b.txt → B pull
A 本地 mv a.txt a2.txt → runA: "renamed remotely /a.txt → /a2.txt"；/list a2.txt version=1（保留）
A 删除 b.txt → 树提交删除；/admin/trash 有 b.txt
B pull → 取回 a2.txt；a.txt、b.txt 移入 ~/.foliosyncd/deleted 备份
```

### 单元测试
`tree_commit_is_atomic_and_rename_preserves_version`：rename 保留版本与块引用；第二 op 冲突时第一 op 不生效；树版本过期冲突。

## 4. 质量门
`cargo test --workspace --exclude folio-client` **60 passed**；client 5 passed；clippy（domain/store/protocol/server/`--features ldap`/client headless+desktop）**全 0**；`fmt --check`、`build --all-targets --locked` 通过。

## 5. 说明 / 未做
- 客户端目前把 rename/delete 走树提交；**多文件 put 原子批**（同一树提交里放下整个保存集合）未做，仍是逐文件 `commit`（各自 CAS + 冲突副本），后续可把一轮 cycle 的所有 put 合并为一个树提交。
- 对端（B）看到 rename 表现为「旧名删除→备份 + 新名下载」，未做远端 rename 识别（可由 hash 匹配优化）。
- 树版本是**全局**的（任一用户变更都会使其他用户的树版本过期）；冲突时客户端有回退，未来可按用户根分片。
