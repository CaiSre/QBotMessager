# push-queue Specification

<!-- 基线证据：backend/src/services/queue.rs、backend/src/worker.rs、backend/src/services/push.rs、backend/src/state.rs、backend/tests/webhook_it.rs、backend/tests/retention_it.rs（HEAD 7930841） -->

## Purpose

把 Webhook 解析出的推送任务可靠地写入 MySQL 队列，按机器人分片消费，并通过超时、重试、目标级幂等与租约回收保证单个机器人只由一个 worker 分片发送。

## Requirements

### Requirement: 队列按机器人分片命名

单分片时 SHALL 使用队列名 `push` 与 worker 名 `push-worker`；多分片时 SHALL 使用 `push-{shards}-{shard}` 与 `push-worker-{shards}-{shard}`。分片 SHALL 由 `SHA-256(bot_host 字节 + bot_appid 字节)` 的前 8 字节大端 `u64` 对分片数取模得到，分片数不超过 64。

#### Scenario: 单分片

- **WHEN** `WORKER_SHARDS=1`
- **THEN** 所有任务进入队列 `push`，分片恒为 0

#### Scenario: 同一机器人稳定落片

- **WHEN** 同一 `bot_host + bot_appid` 的多个任务入队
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

每次任务尝试 SHALL 最多 180 秒；失败后 SHALL 额外重试 2 次（最多 3 次尝试），固定间隔 5 秒。重试层级 SHALL 为并发限制 → 重试 → 超时，因此每次尝试各自享有 180 秒。关停期间 SHALL 不再重试。

#### Scenario: 可重试失败

- **WHEN** 任一目标返回可重试错误
- **THEN** 整个任务返回错误并按 5 秒间隔重试

#### Scenario: 仅不可重试失败

- **WHEN** 所有失败目标都是不可重试错误
- **THEN** 任务返回成功，不再重试

#### Scenario: 单次尝试超时

- **WHEN** 一次任务尝试超过 180 秒
- **THEN** 该次尝试被取消并进入重试流程

### Requirement: 目标级发送守卫跳过已成功目标

系统 SHALL 为每个成功目标写入 `sent_guards`，键为 `{request_id}:{target_label}`，TTL 900 秒。任务重试时 SHALL 跳过守卫存在的目标；守卫读取失败或已过期 SHALL 按未发送处理。worker SHALL 每 300 秒清理过期守卫。

#### Scenario: 任务重试

- **WHEN** 任务因部分目标失败而整体重试
- **THEN** 上一轮成功的目标被守卫跳过，只重试未成功目标

#### Scenario: 守卫读取失败

- **WHEN** 查询 `sent_guards` 失败
- **THEN** 系统按未发送处理，允许重发以避免丢消息

### Requirement: 同步回退使用投递级占位

同步回退 SHALL 使用 `delivery:{sha256(channel_id:delivery_id)}` 作为投递级守卫，TTL 300 秒；通过 `INSERT IGNORE` 抢占，失败时释放只删除本次创建的行。部分失败后重投可能再次推送上一轮已成功目标，因为同步回退的 `request_id` 每请求新生成。

#### Scenario: 并发同步回退

- **WHEN** 同一投递的同步回退并发进入
- **THEN** 只有一个请求抢到占位并发送

#### Scenario: 部分失败后重投

- **WHEN** 同步回退部分失败并释放占位后提供方重投
- **THEN** 系统允许重投，可能再次发送上一轮成功目标

### Requirement: worker 以租约回收崩溃残留

系统 SHALL 在启动时创建 apalis 表并激活拓扑；失败即拒绝启动。worker 租约 SHALL 为 3 个 apalis 心跳间隔（默认 90 秒）。存在有效心跳或较新的 `started_at` 时 SHALL 拒绝启动；回收时 SHALL 把该 worker 的 `Running`/`Queued` 任务退回 `Pending`。优雅停止 SHALL 回拨 `last_seen` 并清空 `started_at`，使新实例可立即接管。

#### Scenario: 同一 worker 名重复启动

- **WHEN** 旧实例租约仍有效
- **THEN** 新实例启动失败，避免两个进程消费同一分片

