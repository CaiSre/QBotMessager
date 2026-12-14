# push-queue-runtime Specification

## Purpose

定义 MySQL 推送队列、worker 执行、分片拓扑、进程模式、健康检查、数据保留策略与水平扩容约束。

## Requirements

### Requirement: 入队与容量
Webhook MUST 将推送构造为任务并入队；入队前 MUST 清理超过 900 秒的 Pending 与 Queued 任务，并 MUST 检查全分片 Pending 总数与 owner Pending 数。超过 `PUSH_QUEUE_MAX` 或 `PUSH_QUEUE_MAX_PER_USER` MUST 拒绝入队。

证据：`backend/src/services/queue.rs:247-348`。

#### Scenario: 全局容量
- **WHEN** 全分片 Pending 数达到上限
- **THEN** 拒绝入队且不写新任务

#### Scenario: 用户容量
- **WHEN** 同一 owner 的 Pending 数达到上限
- **THEN** 拒绝入队

#### Scenario: 入队前清理
- **WHEN** 存在超过 900 秒的待执行任务
- **THEN** 入队前先清理

### Requirement: 任务幂等
任务幂等键 MUST 为 `sha256("push:<plugin>:<channel_id>:<delivery_id>")` 十六进制前 36 位；无 delivery_id 时 MUST 使用 request_id。队列表 MUST 对 `(job_type, idempotency_key)` 建唯一索引；重复插入 MUST 返回重复投递；同键任务处于 Failed 或 Killed 时 MUST 先删除旧行以允许重投。

证据：`backend/src/services/queue.rs:319-348,853-861`。

#### Scenario: 重复入队
- **WHEN** 同一插件、通道与投递 ID 再次入队
- **THEN** 返回 200 重复投递

#### Scenario: 通道隔离
- **WHEN** 同一投递 ID 落到不同通道
- **THEN** 两个任务均可入队

### Requirement: 唤醒与轮询
入队成功后 MUST 广播唤醒本进程 worker；worker MUST 同时使用广播流与 100ms 轮询。广播容量 MUST 为 64，通知丢失 MUST 由轮询兜底，任务 MUST NOT 丢失。

证据：`backend/src/services/queue.rs:105-232`、`backend/src/worker.rs:277-293`。

#### Scenario: 本进程唤醒
- **WHEN** 本进程入队成功
- **THEN** 已订阅 worker 收到唤醒

#### Scenario: 跨进程
- **WHEN** web 与 worker 分进程
- **THEN** worker 依赖 100ms 轮询拾取任务

### Requirement: Worker 执行
每个分片 MUST 运行一个 worker，并发 MUST 为 8；每次尝试 MUST 有 180 秒超时；失败后 MUST 最多重试 2 次、固定间隔 5 秒，即最多 3 次尝试。关停中 MUST NOT 发起重试等待。

证据：`backend/src/worker.rs:39-84,302-355`。

#### Scenario: 失败重试
- **WHEN** 处理失败且仍有重试次数
- **THEN** 5 秒后重试

#### Scenario: 重试耗尽
- **WHEN** 重试次数耗尽
- **THEN** 任务进入终态失败

### Requirement: 目标守卫
每个成功目标 MUST 以 `request_id:target` 写入 `sent_guards`，默认 TTL MUST 为 900 秒。读取失败 MUST 按未发送处理；写入失败 MUST 不影响本次发送结果。

证据：`backend/src/services/push.rs:376-430`、`backend/src/services/queue.rs:47,719-746`。

#### Scenario: 跳过已成功目标
- **WHEN** 重试时守卫仍有效
- **THEN** 跳过该目标的发送与日志

#### Scenario: 守卫过期
- **WHEN** 守卫过期或读取失败
- **THEN** 重新发送

### Requirement: 同步降级占位
`all` 模式同步降级前 MUST 以 `delivery:<sha256(channel_id:delivery_id)>` 在 `sent_guards` 抢占，TTL MUST 为 300 秒；未抢到 MUST 按重复返回 200。发送失败 MUST 只释放自己持有的占位；占位数据库操作失败 MAY 继续发送。

证据：`backend/src/api/webhook.rs:363-417`、`backend/src/services/queue.rs:760-813`。

#### Scenario: 并发抢占
- **WHEN** 同一通道同一投递并发到达
- **THEN** 仅一个请求进入同步发送

#### Scenario: 发送失败
- **WHEN** 同步发送失败
- **THEN** 释放占位并允许提供方重投

### Requirement: 分片配置与路由
`WORKER_SHARDS` MUST 为 1 到 64；`WORKER_SHARD_INDEX` MUST 为逗号分隔、无重复且每项小于分片数，缺省 MUST 为 0。机器人 MUST 按 `SHA-256(bot_host + bot_appid)` 前 8 字节对分片数取模路由。单分片队列名 MUST 为 `push`，多分片 MUST 为 `push-{shards}-{shard}`。

