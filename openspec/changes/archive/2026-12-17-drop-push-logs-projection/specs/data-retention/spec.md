# Spec Delta

## MODIFIED Requirements

### Requirement: 保留窗口可配置

系统 SHALL 支持以下默认保留窗口：会话 30 天、邮箱验证码 7 天、发码守卫 7 天、审计 180 天、投递明细 90 天、delivery 正文 7 天、delivery notice 与 system alert 30 天、终态待补发 7 天、过期登录/绑定会话 24 小时、清理间隔 24 小时。投递明细与正文沿用现有 `RETENTION_PUSH_LOGS_DAYS` 与 `RETENTION_PUSH_PREVIEW_DAYS` 配置键；会话、投递明细、正文、审计和间隔 SHALL 保持现有可配置范围；任一天数为 0 SHALL 关闭对应清理。

#### Scenario: 关闭单表清理

- **WHEN** 某类数据的保留天数设为 0
- **THEN** 该表不再被清理，其他表继续按各自窗口执行

#### Scenario: 全部关闭

- **WHEN** 所有可配置保留天数都为 0
- **THEN** 清理循环跳过可配置项，但固定短时窗口仍按规则执行

### Requirement: 分批删除并统计结果

系统 SHALL 每批删除 1000 行，批间让出执行权，避免长事务。每轮 SHALL 统计各表删除数与正文清空数，并提供合计。

#### Scenario: 大批量清理

- **WHEN** 待清理行数超过 1000
- **THEN** 系统分多批删除并在批间让出执行权

#### Scenario: 统计报告

- **WHEN** 一轮清理完成
- **THEN** 报告包含各表删除数、正文清空数与合计

### Requirement: 投递明细与通知保留

delivery、leg 与 target 明细 SHALL 默认保留 90 天，由 `RETENTION_PUSH_LOGS_DAYS` 配置；delivery payload 正文 SHALL 在 7 天后清空，由 `RETENTION_PUSH_PREVIEW_DAYS` 配置。delivery notice 与 system alert SHALL 默认保留 30 天；微信待补发记录进入终态后 SHALL 保留 7 天。保留天数设为 0 SHALL 关闭对应清理。

#### Scenario: 清理旧 delivery

- **WHEN** delivery 超过保留窗口
- **THEN** 系统删除其 leg、target 和关联通知，不影响仍在窗口内的记录

#### Scenario: 清空正文

- **WHEN** delivery 超过 payload 保留窗口但仍在投递明细保留窗口内
- **THEN** 系统只清空 payload 正文，保留状态与统计字段

#### Scenario: 清理终态待补发

- **WHEN** 微信待补发记录进入终态超过 7 天
- **THEN** 系统删除该记录

## REMOVED Requirements

### Requirement: 清理判据按数据类型区分

**Reason**: 清理判据改为只描述现存数据表，推送日志与推送预览已移除。

**Migration**: 由 ADDED 要求「现存数据清理判据」替代，delivery payload 正文清空规则不变。

### Requirement: 投递数据去标识化

**Reason**: 兼容日志表 `push_logs` 已移除，去标识化只覆盖 delivery、leg 与 target。

**Migration**: 由 ADDED 要求「投递历史去标识化」替代，删除账号或接收人时继续清理历史 target 明文标识。

## ADDED Requirements

### Requirement: 现存数据清理判据

会话 SHALL 删除 `expires_at < cutoff OR revoked_at < cutoff` 的行；邮箱验证码 SHALL 删除 `created_at < cutoff` 的行；发码守卫 SHALL 删除 `updated_at < cutoff` 的行；审计、delivery、notice SHALL 删除 `created_at < cutoff` 的行；system alert SHALL 只删除 `status = resolved` 且 `resolved_at < cutoff` 的行；delivery payload SHALL 只清空正文，不删除记录；待补发 SHALL 只删除已进入终态且超过窗口的记录。

#### Scenario: 撤销的会话

- **WHEN** 会话在保留窗口之前被撤销
- **THEN** 清理任务删除该会话

#### Scenario: delivery 正文

- **WHEN** delivery 超过正文保留窗口但仍在投递明细保留窗口内
- **THEN** 系统只清空 payload 正文，保留投递记录

#### Scenario: 活跃待补发

- **WHEN** 微信待补发记录仍处于活跃状态
- **THEN** 清理任务不按终态窗口删除该记录，由待补发 TTL 处理

### Requirement: 投递历史去标识化

删除投递账号或接收人时，系统 SHALL 保留历史 delivery、leg 与 target 的统计价值，但清除或替换其中的微信 `user_id`、QQ `openid`、平台身份标识、token 和其他可直接识别字段。去标识化 SHALL NOT 改变历史状态与时间。

#### Scenario: 删除接收人后的历史

- **WHEN** 用户删除接收人
- **THEN** 历史 target 不再保存该接收人的平台明文标识，但保留状态与耗时

#### Scenario: 删除账号后的历史

- **WHEN** 用户删除未被引用的投递账号
- **THEN** 历史 delivery 仍可查询，但账号凭据和外键引用被清空或去标识化