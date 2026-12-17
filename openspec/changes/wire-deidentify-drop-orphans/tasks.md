# Tasks

## 1. 删除 orphan implementation

- [x] 1.1 删除 `backend/src/services/delivery/dispatch.rs`，从 `backend/src/services/delivery/mod.rs` 移除 `pub mod dispatch` 与 `dispatch_ready_legs` / `ReadyLeg` / `DispatchOutcome` / `DispatchReport` 导出。
- [x] 1.2 删除 `backend/src/services/wechat/token_store.rs`，从 `backend/src/services/wechat/mod.rs` 移除 `token_store` module、`WechatTokenStore` 与 `TOKEN_CLEAR_BATCH_SIZE` 导出与文档条目。
- [x] 1.3 删除 `backend/src/services/push.rs` 的 `wechat_receipt_outcome` 及其专用测试，保留生产映射函数。

## 2. 测试迁移与去标识化回归

- [x] 2.1 更新 `backend/tests/wechat_it.rs` 的 helper，使其直接使用 `queries::recipient_bindings` 与 retention 清理路径验证 stale/超期清空。
- [x] 2.2 在 `backend/tests/delivery_it.rs` 增加通过 `identity::delete_account` 与 `identity::delete_recipient` 删除后检查历史 target 去标识化、状态与时间线保持可读的回归测试。
- [x] 2.3 检查 `backend/src` 与 `backend/tests` 不再引用被删除的符号与 module，并修正相关模块头注释。

## 3. 验证

- [x] 3.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- [ ] 3.2 运行 `delivery_it` 与 `wechat_it` 集成套件。