#### Scenario: 崩溃后接管

- **WHEN** 旧实例租约过期
- **THEN** 新实例回收其任务并继续消费

#### Scenario: 优雅停止

- **WHEN** worker 收到停止信号并完成收尾
- **THEN** 系统释放租约，下个实例无需等待租约过期

### Requirement: 分片配置告警与历史清理

`WORKER_SHARDS > 1` 且未显式设置分片索引时 SHALL 告警，本进程只消费分片 0。清理历史分片任务时 SHALL 只删除 `Done`、`Killed` 与重试耗尽的 `Failed`，不得删除活跃任务。

#### Scenario: 多分片未指定索引

- **WHEN** 配置了多分片但未设置 `WORKER_SHARD_INDEX`
- **THEN** 系统告警并只消费分片 0

#### Scenario: 清理历史分片

- **WHEN** 分片拓扑发生变化
- **THEN** 系统只清理终态任务，保留活跃任务

### Requirement: 发送前回查机器人、通道与归属

系统 SHALL 在发送前回查机器人存在、启用且归属一致，以及通道存在、启用且属于该机器人。上下文失效 SHALL 逐目标写 `failed` 日志且不请求 QQ、不重试；阻断码包括 `bot_missing`、`bot_disabled`、`bot_owner_mismatch`、`channel_missing`、`channel_disabled`、`channel_mismatch`。

#### Scenario: 通道已删除

- **WHEN** 任务执行前通道已被删除
- **THEN** 系统写 `channel_missing` 失败日志，不请求 QQ

#### Scenario: 机器人已停用

- **WHEN** 任务执行前机器人已被停用
- **THEN** 系统写 `bot_disabled` 失败日志，不请求 QQ

### Requirement: 密钥与上下文查询失败的日志边界

机器人密钥解密失败 SHALL 返回不可重试错误且不写 `push_logs`；发送前上下文查询数据库失败 SHALL 返回可重试错误且不写 `push_logs`。

#### Scenario: 密钥解密失败

- **WHEN** 机器人 AppSecret 无法解密
- **THEN** 任务失败且不重试，不写推送日志

#### Scenario: 上下文查询失败

- **WHEN** 查询机器人或通道时数据库异常
- **THEN** 任务按可重试失败处理，不写推送日志

### Requirement: 逐目标写推送日志

系统 SHALL 逐目标串行发送，并在每个目标发送后用短事务写一条 `push_logs`。日志 SHALL 记录 owner、channel、bot、hook_type、push_source、source_msgtype、target、qq_msg_type、content_preview、content_len、status、error_code、error_message、duration_ms、request_id 与 created_at；预览取消息文本前 200 字符，`content_len` 为完整字符数。日志写入失败 SHALL 只记错误，不改变推送结果。

#### Scenario: 发送成功

- **WHEN** 某个目标发送成功
- **THEN** 系统写 `status=success` 的日志并记录实际耗时

#### Scenario: 发送失败

- **WHEN** 某个目标发送失败
- **THEN** 系统写 `status=failed` 的日志并记录平台错误码与错误信息

#### Scenario: 日志写入失败

- **WHEN** 推送日志插入失败
- **THEN** 系统记录错误日志，但推送结果保持不变

### Requirement: worker 定时维护

worker SHALL 每 300 秒清理过期 `sent_guards`，每 60 秒清理过期排队任务，每 3600 秒 vacuum 终态任务，并按保留策略执行数据清理。仅 `worker` 拆分模式 SHALL 每 60 秒重载运行期设置并重建限流器；`all`/`web` 模式 SHALL 不周期重载。

#### Scenario: 守卫清理

- **WHEN** `sent_guards` 行超过 TTL
- **THEN** worker 在下一轮清理中删除

#### Scenario: 拆分模式设置重载

- **WHEN** `APP_MODE=worker` 且运行期设置被其他进程修改
- **THEN** 本进程最多 60 秒后采用新设置

#### Scenario: all 模式设置更新

- **WHEN** `APP_MODE=all` 且管理端 PATCH 设置
- **THEN** 共享 `AppState` 立即更新，worker 不做周期覆盖
