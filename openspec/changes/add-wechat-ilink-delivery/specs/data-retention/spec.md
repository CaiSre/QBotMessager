# Spec Delta

## ADDED Requirements

### Requirement: 投递明细与通知保留

delivery、leg 与 target 明细 SHALL 默认保留 90 天，并复用推送日志保留设置；delivery payload 正文 SHALL 在 7 天后清空，并复用推送预览保留设置。delivery notice 与 system alert SHALL 默认保留 30 天；微信待补发记录进入终态后 SHALL 保留 7 天。保留天数设为 0 SHALL 关闭对应清理。

#### Scenario: 清理旧 delivery

- **WHEN** delivery 超过保留窗口
- **THEN** 系统删除其 leg、target 和关联通知，不影响仍在窗口内的记录

#### Scenario: 清空正文

- **WHEN** delivery 超过 payload 保留窗口但仍在投递明细保留窗口内
- **THEN** 系统只清空 payload 正文，保留状态与统计字段

#### Scenario: 清理终态待补发

- **WHEN** 微信待补发记录进入终态超过 7 天
- **THEN** 系统删除该记录

### Requirement: 短时登录与绑定会话清理

微信登录会话和接收人绑定会话 SHALL 在过期 24 小时后删除。未过期但被主动取消的会话 SHALL 按同一规则从取消时间起算。逻辑接收人与平台绑定 SHALL NOT 按时间自动删除，只能由用户显式删除。

#### Scenario: 过期会话

- **WHEN** 登录或绑定会话过期超过 24 小时
- **THEN** 系统删除该会话及其一次性状态

#### Scenario: 已取消会话

- **WHEN** 绑定会话被取消超过 24 小时
- **THEN** 系统删除该会话

#### Scenario: 长期未使用的接收人

- **WHEN** 逻辑接收人长期没有投递
- **THEN** 系统保留该接收人及其绑定，不自动清理

### Requirement: stale context_token 清理

微信绑定的 `context_token` 超过 30 天未刷新时，系统 SHALL 清空其密文与 token 哈希，但保留接收人绑定并标记为“待激活”。用户下一次私聊机器人并产生新 token 后 SHALL 恢复主动发送能力。

#### Scenario: token 超过 30 天

- **WHEN** 某微信绑定的 `context_token` 已超过 30 天未刷新
- **THEN** 系统清空 token 密文并保留绑定

#### Scenario: 待激活绑定收到新消息

- **WHEN** 待激活绑定再次收到合法私聊消息
- **THEN** 系统保存新 token 并恢复该绑定的主动发送能力

### Requirement: 投递数据去标识化

删除投递账号或接收人时，系统 SHALL 保留历史 delivery、leg、target 与兼容日志的统计价值，但清除或替换其中的微信 `user_id`、QQ `openid`、机器人标识、token 和其他可直接识别字段。去标识化 SHALL NOT 改变历史状态与时间。

#### Scenario: 删除接收人后的历史

- **WHEN** 用户删除接收人
- **THEN** 历史 target 不再保存该接收人的平台明文标识，但保留状态与耗时

#### Scenario: 删除账号后的历史

- **WHEN** 用户删除未被引用的投递账号
- **THEN** 历史 delivery 仍可查询，但账号凭据和外键引用被清空或去标识化

## MODIFIED Requirements

### Requirement: 保留窗口可配置

系统 SHALL 支持以下默认保留窗口：会话 30 天、邮箱验证码 7 天、发码守卫 7 天、审计 180 天、推送日志与投递明细 90 天、推送预览与 delivery 正文 7 天、delivery notice 与 system alert 30 天、终态待补发 7 天、过期登录/绑定会话 24 小时、清理间隔 24 小时。会话、日志、预览、审计和间隔 SHALL 保持现有可配置范围；任一天数为 0 SHALL 关闭对应清理。

#### Scenario: 关闭单表清理

- **WHEN** 某类数据的保留天数设为 0
- **THEN** 该表不再被清理，其他表继续按各自窗口执行

#### Scenario: 全部关闭

- **WHEN** 所有可配置保留天数都为 0
- **THEN** 清理循环跳过可配置项，但固定短时窗口仍按规则执行

### Requirement: 清理判据按数据类型区分

会话 SHALL 删除 `expires_at < cutoff OR revoked_at < cutoff` 的行；邮箱验证码 SHALL 删除 `created_at < cutoff` 的行；发码守卫 SHALL 删除 `updated_at < cutoff` 的行；审计、推送日志、delivery、notice SHALL 删除 `created_at < cutoff` 的行；system alert SHALL 只删除 `status = resolved` 且 `resolved_at < cutoff` 的行；推送预览与 delivery payload SHALL 只清空正文，不删除记录；待补发 SHALL 只删除已进入终态且超过窗口的记录。

#### Scenario: 撤销的会话

- **WHEN** 会话在保留窗口之前被撤销
- **THEN** 清理任务删除该会话

#### Scenario: 推送日志预览

- **WHEN** 推送日志超过预览窗口但仍在日志保留窗口内
- **THEN** 系统只清空 `content_preview`，保留日志行

#### Scenario: 活跃待补发

- **WHEN** 微信待补发记录仍处于活跃状态
- **THEN** 清理任务不按终态窗口删除该记录，由待补发 TTL 处理
