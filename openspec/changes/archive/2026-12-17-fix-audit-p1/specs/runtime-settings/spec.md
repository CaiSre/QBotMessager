# Spec Delta

## MODIFIED Requirements

### Requirement: QQ 推送与长度设置

系统 SHALL 支持 `qq_host`（字符串，默认 `https://api.bot.qq.com`，最长 255，必须为非空安全 HTTPS 地址且主机在白名单）、`qq_qps`（整数，默认 5，范围 1..1000）、`qq_qpm`（整数，默认 30，范围 1..100000）、`qq_min_interval`（浮点数，默认 0.21，范围 0..60 秒）、`markdown_max_len`（整数，默认 4000，范围 1..100000）与 `text_max_len`（整数，默认 2000，范围 1..100000）。PATCH `qq_host` SHALL 拒绝空或纯空白（400「QQ API 域名不能为空」）、校验安全 HTTPS 语法与 `QQ_ALLOWED_HOSTS` 白名单，并把主机规范化为小写后以 `https://{host}` 写回设置；空查询或空锚点 SHALL 拒绝。

#### Scenario: 修改 QPS

- **WHEN** 管理员把 `qq_qps` 改为 10
- **THEN** 频控器立即按 10 QPS 生效

#### Scenario: 非法 QQ 主机

- **WHEN** PATCH `qq_host` 的主机不在白名单、不是 HTTPS、带路径/查询/锚点（含空 `?`/`#`）或为空字符串
- **THEN** 系统返回 400，不写入数据库

#### Scenario: QQ 主机规范化写回

- **WHEN** 管理员 PATCH `qq_host` 为 `https://API.BOT.QQ.COM:443/`
- **THEN** 系统校验通过后保存并缓存 `https://api.bot.qq.com`

### Requirement: 环境变量一次性导入

系统 SHALL 只在数据库缺少某 key 时读取同名大写环境变量；空值跳过，非敏感项 `trim`，敏感项保留首尾空白。类型、范围或布尔格式非法的值 SHALL 告警并忽略；`qq_host` 还 SHALL 校验 `QQ_ALLOWED_HOSTS` 白名单并规范化为小写 `https://host`，不在白名单同样告警忽略。等于默认值时不入库。非默认值 SHALL 以 `INSERT IGNORE` 写入 `system_settings`，来源记为 `environment`；库中已有该 key 后，后续 SHALL 永不覆盖。环境变量默认值导入与写库 SHALL 只由 `APP_MODE=all`/`web` 的 HTTP 进程在启动时执行；`worker` 模式启动与周期重载 SHALL 只读加载数据库设置，不导入环境变量、不写 `system_settings`。

#### Scenario: 首次启动导入

- **WHEN** HTTP 模式（`all`/`web`）启动且数据库中缺少 `PUBLIC_BASE_URL`、环境变量非空
- **THEN** 系统把该值写入数据库并标记来源为 `environment`

#### Scenario: worker 不导入环境变量

- **WHEN** `APP_MODE=worker` 启动且数据库缺少某 key、同名环境变量为非默认值
- **THEN** worker 不写入数据库，只读加载数据库设置并使用默认值

#### Scenario: 数据库已有值

- **WHEN** 数据库中已存在同名 key
- **THEN** 系统使用数据库值，忽略环境变量

#### Scenario: 非法环境变量

- **WHEN** 环境变量值不满足类型、范围或布尔格式（如无法识别的布尔字符串）
- **THEN** 系统告警并使用默认值，不写入数据库

#### Scenario: 非白名单 QQ 主机环境变量

- **WHEN** `QQ_HOST` 或 `QQ_PUSH_HOST` 中设置的 QQ 主机不在 `QQ_ALLOWED_HOSTS`
- **THEN** 系统告警忽略该环境变量，不写入数据库

### Requirement: 数据库值优先与非法值处理

数据库存在某 key 时 SHALL 以数据库为准，来源记为 `database`。类型、范围、枚举、布尔文本或 `qq_host` 语法/白名单非法时 SHALL 告警并保留默认值，且该 key 不再回退读取环境变量，来源仍记为 `database`。数据库中的合法 `qq_host` SHALL 规范化为小写 `https://host`。敏感项解密失败 SHALL 告警并按空字符串继续，来源仍为 `database`。`public_base_url` 与 `timezone` 的语义校验只在管理端 PATCH 执行，加载旧库值时 SHALL 原样接受。

#### Scenario: 库中值非法

- **WHEN** 数据库中的整数设置超出范围
- **THEN** 系统使用默认值，不回退环境变量，来源仍为 `database`

#### Scenario: 布尔设置非法文本

- **WHEN** 数据库或环境变量中的布尔设置是无法识别的文本
- **THEN** 系统告警并使用默认值，不把未知文本按真处理

#### Scenario: 库中 QQ 主机不在白名单

- **WHEN** `system_settings` 中的 `qq_host` 主机不在 `QQ_ALLOWED_HOSTS`
- **THEN** 系统告警并改用默认主机，来源仍为 `database`

#### Scenario: 敏感项解密失败

- **WHEN** `smtp_password` 密文无法解密
- **THEN** 系统按空字符串继续，来源仍为 `database`

### Requirement: PATCH 校验

