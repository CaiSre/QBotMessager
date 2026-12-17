# Proposal

## Why

`services/delivery/dispatch.rs`（`dispatch_ready_legs` / `ReadyLeg` / `DispatchOutcome`）、`services/wechat/token_store.rs` 的 `WechatTokenStore` 与 `services/push.rs` 的 `wechat_receipt_outcome` 在生产路径没有任何调用方，只被自身或测试引用，形成与真实派发、存储和发送路径并行的浅 implementation。与此同时，投递数据去标识化必须由删除投递账号与接收人的真实路径调用，而不能只由测试直接调用 `deidentify_*`。

## What Changes

- 删除 `backend/src/services/delivery/dispatch.rs` 及 `services/delivery/mod.rs` 中对 `dispatch_ready_legs`、`ReadyLeg`、`DispatchOutcome`、`DispatchReport` 的导出；生产补派继续使用 `queue_ops::dispatch_leg` / `redispatch_ready_legs`。
- 删除 `backend/src/services/wechat/token_store.rs` 及 `services/wechat/mod.rs` 中的 `token_store` module 与 `WechatTokenStore`、`TOKEN_CLEAR_BATCH_SIZE` 导出；测试改用生产使用的 `queries::recipient_bindings` 与 retention 清理接口。
- 删除 `backend/src/services/push.rs` 的 `wechat_receipt_outcome`，保留生产使用的 `wechat_send_outcome`、`wechat_notice_outcome`。
- 确认删除投递账号与逻辑接收人的生产路径在同一事务内先调用 `deidentify_account_history` / `deidentify_recipient_history` 再删除记录，并补充通过删除路径验证历史 target / label 去标识化的回归测试；不改变既有数据保留与响应行为。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。去标识化与删除行为已经由 `data-retention` 与 `bot-channel-admin` 规格定义，本变更只清理无调用方的实现并补齐验证。

## Impact

- 后端：`backend/src/services/delivery/mod.rs`、`backend/src/services/delivery/dispatch.rs`、`backend/src/services/delivery/identity.rs`（验证删除路径）、`backend/src/services/wechat/mod.rs`、`backend/src/services/wechat/token_store.rs`、`backend/src/services/push.rs`。
- 测试：`backend/tests/delivery_it.rs`、`backend/tests/wechat_it.rs` 与相关单元测试。