证据：`backend/src/config.rs:463-504`、`backend/src/services/queue.rs:111-158`。

#### Scenario: 非法配置
- **WHEN** 分片数为 0 或大于 64，或索引越界、重复
- **THEN** 启动失败

#### Scenario: 稳定路由
- **WHEN** 同一机器人多次入队
- **THEN** 始终进入同一分片

### Requirement: 拓扑围栏
启动 MUST 激活 `push_topology`；分片数变化 MUST 在事务内确认旧 worker 租约已过期且旧队列没有未终结任务，否则 MUST 拒绝启动。`generation` MUST 仅在分片数变化时递增；入队 MUST 校验 shards 与 generation，不匹配 MUST 返回 TopologyChanged。

证据：`backend/src/services/queue.rs:336-507`、`backend/tests/retention_it.rs:391-574`。

#### Scenario: 旧租约仍有效
- **WHEN** 旧分片 worker 心跳仍在租约内
- **THEN** 拒绝切换拓扑

#### Scenario: 旧任务未排空
- **WHEN** 旧队列仍有未终结任务
- **THEN** 拒绝切换拓扑

#### Scenario: 旧进程入队
- **WHEN** 旧 Web 进程在切换后入队
- **THEN** 被围栏拒绝且不写库

### Requirement: Worker 租约与回收
租约 MUST 为心跳间隔的 3 倍，默认约 90 秒。启动前 MUST 回收；租约内 MUST 拒绝同 worker 名启动。租约过期后 MUST 将 Running 与 Queued 任务退回 Pending、attempts 加一并清空锁字段。优雅停止 MUST 回拨 last_seen 并清除启动标记。

证据：`backend/src/services/queue.rs:558-669`、`backend/tests/retention_it.rs:613-658`。

#### Scenario: 重复启动
- **WHEN** 同 worker 名已有新鲜心跳
- **THEN** 后启动者拒绝启动

#### Scenario: 崩溃回收
- **WHEN** 租约过期
- **THEN** 重排该 worker 名下的残留任务

#### Scenario: 优雅停止
- **WHEN** worker 优雅停止
- **THEN** 新实例可立即接管

### Requirement: 进程模式、端口与关停
`APP_MODE` MUST 接受大小写不敏感的 all（默认）、web、worker。all 与 web MUST 绑定业务 HTTP 端口；worker MUST NOT 绑定业务端口，但 MUST 绑定本地健康端口（默认 `127.0.0.1:PORT`）。插件安装与首次引导 MUST 仅在 all 与 web 执行。收到停止信号后 MUST 停止拉取新任务，HTTP 预算 5 秒、总预算 25 秒；worker 异常退出 MUST 使进程以非零码退出。

证据：`backend/src/main.rs:61-295`、`backend/src/config.rs:443-453,604-614`。

#### Scenario: all 模式
- **WHEN** `APP_MODE=all`
- **THEN** 同进程运行 HTTP 与 worker，并执行插件安装与引导

#### Scenario: worker 模式
- **WHEN** `APP_MODE=worker`
- **THEN** 不监听业务端口，只提供本地健康端点

#### Scenario: 异常退出
- **WHEN** worker panic 或被取消
- **THEN** 进程以非零码退出

### Requirement: 数据保留
只有运行 worker 的进程 MUST 执行保留清理。每表 MUST 按配置天数清理，0 MUST 关闭该表；默认 MUST 为会话 30 天、邮箱验证码 7 天、发码守卫 7 天、审计 180 天、推送日志 90 天、内容预览 7 天；间隔默认 24 小时、范围 1 到 8760。清理 MUST 每批 1000 行。保留策略 MUST 只来自环境变量，修改后 MUST 重启生效。

证据：`backend/src/services/retention.rs:14-204`、`backend/src/worker.rs:484-486`。

#### Scenario: 到期删除
- **WHEN** 记录早于对应截止时间
- **THEN** 删除该记录

#### Scenario: 预览单独过期
- **WHEN** 推送日志仍在保留期但内容预览超期
- **THEN** 仅清空内容预览

#### Scenario: 关闭清理
- **WHEN** 某表保留天数为 0
- **THEN** 不清理该表

#### Scenario: 环境变量变更
- **WHEN** 修改 `RETENTION_*` 但未重启
- **THEN** 仍使用旧策略

### Requirement: 扩容约束
同一分片 MUST 至多一个活跃 worker；`all` 模式 MUST 单副本部署。QQ 限流、token 缓存、登录与发码限流、入队广播与容量闸门 MUST 视为进程内状态，跨进程不共享。

证据：`backend/src/state.rs:30-76`、`backend/src/services/throttle.rs:114-157`、`backend/src/services/queue.rs:168-291`。

#### Scenario: 重复分片
- **WHEN** 两个进程配置同一分片
- **THEN** 后启动者失败

#### Scenario: 多副本
- **WHEN** 多个 all 副本或多个 web 副本并存
- **THEN** 容量与频控不保证全局一致
