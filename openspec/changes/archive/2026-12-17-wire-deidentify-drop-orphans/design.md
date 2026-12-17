# Design

## Context

当前删除投递账号与接收人已收敛到 `services/delivery/identity.rs` 的 `delete_account` / `delete_recipient`，它们在事务中调用 `deidentify::deidentify_*` 后再删除行。但仓库仍保留三处无生产调用方的实现：

- `services/delivery/dispatch.rs`：生产补派函数位于 `queue_ops::dispatch_leg` 与 `queue_ops::redispatch_ready_legs`，`dispatch_ready_legs` 只被自身单元测试使用。
- `services/wechat/token_store.rs`：仅 `tests/wechat_it.rs` 使用；生产在登录会话与 retention 路径直接调用 `queries::recipient_bindings` 与 SQL 清理。
- `services/push.rs::wechat_receipt_outcome`：仅 `push.rs` 单元测试使用；生产通过 `wechat_send_outcome` 与 `wechat_notice_outcome` 映射结果。

## Goals / Non-Goals

**Goals:**

- 删除三处 orphan implementation 与导出，测试打在生产 interface 上。
- 通过真实删除路径验证去标识化，而不是只测试 helper。

**Non-Goals:**

- 不改动 `push_logs` 兼容投影（由 `drop-push-logs-projection` 负责）。
- 不改变删除接口的状态码、审计事件或响应。
- 不新增测试专用 helper 替代被删除的 module。

## Decisions

1. **删除 `dispatch.rs` 而非保留导出**：`queue_ops` 已承担去重、派发与补派，继续保留另一套 `DispatchOutcome` 类型只会制造重复语义。
2. **`WechatTokenStore` 的测试改为调用生产查询**：`wechat_it.rs` 中的 stale 标记直接调用 `queries::recipient_bindings::mark_context_stale_for_account`；超期清空直接调用 retention 的 `clear_stale_context_tokens`（在 `services/retention.rs` 中提升为可调用函数或通过 `cleanup_once` 验证），不再保留测试专用 wrapper。
3. **`wechat_receipt_outcome` 删除**：生产入口 `wechat_send_outcome` 已覆盖相同映射；单元测试改为验证生产结果映射函数，不保留重复函数。
4. **去标识化回归测试打真实删除**：在 `delivery_it.rs` 通过 `identity::delete_account` / `delete_recipient` 删除后检查历史 `delivery_leg_targets` 的 `platform_target`、`target_label`、`error_message` 与 `delivery` 可读性，锁定 `data-retention` 规格要求。

## Risks / Trade-offs

- [其他代码或测试引用被删除的导出] → 删除后运行 `cargo check --all-targets --all-features`，清理全部引用。
- [retention 清理函数暴露范围调整] → 只把现有清理 helper 提升为可测试调用，不改变清理判据和批次大小。

## Migration Plan

1. 删除三处 orphan module 与导出，更新 `services/delivery/mod.rs`、`services/wechat/mod.rs` 的模块文档。
2. 迁移受影响测试到生产查询/派发 interface，补充真实删除路径的去标识化回归。
3. 运行后端格式、clippy、单元测试与 `delivery_it` / `wechat_it`。

## Open Questions

None.