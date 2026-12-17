# Design

## Context

`queries.rs` 的 24 个内联 module（users、invites、channels、delivery_accounts、qq_accounts、wechat_ilink_accounts、recipients、recipient_bindings、channel_destinations、channel_targets、plugins、custom_plugins、oauth、audit、deliveries、delivery_legs、delivery_leg_targets、delivery_stats、delivery_notices、wechat_notices、wechat_pending、recipient_bind_sessions、wechat_login_sessions、system_alerts）都以 `pub mod X { use super::*; ... }` 形式写在同一个文件中，彼此通过 `super::*` 共享顶层 helper、模型与 sqlx 导入。

## Goals / Non-Goals

**Goals:**

- 每个领域查询拥有独立文件，保留既有公开路径 `db::queries::<domain>`。
- 文件规模显著下降，修改一个领域只需打开对应文件。

**Non-Goals:**

- 不修改任何 SQL、函数签名、排序/分页语义或错误处理。
- 不重命名任何 module 或函数，不调整调用方导入风格。

## Decisions

1. **目录 module + `pub mod` 重导出**：`queries/mod.rs` 声明 `pub mod users;` 等，内部子文件通过 `use super::{...}` 显式引入所需顶层项，而不是依赖 `use super::*` 的隐式共享；这迫使模块依赖可见，但函数路径不变。
2. **公共 helper 留在 `mod.rs`**：`normalize_pagination`、`MAX_PAGE`、`like_contains` 与通用导入保留在 `mod.rs`，子 module 按需 `use super::...`。
3. **测试归属**：顶层 `#[cfg(test)] mod tests` 若只测本文件 helper 则保留在 `mod.rs`；若测具体领域查询则随领域 module 移动或保留（确认编译通过即可）。
4. **机械迁移**：使用脚本或分步剪切保证每个 module 内容逐字搬迁，仅调整 `use` 导入路径与 `pub` 可见性。

## Risks / Trade-offs

- [跨 module 共享的私有 helper 可见性不足] → 将需要的 helper 改为 `pub(super)` 或 `pub(crate)`，或在子文件内显式使用 `super::`。
- [导入/类型解析遗漏] → 每迁移一批 module 运行 `cargo check --all-targets --all-features`，最后运行 clippy 与单元测试。

## Migration Plan

1. 创建 `backend/src/db/queries/` 目录与 `mod.rs`，先把公共 helper 与声明放入 `mod.rs`。
2. 按 module 逐个剪出到 `<domain>.rs`，保持函数体不变，修复导入。
3. 删除旧 `queries.rs`，运行格式、clippy、单元测试与受影响的集成套件。

## Open Questions

None.