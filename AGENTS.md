# Folio — 项目专用规则

## 项目结构
- `folio-domain`：领域模型、`BlockStore` trait、错误类型。不依赖任何存储/Web/数据库 crate。
- `folio-store`：`BlockStore` 的 fs 实现 + SQLite 元数据实现。
- `folio-protocol`：WebDAV（dav-server trait 实现）+ 同步协议（manifest / commit）。
- `folio-server`：组装，二进制 `foliod`。
- `folio-ctl`：CLI，二进制 `folio`。

## 依赖方向（禁止反向）
`folio-domain` ← `folio-store`
`folio-domain` ← `folio-protocol`
`folio-server` → `folio-domain` + `folio-store` + `folio-protocol`
`folio-ctl` → `folio-domain`

## 架构边界（不可违反）
- 块写入只通过 `folio_domain::BlockStore` trait；`folio-protocol` 禁止直接 `use std::fs` 或 OpenDAL 具体类型。
- WebDAV 只实现 `dav-server` 的 `FileSystem` / `LockSystem` trait，不自己解析 HTTP WebDAV 方法。
- 同步合并必须生成冲突副本，禁止静默覆盖任何一方。
- 元数据事务提交之前，新版本对读取路径不可见。
- 默认配置必须能在单机、无外部依赖下跑通（SQLite + fs + 本地密码）。

## 块级同步的正确性
- 块以 BLAKE3 hash 为键；写入前先 exists，已存在则跳过。
- 写入管道：临时文件 → fsync → rename；rename 竞态失败时回退 exists 检查并视为成功。
- 先确保所有块存在，再在一个数据库事务中提交 chunk_list。
- 冲突副本命名：`filename (conflict from <host> <timestamp>).ext`。

## 命名与二进制
- 领域模型 crate 使用 `folio-domain`（**不是** `folio-core`，避免与 crates.io 上的 PDF 库混淆）。
- 服务端二进制 `foliod`，CLI 二进制 `folio`。
- 项目不发布 crates.io；`cargo install --git` 安装时用 `--bin foliod --bin folio`。

## 与 .dsh/AGENTS.md 的关系
- `.dsh/AGENTS.md` 定义“所有 Rust 项目通用”的验证命令和错误处理纪律。
- 本文件定义“仅 Folio 成立”的架构边界和同步正确性规则。
- 两者同时生效；如有冲突，以本文件的具体约束为准（更具体优先）。
