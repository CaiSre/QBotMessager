# Spec Delta

## MODIFIED Requirements

### Requirement: 保留窗口可配置

系统 SHALL 通过系统设置项 `retention_*` 支持以下默认保留窗口：会话 30 天、邮箱验证码 7 天、发码守卫 7 天、审计 180 天、投递明细 90 天、delivery 正文 7 天、delivery notice 与 system alert 30 天、终态待补发 7 天、过期登录/绑定会话 24 小时、清理间隔 24 小时。保留天数范围 0..36500，清理间隔范围 1..8760；任一天数为 0 SHALL 关闭对应清理。旧环境变量仅在首次启动且库中缺少对应 key 时一次性导入，之后以数据库为准。

#### Scenario: 关闭单表清理

- **WHEN** 某类数据的保留天数设为 0
- **THEN** 该表不再被清理，其他表继续按各自窗口执行

#### Scenario: 全部关闭

- **WHEN** 所有可配置保留天数都为 0
- **THEN** 清理循环跳过可配置项，但固定短时窗口仍按规则执行

### Requirement: 清理调度与失败处理

清理 SHALL 随 worker 启动；`all` 模式与 `worker` 模式执行，纯 `web` 模式不执行。循环 SHALL 使用当前运行期设置中的保留策略执行清理；首个 tick 立即执行；修改保留天数后下一轮清理采用新值，修改 `retention_interval_hours` 后 SHALL 在约 60 秒内按新间隔重新排期，但不因缩短间隔立即补跑一次清理。拆分 worker 通过每 60 秒只读重载采用新值；单轮成功 SHALL 在日志中输出完整清理报告或各表合计，单轮失败 SHALL 只告警并继续后续轮次。

#### Scenario: web 模式

- **WHEN** `APP_MODE=web`
- **THEN** 本进程不执行数据清理

#### Scenario: 单轮失败

- **WHEN** 某轮清理遇到数据库错误
- **THEN** 系统记录告警，下一轮继续执行

#### Scenario: 完整报告

- **WHEN** 某轮清理成功完成
- **THEN** 日志包含各表清理计数与合计

#### Scenario: 修改清理间隔

- **WHEN** 管理员把 `retention_interval_hours` 从 24 改为 1
- **THEN** 调度在约 60 秒内按新间隔重新排期，不立即执行一次清理

#### Scenario: 修改保留天数

- **WHEN** 管理员把 `retention_audit_days` 改为 90
- **THEN** 下一次清理使用 90 天作为审计日志窗口

### Requirement: 投递明细与通知保留

delivery、leg 与 target 明细 SHALL 默认保留 90 天，由 `retention_push_logs_days` 配置；delivery payload 正文（`payload`、`content_text` 与 `content_markdown`）SHALL 在 7 天后清空，由 `retention_push_preview_days` 配置。delivery notice 与 system alert SHALL 默认保留 30 天；微信待补发记录进入终态后 SHALL 保留 7 天。保留天数设为 0 SHALL 关闭对应清理。

#### Scenario: 清理旧 delivery

- **WHEN** delivery 超过保留窗口
- **THEN** 系统删除其 leg、target 和关联通知，不影响仍在窗口内的记录

#### Scenario: 清空正文

- **WHEN** delivery 超过 payload 保留窗口但仍在投递明细保留窗口内，且包含 payload、纯文本或 Markdown 正文
- **THEN** 系统同时清空 `payload`、`content_text` 与 `content_markdown`，保留状态与统计字段

#### Scenario: 清理终态待补发

- **WHEN** 微信待补发记录进入终态超过 7 天
- **THEN** 系统删除该记录