# push-queue Specification

<!-- 基线证据：backend/src/services/queue.rs、backend/src/worker.rs、backend/src/services/push.rs、backend/src/state.rs、backend/tests/webhook_it.rs、backend/tests/retention_it.rs（HEAD 7930841） -->

## Purpose

把 Webhook 解析出的推送任务可靠地写入 MySQL 队列，按机器人分片消费，并通过超时、重试、目标级幂等与租约回收保证单个机器人只由一个 worker 分片发送。

## Requirements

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

### Requirement: 入队执行全局与单用户背压

系统 SHALL 在入队前串行执行「清理过期排队任务、统计积压、写入任务」。全局积压只统计各分片 `Pending` 任务，单用户积压按 `job.owner_user_id` 统计。默认全局上限为 200、单用户上限为 20；超限 SHALL 分别返回 `Full` 或 `OwnerFull`。

#### Scenario: 全局队列满

- **WHEN** 所有分片的 `Pending` 任务总数达到 `PUSH_QUEUE_MAX`
- **THEN** 入队返回 `Full`，由插件决定 503 或同步降级

#### Scenario: 单用户配额满

- **WHEN** 某用户的任务数达到 `PUSH_QUEUE_MAX_PER_USER`
- **THEN** 该用户的新任务返回 `OwnerFull`，其他用户不受影响

### Requirement: 入队前清理过期排队任务

系统 SHALL 在每次入队前删除入队超过 900 秒仍未开始的 `Pending`/`Queued` 任务，并在 worker 启动与每 60 秒重复清理。

#### Scenario: 排队超时

- **WHEN** 任务入队超过 900 秒仍未执行
- **THEN** 系统删除该任务，不再等待执行

### Requirement: 以幂等键去重入队

系统 SHALL 使用 `SHA-256("push:{hook_type}:{channel_id}:{delivery_id 或 request_id}")` 的前 36 位十六进制作为 `idempotency_key`。入队前 SHALL 删除同键的 `Failed`/`Killed` 行以允许提供方重投；`Done` 行保留到每小时 vacuum。唯一键冲突 SHALL 视为任务已在队列并返回 `Ok(false)`。

#### Scenario: 重投已失败任务

- **WHEN** 同一幂等键存在 `Failed` 或 `Killed` 行
- **THEN** 系统删除旧行并允许重新入队

#### Scenario: 重投已完成任务

- **WHEN** 同一幂等键存在 `Done` 行且尚未被 vacuum
- **THEN** 系统返回已存在，不新增任务

#### Scenario: 并发重复入队

- **WHEN** 两个请求同时写入同一幂等键
- **THEN** 唯一键只允许一个成功，另一个按重复处理

### Requirement: 入队校验队列拓扑

系统 SHALL 在入队时锁定 `push_topology` 单行并校验分片数与 generation；拓扑不一致 SHALL 返回 `TopologyChanged` 且不写入任务。成功入队后 SHALL 广播唤醒信号。

#### Scenario: 拓扑已变化

- **WHEN** 数据库记录的分片数与当前进程配置不一致
- **THEN** 系统拒绝入队，避免任务落到无人消费的分片

#### Scenario: 成功入队

- **WHEN** 拓扑校验通过且任务写入成功
- **THEN** 系统广播唤醒 worker

### Requirement: 执行前再次检查任务年龄

系统 SHALL 在执行任务前再次检查入队时间；超过 900 秒 SHALL 为每个目标写 `failed` 日志，`error_code=expired`、`error_message=任务已过期`，且不重试。缺少 `enqueued_at` 的旧任务按 0 处理并进入过期分支。

#### Scenario: 执行时已过期

- **WHEN** 任务从入队到开始执行超过 900 秒
- **THEN** 系统逐目标写过期失败日志并结束任务

#### Scenario: 旧格式任务

- **WHEN** 队列行没有 `enqueued_at`
- **THEN** 系统按已过期处理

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

### Requirement: 同步回退使用投递级占位

