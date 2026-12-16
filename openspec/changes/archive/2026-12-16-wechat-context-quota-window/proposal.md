# Proposal

## Why

微信 iLink 的 `context_token` 不是单纯的 24 小时过期凭据。上游实现与生产观测都表明，它同时受“入站后 24 小时会话窗口”和“每个 token 约有限的主动发送额度”约束；当前按单一估算 TTL 建模，会在额度先耗尽时误判为提前过期。

## What Changes

- 把微信上下文可用性建模为两个独立条件：入站后的 24 小时窗口，以及单个 token 的出站额度。
- 按绑定记录每个 token 版本的成功出站次数；有待补发消息时只补发消息，无待补发消息时才发送恢复确认，收到新入站 token 后重置额度。
- 在第 9 条成功出站消息末尾提醒用户回复机器人；`ret=-2` 后不再尝试用微信提醒。
- 保持 `ret=-2` 分类为 `context_expired`，继续按待补发策略处理，不盲目重试。

## Capabilities

### New Capabilities

- 无

### Modified Capabilities

- `wechat-ilink-delivery`: 把 `context_token` 生命周期从单一估算 TTL 调整为“24 小时窗口 + 每 token 出站额度”的复合模型。

## Impact

- 影响微信 iLink 的上下文捕获、发送计数、临近失效提醒、`ret=-2` 分类与待补发流程。
- 可能涉及数据库字段或表结构调整，用于持久化每个 token 版本的成功出站次数。
- 需要覆盖 token 刷新、额度重置、额度耗尽、窗口到期、待补发与提醒去重等场景。
