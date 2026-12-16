# Spec Delta

## ADDED Requirements

### Requirement: delivery、leg 与 target 状态

系统 SHALL 以 delivery 表示逻辑消息，以 delivery leg 表示一个 provider/账号的一次投递尝试，以 delivery leg target 表示单个接收人的最终结果。delivery 状态 SHALL 支持 `pending`、`running`、`delivered`、`partial`、`failed`、`waiting_token`、`expired`、`cancelled`。

#### Scenario: 全部目标送达

- **WHEN** delivery 的所有必需 target 均进入 `delivered` 或 `delivered_unconfirmed`
- **THEN** delivery 标记为 `delivered`

#### Scenario: 部分目标失败

- **WHEN** delivery 至少一个 target 成功且至少一个失败或过期
- **THEN** delivery 标记为 `partial`

#### Scenario: 等待微信上下文

- **WHEN** delivery 的所有未完成 target 都在微信待补发窗口内
- **THEN** delivery 标记为 `waiting_token`

### Requirement: 主备只在失败接收人之间切换

`failover` delivery SHALL 先创建主 provider leg。主 leg 成功后，系统 SHALL NOT 为已成功接收人创建备用 leg；只有主 leg 失败且具有备用绑定的接收人 SHALL 进入备用 leg。QQ 群 SHALL NOT 参与主备。

#### Scenario: 主通道全部成功

- **WHEN** 主 leg 的所有接收人均成功
- **THEN** 备用 leg 标记为 `not_needed`，不发送备用消息

#### Scenario: 部分接收人失败

- **WHEN** 主 leg 只有部分接收人失败
- **THEN** 系统只把这些失败接收人放入备用 leg

#### Scenario: 失败接收人没有备用绑定

- **WHEN** 主 leg 失败的接收人没有另一平台绑定
- **THEN** 该 target 标记为失败，不创建无目标备用 leg

### Requirement: 并行双发

`parallel` delivery SHALL 同时创建两个 provider leg。共用接收人时两个 leg 使用同一逻辑接收人；分侧配置时各 leg 使用各自目标。任一 leg 失败 SHALL NOT 阻止另一 leg 执行。

#### Scenario: 两侧均成功

- **WHEN** QQ 与微信 leg 均成功
- **THEN** delivery 标记为 `delivered`

#### Scenario: 一侧失败

- **WHEN** 并行 delivery 只有一侧全部失败
- **THEN** delivery 标记为 `partial`，失败侧保留错误明细

#### Scenario: 两侧都失败

- **WHEN** 两个 leg 均失败且没有 target 进入微信待补发
- **THEN** delivery 标记为 `failed`

### Requirement: 手动重试失败目标

系统 SHALL 允许对 `partial`、`failed` 或 `expired` delivery 手动重试，且只重试失败或过期 target。手动重试 SHALL 创建新的 delivery，使用新的 `request_id`，记录 `retry_of_delivery_id`，不得复用原 delivery 的发送守卫。

#### Scenario: 重试部分失败 delivery

- **WHEN** 用户重试 `partial` delivery
- **THEN** 系统只为失败 target 创建新 delivery

#### Scenario: 重试已完成 delivery

- **WHEN** 用户对 `delivered` delivery 请求重试
- **THEN** 系统拒绝该操作

#### Scenario: 重试幂等

- **WHEN** 用户重复提交同一 retry 请求
- **THEN** 系统按请求幂等键阻止重复创建

### Requirement: 投递状态统计口径

业务统计 SHALL 以 delivery 为单位，完全成功率分母为 `delivered + partial + failed + expired`，分子为 `delivered`；`waiting_token` 与 `cancelled` SHALL NOT 进入分母。运维统计 SHALL 单独统计 provider leg/target 成功率、fallback 使用与成功数、skipped 数及 unconfirmed 数。Provider leg 成功率分母 SHALL 排除 `not_needed`，skipped 统计 SHALL 同时包含 `skipped` 与 `not_needed`。

#### Scenario: waiting_token 不计入失败

- **WHEN** 某窗口内存在 `waiting_token` delivery
- **THEN** 该 delivery 不进入完全成功率分母

#### Scenario: not_needed 不计入 provider leg 成功率分母

- **WHEN** 主 provider leg 已覆盖全部目标，备用 leg 标记为 `not_needed`
- **THEN** provider leg 成功率分母排除该备用 leg
- **AND** skipped 统计仍包含该备用 leg

#### Scenario: unconfirmed 单独统计

- **WHEN** 微信 target 为 `delivered_unconfirmed`
- **THEN** 业务层按送达计入分子，同时运维层单独增加 unconfirmed 计数

## MODIFIED Requirements

### Requirement: 队列按机器人分片命名

单分片时 SHALL 使用队列名 `push` 与 worker 名 `push-worker`；多分片时 SHALL 使用 `push-{shards}-{shard}` 与 `push-worker-{shards}-{shard}`。分片 SHALL 由投递账号的稳定 provider 身份计算：QQ 使用 `bot_host + bot_appid`，微信使用机器人标识；分片数不超过 64，同一投递账号只由一个 worker 分片消费。

#### Scenario: 单分片

- **WHEN** `WORKER_SHARDS=1`
- **THEN** 所有任务进入队列 `push`，分片恒为 0

#### Scenario: 同一机器人稳定落片

- **WHEN** 同一 QQ `bot_host + bot_appid` 的多个 leg 入队
- **THEN** 它们被映射到同一个分片

#### Scenario: 同一微信账号稳定落片

- **WHEN** 同一微信机器人标识的多个 leg 入队
- **THEN** 它们被映射到同一个分片

### Requirement: worker 以租约回收崩溃残留

