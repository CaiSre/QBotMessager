# Proposal

## Why

`backend/src/db/queries.rs` 约 5700 行，容纳 24 个以 `pub mod` 内联声明的领域查询模块与公共分页 helper。所有领域共用同一个大文件，review、搜索与局部修改成本高，查询规则与对应测试难以就近演进。

## What Changes

- 将 `backend/src/db/queries.rs` 改为 `backend/src/db/queries/mod.rs` 目录 module，把每个内联 `pub mod <domain> { ... }` 移入独立文件 `backend/src/db/queries/<domain>.rs`，`mod.rs` 保留 `pub mod` 声明、公共类型/helper（`normalize_pagination`、`MAX_PAGE` 等）与原有测试。
- 保持所有 `crate::db::queries::<domain>::...` 调用路径、函数签名与 SQL 行为不变。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。纯模块布局重构，不改变查询语义或外部行为。

## Impact

- 后端：`backend/src/db/queries.rs` 替换为 `backend/src/db/queries/` 目录及领域文件；`backend/src/db/mod.rs` 路径不变。