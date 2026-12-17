# Spec Delta

## MODIFIED Requirements

### Requirement: 执行前再次检查任务年龄

系统 SHALL 在执行任务前再次检查入队时间；超过 900 秒 SHALL 把每个未完成 target 标记为 `failed`，`error_code=expired`、`error_message=任务已过期`，且不重试。缺少 `enqueued_at` 的旧任务按 0 处理并进入过期分支。

#### Scenario: 执行时已过期

- **WHEN** 任务从入队到开始执行超过 900 秒
- **THEN** 系统逐目标标记过期失败并结束任务

#### Scenario: 旧格式任务

- **WHEN** 队列行没有 `enqueued_at`
- **THEN** 系统按已过期处理

### Requirement: 发送前回查机器人、通道与归属

系统 SHALL 在发送前回查投递账号存在、启用且归属一致，通道存在、启用且属于该账号所有者，以及快照中的接收人和绑定仍可用。阻断 SHALL 逐 target 记录状态且不请求 provider；账号凭据解密失败或数据库查询失败 SHALL NOT 把 target 标记为成功。

#### Scenario: 通道已删除

- **WHEN** leg 执行前通道已被删除
- **THEN** 系统把 target 标记为 `channel_missing`，不请求 provider

#### Scenario: 机器人已停用

- **WHEN** leg 执行前 QQ 投递账号已停用
- **THEN** 系统把 target 标记为 `account_disabled`，不请求 provider

#### Scenario: 接收人已停用

- **WHEN** leg 执行前接收人或绑定已停用
- **THEN** 系统跳过该 target 并记录可解释状态

#### Scenario: 上下文查询失败

- **WHEN** 查询账号、通道或绑定上下文时数据库异常
- **THEN** leg 按可重试失败处理，不把 target 标记为成功

## REMOVED Requirements

### Requirement: 密钥与上下文查询失败的日志边界

**Reason**: 兼容 `push_logs` 表已删除，不再存在独立的日志写入边界。

**Migration**: 由「逐目标更新投递结果」约束 target 结果记录；密钥解密失败返回不可重试错误且不把 target 标记为成功，上下文查询数据库失败返回可重试错误且不把 target 标记为成功。

### Requirement: 逐目标写推送日志

**Reason**: `push_logs` 兼容投影已移除，投递结果统一记录在 `delivery_leg_targets`。

**Migration**: 读取逐 target 结果改用 `delivery_leg_targets` 及所属 delivery/leg；统计从 delivery 聚合得出。

## ADDED Requirements

### Requirement: 密钥与上下文查询失败的结果边界

机器人密钥解密失败 SHALL 返回不可重试错误且不把 target 标记为成功；发送前上下文查询数据库失败 SHALL 返回可重试错误且不把 target 标记为成功。

#### Scenario: 密钥解密失败

- **WHEN** 机器人 AppSecret 无法解密
- **THEN** 任务失败且不重试，target 保持非成功状态

#### Scenario: 上下文查询失败

- **WHEN** 查询机器人或通道时数据库异常
- **THEN** 任务按可重试失败处理，target 保持非成功状态

### Requirement: 逐目标更新投递结果

系统 SHALL 在执行过程中更新每个 target 的状态、错误分类、耗时与请求标识，不写入兼容日志表。target 的归属、通道、来源消息类型与去标识化标签由所属 delivery、leg 与 target 行保留。结果写入失败 SHALL 只记错误，不改变 provider 投递结果。

#### Scenario: 发送成功

- **WHEN** 某个 target 发送成功
- **THEN** 系统更新 target 为 `delivered` 或 `delivered_unconfirmed` 并记录耗时

#### Scenario: 发送失败

- **WHEN** 某个 target 发送失败
- **THEN** 系统记录错误分类与平台错误信息

#### Scenario: 结果写入失败

- **WHEN** target 状态写入失败
- **THEN** 系统记录错误日志，但 provider 投递结果保持不变