系统 SHALL 在启动时创建 apalis 表并激活拓扑；失败即拒绝启动。worker 租约 SHALL 为 3 个 apalis 心跳间隔（默认 90 秒）。存在有效心跳或较新的 `started_at` 时 SHALL 拒绝启动；回收时 SHALL 把该 worker 的 `Running`/`Queued` 任务退回 `Pending`。优雅停止 SHALL 回拨 `last_seen` 并清空 `started_at`。`all` 与 `worker` 进程在确认 worker 正常结束或关停预算中止后 SHALL 再执行一次幂等兜底释放；worker 异常退出 SHALL NOT 释放租约。

#### Scenario: 同一 worker 名重复启动

- **WHEN** 旧实例租约仍有效
- **THEN** 新实例启动失败，避免两个进程消费同一分片

#### Scenario: 崩溃后接管

- **WHEN** 旧实例租约过期
- **THEN** 新实例回收其任务并继续消费

#### Scenario: 优雅停止

- **WHEN** worker 收到停止信号并完成收尾
- **THEN** 系统释放租约，下个实例无需等待租约过期

#### Scenario: 关停兜底释放

- **WHEN** 分片内租约释放因心跳写入竞争未命中
- **THEN** 进程确认 worker 结束后执行幂等兜底释放，下个实例可立即接管

#### Scenario: 异常退出保留租约

- **WHEN** worker 因执行异常或 panic 退出
- **THEN** 系统保留租约保护，新实例等待租约过期后才能接管

### Requirement: 任务超时与重试

每个 leg 任务尝试 SHALL 最多 180 秒；可重试失败后 SHALL 额外重试 2 次，固定间隔 5 秒。重试 SHALL 只处理未成功的 target，并跳过已有发送守卫的目标。微信长轮询 SHALL 使用独立超时，不占用推送任务 180 秒预算。

#### Scenario: 可重试失败

- **WHEN** 任一未完成 target 返回可重试错误
- **THEN** 该 leg 按 5 秒间隔重试

#### Scenario: 仅不可重试失败

- **WHEN** 所有失败 target 都是不可重试错误
- **THEN** 该 leg 结束，不再重试

#### Scenario: 部分 target 已成功

- **WHEN** leg 因部分 target 失败而重试
- **THEN** 已有成功守卫的 target 不再发送

#### Scenario: 单次尝试超时

- **WHEN** 一次 leg 任务尝试超过 180 秒
- **THEN** 该次尝试被取消并进入重试流程

### Requirement: 目标级发送守卫跳过已成功目标

系统 SHALL 为每个成功 target 写入 `sent_guards`，键包含 delivery、leg 与 target 标识，TTL 900 秒。leg 重试时 SHALL 跳过守卫存在的 target；守卫读取失败或已过期 SHALL 按未发送处理。worker SHALL 每 300 秒清理过期守卫。

#### Scenario: 任务重试

- **WHEN** leg 因部分目标失败而重试
- **THEN** 上一轮成功的目标被守卫跳过，只重试未成功目标

#### Scenario: 守卫读取失败

- **WHEN** 查询 `sent_guards` 失败
- **THEN** 系统按未发送处理，允许重发以避免丢消息

#### Scenario: 手动重试

- **WHEN** 用户为失败目标创建 retry delivery
- **THEN** 新 delivery 不读取原 delivery 的成功守卫

### Requirement: 发送前回查机器人、通道与归属

系统 SHALL 在发送前回查投递账号存在、启用且归属一致，通道存在、启用且属于该账号所有者，以及快照中的接收人和绑定仍可用。阻断 SHALL 逐 target 记录状态且不请求 provider；账号凭据解密失败或数据库查询失败 SHALL NOT 写成功日志。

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
- **THEN** leg 按可重试失败处理，不写成功日志

### Requirement: 逐目标写推送日志

系统 SHALL 在执行过程中更新每个 target 的状态、错误分类、耗时与请求标识，并保留兼容的 `push_logs` 记录。日志 SHALL 绑定 delivery account、channel、hook_type、push_source、来源消息类型与去标识化 target 标识；内容预览取消息文本前 200 字符，`content_len` 为完整字符数。日志写入失败 SHALL 只记错误，不改变投递结果。

#### Scenario: 发送成功

- **WHEN** 某个 target 发送成功
- **THEN** 系统更新 target 为 `delivered` 或 `delivered_unconfirmed` 并记录耗时

#### Scenario: 发送失败

- **WHEN** 某个 target 发送失败
- **THEN** 系统记录错误分类与平台错误信息

#### Scenario: 日志写入失败

- **WHEN** target 状态或兼容日志写入失败
- **THEN** 系统记录错误日志，但 provider 投递结果保持不变

### Requirement: worker 定时维护

worker SHALL 每 300 秒清理过期 `sent_guards`，每 60 秒清理过期排队任务，每 3600 秒 vacuum 终态任务，并按保留策略清理 delivery 明细、通知、微信待补发记录和过期登录/绑定会话。仅 `worker` 拆分模式 SHALL 每 60 秒重载运行期设置并重建限流器；`all`/`web` 模式 SHALL 不周期重载。

#### Scenario: 守卫清理

- **WHEN** `sent_guards` 行超过 TTL
- **THEN** worker 在下一轮清理中删除

#### Scenario: 清理过期绑定会话

- **WHEN** 登录或绑定会话已过期超过 24 小时
- **THEN** worker 删除该会话

#### Scenario: 拆分模式设置重载

- **WHEN** `APP_MODE=worker` 且运行期设置被其他进程修改
- **THEN** 本进程最多 60 秒后采用新设置

#### Scenario: all 模式设置更新

- **WHEN** `APP_MODE=all` 且管理端 PATCH 设置
- **THEN** 共享状态立即更新，worker 不做周期覆盖
