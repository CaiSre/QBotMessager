# Spec Delta

## MODIFIED Requirements

### Requirement: 逻辑接收人与平台绑定

系统 SHALL 允许所有者创建逻辑接收人，并在一个或多个投递账号下分别绑定 QQ `openid` 或微信 `user_id`。同一逻辑接收人在同一投递账号的同一 provider 下 SHALL 至多有一条绑定；同一平台账号在同一投递账号下 SHALL 最多绑定一个逻辑接收人。一个逻辑接收人 SHALL 可被多个通道引用，通道解析时 SHALL 只使用与通道投递账号匹配的绑定。

#### Scenario: 双边绑定

- **WHEN** 用户为同一逻辑接收人分别完成 QQ 与微信绑定
- **THEN** 该接收人可用于主备投递

#### Scenario: 单边绑定

- **WHEN** 逻辑接收人只有 QQ 或只有微信绑定
- **THEN** 该接收人只能用于单通道，不能参与需要双边绑定的主备切换

#### Scenario: 同一接收人绑定多个账号

- **WHEN** 同一逻辑接收人在两个 QQ 投递账号下分别绑定不同的 `openid`
- **THEN** 系统保留两条账号级绑定，并按通道选择的账号解析目标

#### Scenario: 平台账号重复绑定

- **WHEN** 同一 QQ `openid` 或微信 `user_id` 已绑定到同一账号下的其他接收人
- **THEN** 系统拒绝重复绑定并返回冲突

### Requirement: 通道投递模式

每条通道 SHALL 配置 `single` 或 `failover` 两种模式之一，默认 `single`。`single` SHALL 只配置一个投递 provider；`failover` SHALL 配置 QQ 与微信两侧并只在接收人粒度切换。系统 SHALL 拒绝新创建或更新为 `parallel`。

#### Scenario: 单通道

- **WHEN** 通道模式为 `single`
- **THEN** 系统只允许配置一个投递 provider 及其目标

#### Scenario: 单通道忽略其他 provider 绑定

- **WHEN** `single` 微信通道的接收人同时存在无关 QQ 绑定
- **THEN** 运行时通道快照只加载微信 destination 匹配的绑定
- **AND** 系统不因无关 QQ 绑定拒绝投递

#### Scenario: 单通道忽略其他方向绑定

- **WHEN** `single` QQ 通道的接收人同时存在无关微信绑定
- **THEN** 运行时通道快照只加载 QQ destination 匹配的绑定
- **AND** 系统不因无关微信绑定拒绝投递

#### Scenario: 主备

- **WHEN** 通道模式为 `failover`
- **THEN** 系统要求 QQ 与微信账号均存在，并要求参与切换的接收人具有双边绑定

#### Scenario: 并行

- **WHEN** 用户创建或更新通道并提交 `parallel`
- **THEN** 系统拒绝保存并返回可读错误，提示选择 `single` 或 `failover`

### Requirement: 通道目标校验

通道创建与更新 SHALL 校验模式与目标组合：`single` 至少有一个可用目标；`failover` 至少有一个在两侧投递账号均有绑定的接收人且不得包含 QQ 群。目标全部失效或残留 `parallel` 模式时 SHALL 拒绝保存并返回可读错误。

#### Scenario: 主备包含 QQ 群

- **WHEN** 用户把 QQ 群加入 `failover` 通道
- **THEN** 系统拒绝保存

#### Scenario: 主备缺少双边绑定

- **WHEN** `failover` 通道没有任何在 QQ 与微信两侧均有绑定的接收人
- **THEN** 系统拒绝保存

#### Scenario: 并行共用目标

- **WHEN** 用户尝试创建或更新使用并行模式及共用目标的通道
- **THEN** 系统拒绝保存，不创建并行目标组合

#### Scenario: 目标已删除

- **WHEN** 通道引用的接收人或目标在保存时均不可用
- **THEN** 系统拒绝保存

## ADDED Requirements

### Requirement: 旧并行通道迁移

已存在的 `parallel` 通道 SHALL 停止执行新 delivery，并保留历史投递、事件和时间线的只读展示。管理端与 API SHALL 提示管理员显式迁移为 `single` 或 `failover`，不得把原并行语义静默映射为任一模式。

#### Scenario: 旧并行通道阻止新投递

- **WHEN** 新 delivery 命中仍为 `parallel` 的旧通道
- **THEN** 系统拒绝执行，不创建任何 provider leg，并返回需要迁移的错误

#### Scenario: 查看旧并行通道

- **WHEN** 管理员查看仍为 `parallel` 的通道
- **THEN** 系统显示“旧并行模式，需迁移”状态，并保留目标配置供修改

#### Scenario: 显式迁移

- **WHEN** 管理员把旧并行通道改为有效的 `single` 或 `failover` 配置并保存
- **THEN** 系统更新渠道模式，后续新 delivery 按新模式执行，历史并行记录不变

### Requirement: 微信绑定保活提醒开关

每个微信绑定 SHALL 提供默认关闭的保活提醒开关，供绑定所有者启用或关闭。开关只控制临近失效窗口且没有真实业务消息时是否主动发送独立保活提醒，不改变真实消息尾部提醒、主备转投提醒和恢复确认。

#### Scenario: 默认关闭

- **WHEN** 用户完成新的微信绑定且未修改设置
- **THEN** 该绑定的保活提醒为关闭状态

#### Scenario: 用户开启

- **WHEN** 绑定所有者开启该微信绑定的保活提醒
- **THEN** 系统保存开启状态，后续满足窗口、token 和额度条件时允许主动发送一次保活提醒

#### Scenario: 用户关闭

- **WHEN** 绑定所有者关闭该微信绑定的保活提醒
- **THEN** 系统取消后续保活调度，不删除既有提醒记录，也不影响已经排定的真实消息投递
