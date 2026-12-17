# Tasks

## 1. 建立 queries 目录 module

- [x] 1.1 将 `backend/src/db/queries.rs` 迁移为 `backend/src/db/queries/mod.rs`，保留 `normalize_pagination`、`MAX_PAGE`、`like_contains` 等公共 helper 与顶层导入。
- [x] 1.2 为每个内联 `pub mod` 创建 `backend/src/db/queries/<domain>.rs`，函数与 SQL 逐字迁移，调整为显式 `use super::...` 导入。

## 2. 清理与验证

- [x] 2.1 删除旧 `backend/src/db/queries.rs`，确认 `crate::db::queries::<domain>` 路径与 `backend/src/db/mod.rs` 引用无需改动。
- [x] 2.2 处理跨 module helper 的可见性（`pub(super)` / `pub(crate)`）与领域测试归属，确保无未使用导入告警。
- [x] 2.3 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- [ ] 2.4 运行受影响的集成套件（`admin_it`、`delivery_it`、`webhook_it`）确认查询行为不变。