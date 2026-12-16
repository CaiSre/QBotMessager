# Spec Delta

## MODIFIED Requirements

### Requirement: QQ 目标来源与模式约束

QQ leg 的目标 SHALL 完全来自 delivery 创建时的通道快照，不得读取请求体目标或机器人默认目标。QQ 群 target SHALL 只允许出现在 `single` 通道；`failover` 通道中的 QQ 群 SHALL 在保存时被拒绝。系统 SHALL NOT 接受新的 `parallel` 配置。

#### Scenario: 单通道 QQ 群

- **WHEN** `single` 通道配置 QQ 群目标
- **THEN** 系统按现有群消息路径发送

#### Scenario: 主备 QQ 群

- **WHEN** 用户尝试把 QQ 群加入 `failover` 通道
- **THEN** 系统拒绝保存

#### Scenario: 并行 QQ 群

- **WHEN** 用户尝试在新通道或通道更新中使用 `parallel` 的 QQ 目标
- **THEN** 系统拒绝保存，不创建并行 QQ leg

## ADDED Requirements

### Requirement: QQ 上下文过期转投提醒格式

被微信 `context_expired` 主备转投规则命中的 QQ target，系统 SHALL 在每条消息中按 `msg_type` 追加一次提醒，不改变消息类型。纯文本与 Markdown SHALL 使用不同格式，并遵守对应 2000/4000 字符上限；重试 SHALL 从原正文重新构造 payload，避免重复叠加。

#### Scenario: Markdown 追加引用加粗提醒

- **WHEN** 命中的 QQ 转投消息为 Markdown（`msg_type=2`）
- **THEN** 系统在 Markdown 末尾追加 `\n\n> **微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。**`，且 `content` 保持空串

#### Scenario: 纯文本追加星号提醒

- **WHEN** 命中的 QQ 转投消息为纯文本（`msg_type=0`）
- **THEN** 系统在正文末尾追加 `\n\n*微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。`

#### Scenario: 按 target 追加

- **WHEN** 同一 QQ leg 中只有部分 target 命中微信上下文过期转投规则
- **THEN** 只有命中的 target 追加提醒，其他 target 保持原 payload

#### Scenario: 遵守长度预算

- **WHEN** 原正文与提醒合计超过 QQ 对应消息类型的长度上限
- **THEN** 系统先截断原正文并保留完整提醒，使最终正文不超过 2000 或 4000 字符

#### Scenario: 重试幂等

- **WHEN** 命中的 QQ target 因可重试错误重发
- **THEN** 系统从原始逻辑正文重新构造 payload，最终提醒只出现一次