`PATCH /api/admin/settings` SHALL 要求请求体为 JSON 对象，否则返回 400「请求体必须是 JSON 对象」。未知 key SHALL 返回 400「未知设置项：…」。类型转换 SHALL 支持 JSON 布尔值以及布尔真值字符串（`1`/`true`/`yes`/`on`/`y`/`t`）与假值字符串（`0`/`false`/`no`/`off`/`n`/`f`，忽略大小写与首尾空白）；其他布尔字符串 SHALL 返回 400。整数与浮点支持数字与数字字符串，数值校验上下限，文本按字符数校验最大长度，`select` 校验枚举。`public_base_url`、`timezone` 与 `wechat_ilink_channel_version` SHALL 做语义校验，`qq_host` 按 QQ 推送设置校验并规范化。敏感项提交空字符串 SHALL 表示保持原值；若没有其他有效改动，SHALL 直接返回当前设置且不写库、不写审计。所有校验错误 SHALL 返回 400 与中文 `detail`。

#### Scenario: 未知设置项

- **WHEN** PATCH 包含目录中不存在的 key
- **THEN** 系统返回 400，并列出未知 key

#### Scenario: 敏感项留空

- **WHEN** PATCH `smtp_password` 为空字符串
- **THEN** 系统保留原密码，不把那一次提交视为改动

#### Scenario: 类型转换

- **WHEN** 布尔设置收到 `"yes"` 或 `"off"`
- **THEN** 分别按 true 与 false 处理

#### Scenario: 非法布尔文本

- **WHEN** 布尔设置收到 `"maybe"`
- **THEN** 系统返回 400，不写入数据库

### Requirement: 事务持久化与缓存更新

PATCH SHALL 在单事务内对每个 key 执行 upsert，任一项失败整体回滚。写库成功后 SHALL 更新内存缓存、把来源标记为 `database`，并立即执行 `apply_side_effects`。进程内互斥锁 SHALL 覆盖校验、落库、内存应用、副作用重建与审计的完整流程；并发 PATCH 必须串行，后一个请求的校验基于前一个请求提交后的内存状态，避免跨字段规则（如 `wechat_context_token_reminder_at < wechat_context_token_send_limit`）被并发组合绕过。

#### Scenario: 部分写入失败

- **WHEN** 多个 key 中有一个写入失败
- **THEN** 整个事务回滚，所有设置保持原值

#### Scenario: 并发 PATCH

- **WHEN** 两个管理员同时提交设置，其中一项单独修改 `wechat_context_token_send_limit`、另一项单独修改 `wechat_context_token_reminder_at`
- **THEN** 请求被串行处理，后一个请求基于前一个已提交值校验，非法组合被 400 拒绝，不存在并发绕过

### Requirement: 管理端设置响应

`GET /api/admin/settings` 与 `PATCH /api/admin/settings` SHALL 要求超管；PATCH 还要求 10 分钟内 step-up。响应 SHALL 包含 `register_enabled`、`register_enabled_source`、`env_default` 与按目录首次出现顺序分组的 `groups`；每项字段集合、`kind` 取值、来源与 `env_default` 规则见场景。

#### Scenario: 读取设置

- **WHEN** 超管 GET 设置
- **THEN** 响应按分组返回 34 项与来源信息，且文本设置项的 `kind` 为 `str`

#### Scenario: 非超管写入

- **WHEN** 普通用户 PATCH 设置
- **THEN** 系统返回 403

## ADDED Requirements

### Requirement: 微信 iLink 设置

系统 SHALL 在 `微信 iLink` 组提供 `wechat_ilink_channel_version`（`str`，默认 `2.4.10`，最长 32，必须为三段数字）、`wechat_context_token_send_limit`（整数，默认 10，范围 1..100）与 `wechat_context_token_reminder_at`（整数，默认 9，范围 1..100）。`wechat_context_token_reminder_at` SHALL 小于 `wechat_context_token_send_limit`，仅修改其中一项时与当前另一项联合校验；版本格式、修改生效与来源说明见场景。

#### Scenario: 默认值

- **WHEN** 系统读取微信 iLink 设置默认值
- **THEN** `wechat_ilink_channel_version` 为 `2.4.10`，`wechat_context_token_send_limit` 为 10，`wechat_context_token_reminder_at` 为 9

#### Scenario: 额度与提醒时机跨字段校验

- **WHEN** PATCH 同时提交 `wechat_context_token_send_limit=9` 与 `wechat_context_token_reminder_at=9`（或任意 `reminder_at >= send_limit` 的组合），或仅修改其中一项导致与当前另一项冲突
- **THEN** 系统返回 400，不写入数据库

#### Scenario: 非法渠道版本

- **WHEN** PATCH `wechat_ilink_channel_version` 为 `2.4`、`2.4.10-beta` 或非数字格式
- **THEN** 系统返回 400

#### Scenario: 修改渠道版本立即影响新请求

- **WHEN** 管理员把 `wechat_ilink_channel_version` 从 `2.4.10` 改为 `2.5.1`
- **THEN** 后续 iLink 请求的 `base_info.channel_version` 使用 `2.5.1`

#### Scenario: 说明额度来源

- **WHEN** 超级管理员打开系统设置的 `微信 iLink` 组
- **THEN** 系统展示 `context_token` 推送额度与提醒时机，并说明额度来自公开生态与生产观测、非官方承诺
