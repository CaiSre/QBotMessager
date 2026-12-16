# Spec Delta

## REMOVED Requirements

### Requirement: 并行双发

**Reason**: 并行要求两条通道同时送达，造成重复通知、`partial` 聚合和转投提醒时序冲突；主备模式已经提供故障冗余。

**Migration**: 现有 `parallel` 通道停止接受新 delivery，管理员须显式改为 `single` 或 `failover`；历史 delivery 与时间线保留只读展示，不做静默模式转换。

## ADDED Requirements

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
