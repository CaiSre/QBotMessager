# data-retention Specification

<!-- 基线证据：backend/src/services/retention.rs、backend/src/worker.rs、backend/src/config.rs、backend/tests/retention_it.rs（HEAD 7930841） -->

## Purpose

按可配置的保留窗口清理过期会话、邮箱验证码、发码守卫、审计日志与投递明细，并在保留期内清空投递 payload 正文，控制数据库长期增长。

## Requirements

### Requirement: 保留窗口可配置

系统 SHALL 通过系统设置项 `retention_*` 支持以下默认保留窗口：会话 30 天、邮箱验证码 7 天、发码守卫 7 天、审计 180 天、投递明细 90 天、delivery 正文 7 天、delivery notice 与 system alert 30 天、终态待补发 7 天、过期登录/绑定会话 24 小时、清理间隔 24 小时。保留天数范围 0..36500，清理间隔范围 1..8760；任一天数为 0 SHALL 关闭对应清理。旧环境变量仅在首次启动且库中缺少对应 key 时一次性导入，之后以数据库为准。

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

### Requirement: 清理调度与失败处理

全库数据保留清理 SHALL 仅随持有分片 `0` 的 `all` 或 `worker` 进程启动，纯 `web` 模式不执行。循环 SHALL 使用当前运行期设置中的保留策略执行清理；首个 tick 立即执行；修改保留天数后下一轮清理采用新值，修改 `retention_interval_hours` 后 SHALL 在约 60 秒内按新间隔重新排期，但不因缩短间隔立即补跑一次清理。拆分 worker 通过每 60 秒只读重载采用新值；单轮成功 SHALL 在日志中输出完整清理报告或各表合计，单轮失败 SHALL 只告警并继续后续轮次。

#### Scenario: 多进程分片清理

- **WHEN** 两个 worker 分别持有 `2,0` 和 `1,3`
- **THEN** 仅持有 `2,0` 的进程调度全库数据保留清理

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

- **WHEN** 所有者把 `retention_interval_hours` 从 24 改为 1
- **THEN** 调度在约 60 秒内按新间隔重新排期，不立即执行一次清理

#### Scenario: 修改保留天数

- **WHEN** 所有者把 `retention_audit_days` 改为 90
- **THEN** 下一次清理使用 90 天作为审计日志窗口

### Requirement: 清理幂等

同一轮清理重复执行 SHALL 不产生额外删除；已清理的数据再次统计 SHALL 为 0。

#### Scenario: 重复执行

- **WHEN** 在没有新增过期数据的情况下立即再次执行清理
- **THEN** 各表删除数与正文清空数均为 0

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

微信绑定的 `context_token` 超过 30 天未刷新时，系统 SHALL 清空其密文与 token 哈希，但保留接收人绑定并标记为“待激活”。清理窗口 SHALL 按最后一次捕获/刷新时间（`context_token_captured_at`，缺失时按 `updated_at`）计算，`stale_at` 只标记失效不得延迟清理；用户下一次私聊机器人并产生新 token 后 SHALL 恢复主动发送能力。

#### Scenario: token 超过 30 天

- **WHEN** 某微信绑定的 `context_token` 距上次捕获/刷新已超过 30 天
- **THEN** 系统清空 token 密文与哈希并保留绑定

#### Scenario: stale 标记不影响清理窗口

- **WHEN** 绑定在捕获后超过 30 天才被标记 stale
- **THEN** 系统仍按捕获时间判定并清空 token

#### Scenario: 待激活绑定收到新消息

- **WHEN** 待激活绑定再次收到合法私聊消息
- **THEN** 系统保存新 token 并恢复该绑定的主动发送能力

### Requirement: 现存数据清理判据

会话 SHALL 删除 `expires_at < cutoff OR revoked_at < cutoff` 的行；邮箱验证码 SHALL 删除 `created_at < cutoff` 的行；发码守卫 SHALL 删除 `updated_at < cutoff` 的行；审计、delivery、notice SHALL 删除 `created_at < cutoff` 的行；system alert SHALL 只删除 `status = resolved` 且 `resolved_at < cutoff` 的行；delivery payload SHALL 只清空正文（同时覆盖 `payload`、`content_text` 与 `content_markdown`，清理条件也包含三者任一非空），不删除记录；待补发 SHALL 只删除已进入终态且超过窗口的记录。

#### Scenario: 撤销的会话

- **WHEN** 会话在保留窗口之前被撤销
- **THEN** 清理任务删除该会话

#### Scenario: delivery 正文

- **WHEN** delivery 超过正文保留窗口但仍在投递明细保留窗口内
- **THEN** 系统只清空 payload/纯文本/Markdown 正文，保留投递记录

#### Scenario: 活跃待补发

- **WHEN** 微信待补发记录仍处于活跃状态
- **THEN** 清理任务不按终态窗口删除该记录，由待补发 TTL 处理

### Requirement: 投递历史去标识化

删除投递账号或接收人，或解绑单个平台绑定并删除绑定记录时，系统 SHALL 保留历史 delivery、leg 与 target 的状态、统计数字与时间，但清除或替换其中的平台身份标识、token、通知正文和其他可直接识别字段。去标识化 SHALL NOT 改写 delivery 的 payload、纯文本与 Markdown 正文（由保留窗口清理）。具体清理与替换规则见场景。

#### Scenario: 删除接收人后的历史

- **WHEN** 用户删除接收人
- **THEN** 该接收人历史 target 不再保存平台身份明文与绑定引用，`target_hash` 变为 `redacted-{id}`，关联通知正文与 token 哈希清空、去重键替换，而状态与耗时保留

#### Scenario: 删除账号后的历史

- **WHEN** 用户删除未被引用的投递账号
- **THEN** 该账号相关历史 target 与通知按同一规则去标识化，待补发正文清空并取消，delivery 仍可查询

#### Scenario: 解绑单个平台

- **WHEN** 用户解绑某接收人在指定账号下的单一平台绑定
- **THEN** 仅该绑定对应的 target、通知与待补发被清理，其他平台绑定及历史保持可识别