同步回退 SHALL 使用 `delivery:{sha256(channel_id:delivery_id)}` 作为投递级守卫，TTL 300 秒；通过 `INSERT IGNORE` 抢占，失败时释放只删除本次创建的行。部分失败后重投可能再次推送上一轮已成功目标，因为同步回退的 `request_id` 每请求新生成。

#### Scenario: 并发同步回退

- **WHEN** 同一投递的同步回退并发进入
- **THEN** 只有一个请求抢到占位并发送

#### Scenario: 部分失败后重投

- **WHEN** 同步回退部分失败并释放占位后提供方重投
- **THEN** 系统允许重投，可能再次发送上一轮成功目标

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

### Requirement: 分片配置告警与历史清理

`WORKER_SHARDS > 1` 且未显式设置分片索引时 SHALL 告警，本进程只消费分片 0。清理历史分片任务时 SHALL 只删除 `Done`、`Killed` 与重试耗尽的 `Failed`，不得删除活跃任务。

#### Scenario: 多分片未指定索引

- **WHEN** 配置了多分片但未设置 `WORKER_SHARD_INDEX`
- **THEN** 系统告警并只消费分片 0

#### Scenario: 清理历史分片

- **WHEN** 分片拓扑发生变化
- **THEN** 系统只清理终态任务，保留活跃任务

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

### Requirement: 密钥与上下文查询失败的日志边界

机器人密钥解密失败 SHALL 返回不可重试错误且不写 `push_logs`；发送前上下文查询数据库失败 SHALL 返回可重试错误且不写 `push_logs`。

#### Scenario: 密钥解密失败

- **WHEN** 机器人 AppSecret 无法解密
- **THEN** 任务失败且不重试，不写推送日志

#### Scenario: 上下文查询失败

- **WHEN** 查询机器人或通道时数据库异常
- **THEN** 任务按可重试失败处理，不写推送日志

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

### Requirement: 主备微信 target 接管终态

主备模式下，微信主 target 因 `-2` 处于 `pending`，且 QQ 备用 target 变为 `delivered` 或 `delivered_unconfirmed` 时，系统 SHALL 把微信 target 收敛为 `cancelled`，单独记录 `superseded_by_provider` 取消原因，保留原始 `-2` 失败信息，取消活跃待补发并重新汇总 leg，使 delivery 保持 `delivered`。

#### Scenario: 主备接管成功

- **WHEN** 主备微信 target 因 `-2` 处于 `pending`，随后 QQ 备用 target 变为 `delivered` 或 `delivered_unconfirmed`
- **THEN** 微信 target 变为 `cancelled`，保存 `superseded_by_provider` 取消原因和原始 `-2` 错误，主 leg 进入终态且 delivery 保持 `delivered`

#### Scenario: 重复收敛

- **WHEN** 接管收敛对同一 delivery 重复执行
- **THEN** 已收敛的微信 target 不再改变终态、取消原因或原始错误

#### Scenario: 没有备用送达

- **WHEN** 微信 target 因 `-2` 等待且 QQ 备用未送达
- **THEN** 微信 target 保持 `pending`，不在待补发窗口结束前被标记为接管

#### Scenario: 非过期失败不被接管

- **WHEN** 微信 target 因非 `-2` 错误处于 `pending` 或 `failed`
- **THEN** 该 target 不被标记为 `superseded_by_provider`，保持既有状态与重试语义

### Requirement: 投递详情待补发时间仅对活跃记录展示

投递详情 SHALL 仅在微信 target 仍为 `pending` 且对应待补发记录处于 `pending` 或 `replaying` 时返回待补发截止时间 `pending_expires_at`；已取消、已过期或已送达的待补发记录 SHALL NOT 返回该时间。

#### Scenario: 活跃待补发

- **WHEN** 微信 target 仍为 `pending` 且待补发记录处于 `pending` 或 `replaying`
- **THEN** 详情返回 `pending_expires_at`

#### Scenario: 待补发已失效

- **WHEN** 微信 target 已由 QQ 接管，或待补发记录已取消、已过期、已送达
- **THEN** 详情不返回 `pending_expires_at`
