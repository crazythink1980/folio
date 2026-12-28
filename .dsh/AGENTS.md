# Rust 项目公共规则（可跨项目复用）

## Rust 验证命令（仅限 Rust 项目）
修改 Rust 代码后按顺序执行：
1. cargo fmt
2. cargo clippy --all-targets -- -D warnings
3. cargo test

## Rust 错误处理
- 库 crate 用 thiserror，二进制边界用 anyhow。
- 禁止用 unwrap / expect 处理外部输入。

## Rust 工具安全
- 禁止执行 cargo publish / cargo install / cargo yank。
- 新增依赖前先确认 workspace 的 [workspace.dependencies] 是否已声明，优先复用。

## 通用工程纪律
- 新增 crate 前确认 workspace 内无重名。
- 不实现当前阶段范围之外的功能；扩展性通过 trait 预留，不提前实现。
- 每阶段必须有验收记录（docs/phase-N-acceptance.md）。
