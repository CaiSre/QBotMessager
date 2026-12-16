# Spec Delta

## ADDED Requirements

### Requirement: 拒绝请求体平台目标字段

Webhook JSON 请求体顶层出现 `openid`、`group_openid` 或 `wechat_user_id` 时，系统 SHALL 返回 400，并提示投递目标必须由通道配置。系统 SHALL NOT 静默忽略、覆盖或回退到通道目标。

#### Scenario: 请求体包含 openid

- **WHEN** Webhook 请求体顶层包含 `openid`
- **THEN** 系统返回 400，不创建 delivery

#### Scenario: 请求体包含 QQ 群目标

- **WHEN** Webhook 请求体顶层包含 `group_openid`
- **THEN** 系统返回 400，不创建 delivery

#### Scenario: 请求体包含微信目标

- **WHEN** Webhook 请求体顶层包含 `wechat_user_id`
- **THEN** 系统返回 400，不创建 delivery

## MODIFIED Requirements

### Requirement: 解析机器人上下文与推送目标

系统 SHALL 通过通道快照加载启用的投递账号、逻辑接收人与平台目标，并把目标解析为 QQ 与微信接收人列表。账号、通道或目标上下文不存在、停用或归属不一致时 SHALL 返回 502「投递配置不可用」。请求体 SHALL NOT 参与目标解析；通道没有运行时可用目标时 SHALL 返回 400。

#### Scenario: 使用默认目标

- **WHEN** 请求体没有平台目标字段且通道配置了可用接收人
- **THEN** 系统使用通道快照中的目标

#### Scenario: 请求体目标优先

- **WHEN** 请求体顶层提供 `group_openid`、`openid` 或 `wechat_user_id`
- **THEN** 系统返回 400，不再让请求体目标覆盖通道配置

#### Scenario: 没有可用目标

- **WHEN** 通道快照没有任何可用目标
- **THEN** 系统返回 400「通道没有可用的投递目标」

#### Scenario: 机器人密钥无法解密

- **WHEN** 投递账号凭据无法解密
- **THEN** 系统返回 502「投递配置不可用」

#### Scenario: 使用通道配置目标

- **WHEN** 请求体没有平台目标字段且通道配置了可用接收人
- **THEN** 系统按通道快照生成对应 QQ/微信 targets

#### Scenario: 通道目标全部失效

- **WHEN** 运行时解析发现通道的接收人或绑定全部失效
- **THEN** 系统返回 400「通道没有可用的投递目标」

#### Scenario: 投递账号不可用

- **WHEN** 通道引用的投递账号已删除、停用或不属于通道所有者
- **THEN** 系统返回 502「投递配置不可用」

#### Scenario: 数据库查询失败

- **WHEN** 加载通道、账号或接收人时数据库异常
- **THEN** 系统返回 503，不把异常伪装成无目标

### Requirement: 队列繁忙或不可用时按插件与运行模式降级

队列已满时，`Reject503` 插件 SHALL 返回 503；`SyncFallback` 插件仅在 `single` 模式且 `all` 运行模式下同步发送。`failover` 与 `parallel` 在队列已满、未配置或后端错误时 SHALL 一律返回 503，不得绕过队列执行同步双发。

#### Scenario: Reject503 插件遇到队列满

- **WHEN** 队列达到全局或单用户上限且插件策略为 `Reject503`
- **THEN** 系统返回 503「推送队列繁忙，请稍后重试」

#### Scenario: GitHub 遇到队列满

- **WHEN** `single` 模式的 GitHub 通道在 `all` 模式下遇到队列满或队列不可用
- **THEN** 系统尝试同步发送

#### Scenario: 拆分模式队列不可用

- **WHEN** `APP_MODE` 为 `web` 或 `worker` 且队列不可用
- **THEN** 系统返回 503，不执行同步发送

#### Scenario: 双通道模式遇到队列不可用

- **WHEN** 通道为 `failover` 或 `parallel` 且队列不可用
- **THEN** 系统返回 503，不执行同步发送

### Requirement: 同步回退保证单次投递

同步回退 SHALL 只用于 `all` 模式下的 `single` 通道，并先以 `delivery:{sha256(channel_id:delivery_id)}` 在数据库抢占投递权（TTL 300 秒）。重复投递 SHALL 返回 200「重复投递，已忽略」；抢占查询失败只记日志并继续发送。发送全部成功返回 200「ok」，全部失败返回 502「推送失败，请稍后重试」，部分失败返回 502「部分目标推送失败」，失败时释放投递占位以允许重投。

#### Scenario: 同步发送成功

- **WHEN** `single` 通道同步回退中所有目标发送成功
- **THEN** 系统返回 200「ok」

#### Scenario: 同步回退重复投递

- **WHEN** 同一通道的同一投递 ID 在 300 秒内再次进入同步回退
- **THEN** 系统返回 200「重复投递，已忽略」，且只发送一次

#### Scenario: 双通道尝试同步回退

- **WHEN** `failover` 或 `parallel` 通道试图使用同步回退
- **THEN** 系统拒绝同步回退并返回 503

#### Scenario: 部分目标失败

- **WHEN** 同步回退中至少一个目标失败且没有全部失败
- **THEN** 系统返回 502「部分目标推送失败」，并释放投递占位
