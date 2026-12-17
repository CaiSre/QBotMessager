# Spec Delta

## REMOVED Requirements

### Requirement: 推送日志字段

**Reason**: `push_logs` 兼容投影已移除，QQ target 结果统一记录在 `delivery_leg_targets`。

**Migration**: 改用「投递结果字段」约束；读取结果数据查询 `delivery_leg_targets` 及所属 delivery/leg。

## ADDED Requirements

### Requirement: 投递结果字段

每个 QQ target 完成后 SHALL 更新 `delivery_leg_targets`，记录状态、错误码、错误信息、耗时、provider 请求标识、发送时间、完成时间与尝试次数；所属 owner、投递账号、通道、hook_type、push_source、来源消息类型与去标识化 target 由 delivery、leg 与 target 行关联保留，不另写兼容日志。状态至少 SHALL 区分 `delivered` 与 `failed`；上下文失效时对应外键 SHALL 置空。

#### Scenario: 成功结果

- **WHEN** QQ target 发送成功
- **THEN** target 状态为 `delivered`，错误字段为空

#### Scenario: 上下文失效

- **WHEN** 投递账号或通道已不存在
- **THEN** 对应外键置空，记录阻断错误码并保留 delivery 关联