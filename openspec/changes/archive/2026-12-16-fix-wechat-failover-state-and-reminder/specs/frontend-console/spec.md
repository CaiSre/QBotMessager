# Spec Delta

## ADDED Requirements

### Requirement: 投递详情时间线转投状态

投递详情时间线 SHALL 把主备下被 QQ 接管的微信 target/leg 显示为“已转投”终态，并同时展示接管原因和原始微信失败原因。已失效的待补发 SHALL NOT 显示“待补发至”；仍活跃的待补发 SHALL 保持等待展示。

#### Scenario: 主备转投成功

- **WHEN** 主备 delivery 由 QQ 备用 leg 以 `delivered` 或 `delivered_unconfirmed` 送达，微信 target 为 `cancelled`、取消原因为 `superseded_by_provider` 且原始错误为 `-2`
- **THEN** 时间线把微信 target/leg 显示为“已转投”，同时显示“微信上下文已过期（-2）”和“因 QQ 已送达而取消”，delivery 显示“已送达”，QQ target 按既有规则显示送达或未确认送达

#### Scenario: 等待微信上下文

- **WHEN** 没有 QQ 备用送达，且微信 target 仍为活跃 `pending`（`-2`）
- **THEN** 时间线继续显示等待状态，并在存在 `pending_expires_at` 时显示“待补发至”

#### Scenario: 混合结果

- **WHEN** 同一主备 delivery 中部分接收人已由 QQ 接管、部分接收人仍在等待微信上下文
- **THEN** 各 target 分别显示“已转投”或等待状态，仅活跃等待者显示待补发时间

#### Scenario: 非接管取消保持原义

- **WHEN** target/leg 状态为 `cancelled` 但取消原因不是 `superseded_by_provider`
- **THEN** 继续显示既有“已取消”语义，不误标为“已转投”

#### Scenario: 历史并行记录

- **WHEN** 管理员查看移除并行模式前产生且模式为 `parallel` 的历史 delivery
- **THEN** 时间线保留“历史并行”标识和既有目标结果，不显示主备“已转投”文案，也不触发新的过期转投提醒

### Requirement: 通道模式与保活开关展示

通道配置界面 SHALL 只提供 `single` 和 `failover` 选项；旧 `parallel` 通道 SHALL 显示迁移提示且不能执行新投递。微信绑定 SHALL 显示默认关闭的“保活提醒”开关，并反馈保存成功或失败。

#### Scenario: 新建或编辑通道

- **WHEN** 用户打开通道配置界面
- **THEN** 模式选项只包含“单通道”和“主备”，不提供“并行”

#### Scenario: 旧并行通道

- **WHEN** 用户查看仍为 `parallel` 的旧通道
- **THEN** 界面显示“旧并行模式，需迁移”，禁用新投递并在修改后要求选择 `single` 或 `failover`

#### Scenario: 保活开关

- **WHEN** 用户查看微信绑定
- **THEN** 界面显示“保活提醒”开关及默认关闭状态，切换后保存结果与后端一致，保存失败时恢复原状态并显示错误
