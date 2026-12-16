# Spec Delta

## MODIFIED Requirements

### Requirement: 队列繁忙或不可用时按插件与运行模式降级

队列已满时，`Reject503` 插件 SHALL 返回 503；`SyncFallback` 插件仅在 `single` 模式且 `all` 运行模式下同步发送。`failover` 在队列已满、未配置或后端错误时 SHALL 一律返回 503，不得绕过队列执行同步发送。系统 SHALL NOT 接受新的 `parallel` 通道。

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

- **WHEN** 通道为 `failover` 且队列不可用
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

- **WHEN** `failover` 通道试图使用同步回退
- **THEN** 系统拒绝同步回退并返回 503

#### Scenario: 部分目标失败

- **WHEN** 同步回退中至少一个目标失败且没有全部失败
- **THEN** 系统返回 502「部分目标推送失败」，并释放投递占位
