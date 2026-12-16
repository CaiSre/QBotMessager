# Spec Delta

## ADDED Requirements

### Requirement: QQ 目标来源与模式约束

QQ leg 的目标 SHALL 完全来自 delivery 创建时的通道快照，不得读取请求体目标或机器人默认目标。QQ 群 target SHALL 只允许出现在 `single` 或 `parallel` 通道；`failover` 通道中的 QQ 群 SHALL 在保存时被拒绝。

#### Scenario: 单通道 QQ 群

- **WHEN** `single` 通道配置 QQ 群目标
- **THEN** 系统按现有群消息路径发送

#### Scenario: 并行 QQ 群

- **WHEN** `parallel` 通道的 QQ 侧配置群目标
- **THEN** 系统创建包含该群目标的 QQ leg，并与微信 leg 并行执行

#### Scenario: 主备 QQ 群

- **WHEN** 用户尝试把 QQ 群加入 `failover` 通道
- **THEN** 系统拒绝保存

### Requirement: QQ leg 结果映射

QQ provider 返回成功或平台去重码时，系统 SHALL 把对应 target 标记为 `delivered`；不可重试错误标记为 `failed`；可重试错误 SHALL 保留在该 leg 中等待重试。不同 target 的结果 SHALL 独立记录，不得因一个 target 成功而掩盖另一个 target 的失败。

#### Scenario: 部分 target 成功

- **WHEN** QQ leg 中一个 target 成功、另一个 target 返回不可重试错误
- **THEN** 系统分别记录 `delivered` 与 `failed`

#### Scenario: 平台去重码

- **WHEN** QQ 返回 `40054005`
- **THEN** 系统把该 target 标记为 `delivered`

#### Scenario: 可重试错误

- **WHEN** QQ 返回 5xx 或 `40034100`
- **THEN** 系统保留未完成 target 并按现有退避策略重试

## MODIFIED Requirements

### Requirement: 目标模型与发送路径

系统 SHALL 支持群与用户两类 QQ 目标；两者同时存在于同一 QQ leg 时群优先。群消息 SHALL 发往 `/v2/groups/{group_openid}/messages`，用户消息 SHALL 发往 `/v2/users/{openid}/messages`。目标 SHALL 在 `trim` 后非空、字符数不超过 128，且仅包含 ASCII 字母、数字、下划线与连字符。

#### Scenario: 群与用户同时存在

- **WHEN** 同一 QQ leg 的目标同时包含群与用户
- **THEN** 系统只发送到群路径

#### Scenario: 非法目标

- **WHEN** 通道保存快照中的目标包含空格、斜杠或其他非允许字符
- **THEN** 系统拒绝该 target 并记录配置错误

#### Scenario: 快照只有用户目标

- **WHEN** QQ leg 只包含用户 `openid`
- **THEN** 系统逐个发送到用户消息路径

### Requirement: 机器人账号级频控

系统 SHALL 按 QQ 投递账号的 `app:{host}:{appid}` 独立限流，同时执行 1 秒 QPS 滑动窗口、60 秒 QPM 滑动窗口与最小发送间隔。默认 QPS 5、QPM 30、最小间隔 0.21 秒；QPS/QPM 最小 1，最小间隔非负。每次实际请求（含重试）前 SHALL 在获取令牌之后申请许可。更新参数 SHALL 保留已有窗口，避免瞬时放行双倍配额。

#### Scenario: QPS 达到上限

- **WHEN** 同一 QQ 投递账号在 1 秒内达到 QPS 上限
- **THEN** 下一次发送等待窗口释放

#### Scenario: 更新频控参数

- **WHEN** 管理员修改 QPS/QPM/最小间隔
- **THEN** 新参数立即生效，但已记录的窗口继续参与限制

#### Scenario: 两个账号互不影响

- **WHEN** 两个 QQ 投递账号同时发送
- **THEN** 它们使用各自的限流窗口

### Requirement: 推送日志字段

每个 QQ target 完成后 SHALL 更新 `delivery_leg_targets`，并保留 owner、delivery account、channel、hook_type、push_source、来源消息类型、去标识化 target、QQ 消息类型、内容预览、内容长度、状态、错误码、错误信息、耗时、request ID 与创建时间。状态至少 SHALL 区分 `delivered` 与 `failed`；上下文失效时对应外键 SHALL 置空。

#### Scenario: 成功日志

- **WHEN** QQ target 发送成功
- **THEN** target 状态为 `delivered`，错误字段为空

#### Scenario: 上下文失效

- **WHEN** 投递账号或通道已不存在
- **THEN** 对应外键置空，记录阻断错误码并保留 delivery 关联
