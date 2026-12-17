# Spec Delta

## MODIFIED Requirements

### Requirement: 以幂等键去重入队

系统 SHALL 使用 `leg_dedupe_key(delivery_id, leg_id) = SHA-256("push:delivery:{delivery_id}:leg:{leg_id}")` 的前 36 位十六进制作为 leg 任务 `idempotency_key`。入队前 SHALL 删除同键的 `Failed`/`Killed` 行以允许重新派发；`Done` 行保留到每小时 vacuum。唯一键冲突 SHALL 视为任务已在队列并返回 `Ok(false)`。同一 delivery 的多个 leg SHALL 使用不同幂等键，互不覆盖。

#### Scenario: 重投已失败任务

- **WHEN** 同一 leg 幂等键存在 `Failed` 或 `Killed` 行
- **THEN** 系统删除旧行并允许重新入队

#### Scenario: 重投已完成任务

- **WHEN** 同一 leg 幂等键存在 `Done` 行且尚未被 vacuum
- **THEN** 系统返回已存在，不新增任务

#### Scenario: 并发重复入队

- **WHEN** 两个请求同时写入同一 leg 幂等键
- **THEN** 唯一键只允许一个成功，另一个按重复处理

#### Scenario: 同一 delivery 多 leg

- **WHEN** 同一 delivery 的不同 leg 入队
- **THEN** 各 leg 幂等键不同，均独立入队

### Requirement: 执行前再次检查任务年龄

系统 SHALL 在执行任务前再次检查入队时间；超过 900 秒 SHALL 把每个未完成 target 标记为 `expired`，`error_code='expired'`、`error_message='任务已过期'`，写入完成与更新时间，且不增加尝试次数、不重试。缺少 `enqueued_at` 的旧任务按 0 处理并进入过期分支。`job_version != 1` 的任务 SHALL 返回错误并拒绝执行，不得静默返回 `Ok(())`；启动时仍拒绝存在旧 `PushJob` 活跃任务。

#### Scenario: 执行时已过期

- **WHEN** 任务从入队到开始执行超过 900 秒
- **THEN** 系统逐目标标记 `expired` 与 `任务已过期`，不增加 attempts 并结束任务

#### Scenario: 旧格式任务

- **WHEN** 队列行没有 `enqueued_at`
- **THEN** 系统按 0 处理并进入过期分支

#### Scenario: 任务版本不兼容

- **WHEN** worker 收到 `job_version != 1` 的任务
- **THEN** 系统返回任务版本不兼容错误，不静默确认成功

### Requirement: 手动重试失败目标

系统 SHALL 允许对 `partial`、`failed` 或 `expired` delivery 手动重试，且只重试失败或过期 target。手动重试 SHALL 创建新的 delivery，使用新的 `request_id`，记录 `retry_of_delivery_id`，不得复用原 delivery 的发送守卫。创建成功后 SHALL 立即通过 `dispatch_leg` 为新 leg 入队；首次入队失败 SHALL 仅记录告警，等待 worker 维护补派（`dispatch_state='ready'`/`failed`），不得使重试创建接口失败。

#### Scenario: 重试部分失败 delivery

- **WHEN** 用户重试 `partial` delivery
- **THEN** 系统只为失败 target 创建新 delivery，并立即派发新 leg 任务

#### Scenario: 重试已完成 delivery

- **WHEN** 用户对 `delivered` delivery 请求重试
- **THEN** 系统拒绝该操作

#### Scenario: 重试幂等

- **WHEN** 用户重复提交同一 retry 请求
- **THEN** 系统按请求幂等键阻止重复创建

#### Scenario: 重试后立即入队

- **WHEN** 手动重试成功创建新 leg 且队列可用
- **THEN** 新 leg 任务在接口返回前已写入队列

#### Scenario: 首次入队失败

- **WHEN** 手动重试创建成功后入队暂时失败
- **THEN** 系统记录告警并保留 leg 供维护任务补派，重试创建仍返回成功

### Requirement: 投递状态统计口径

业务统计 SHALL 以 delivery 为单位：完全成功率分母为 `delivered + partial + failed + expired`，分子为 `delivered`，`waiting_token` 与 `cancelled` 不进入分母；顶层兼容字段 `today.total`、`today.success` 与 `success_rate` SHALL 与今日业务 delivery 口径一致，不得继续使用旧 target 口径。运维统计 `operations` SHALL 单独统计 leg/target 成功率、fallback、skipped 与 unconfirmed 指标，字段与分母规则见场景。

#### Scenario: waiting_token 不计入失败

- **WHEN** 某窗口内存在 `waiting_token` delivery
- **THEN** 该 delivery 不进入完全成功率分母

#### Scenario: 顶层成功率与业务口径一致

- **WHEN** 查询统计接口
- **THEN** `today.total`、`today.success` 与 `success_rate` 等于今日 business delivery 口径的统计值

#### Scenario: not_needed 不计入 provider leg 成功率分母

- **WHEN** 主 provider leg 已覆盖全部目标，备用 leg 标记为 `not_needed`
- **THEN** provider leg 成功率分母排除该备用 leg
- **AND** skipped 统计仍包含该备用 leg

#### Scenario: 显式运维比率与 fallback 成功数

- **WHEN** 查询包含 leg、target 与 fallback leg 的窗口统计
- **THEN** 响应包含 `legs_success_rate`、`targets_success_rate`、`fallback_count` 与 `fallback_succeeded`，且数值按各自分子分母计算

#### Scenario: unconfirmed 单独统计

- **WHEN** 微信 target 为 `delivered_unconfirmed`
- **THEN** 业务层按送达计入分子，同时运维层单独增加 unconfirmed 计数
