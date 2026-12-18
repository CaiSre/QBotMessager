# runtime-settings Specification

<!-- 基线证据：backend/src/services/runtime_settings.rs、backend/src/api/admin.rs、backend/src/worker.rs、backend/src/config.rs、backend/src/crypto.rs、backend/tests/admin_it.rs、auth_it.rs（HEAD 7930841） -->

## Purpose

维护 34 项可在管理台修改并即时生效的运行期设置，处理环境变量一次性导入、敏感项加密、事务持久化、缓存更新与进程内限流器重建。

## Requirements

### Requirement: 设置目录与来源

系统 SHALL 维护 34 项设置，类型为 `bool`、`int`、`float`、`str` 或 `select`。每项来源 SHALL 标记为 `default`、`environment` 或 `database`；仅 `smtp_password` 为敏感项。未命中的来源 SHALL 回退 `default`。

#### Scenario: 读取来源

- **WHEN** 某设置从未从环境变量或数据库导入
- **THEN** 来源为 `default`

#### Scenario: 敏感项

- **WHEN** 检查设置目录
- **THEN** 只有 `smtp_password` 标记为敏感项

### Requirement: 站点与访问设置

系统 SHALL 支持 `public_base_url`（字符串，默认空，最长 512，空合法，非空必须是 `http(s)://host[:port]` origin，不能带用户信息、路径（单个尾 `/` 允许）、查询或锚点）、`timezone`（字符串，默认空，最长 64，空或合法时区）、`max_body_bytes`（整数，默认 65536，范围 1024..10485760）、`github_max_body_bytes`（整数，默认 2097152，范围 1024..26214400）与 `webhook_allow_query_token`（布尔，默认 false）。未配置 `public_base_url` 时 Webhook 地址 SHALL 返回相对路径，不按请求 Host 推导。

#### Scenario: 非法公开地址

- **WHEN** PATCH `public_base_url` 为带路径或查询的 URL
- **THEN** 系统返回 400

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** Webhook 地址使用相对路径

### Requirement: 注册与会话设置

系统 SHALL 支持 `register_enabled`（布尔，默认 false）、`session_ttl_hours`（整数，默认 72，范围 1..8760）、`cookie_secure`（布尔，默认 false）、`rp_id`（字符串，默认空，最长 255）、`rp_name`（字符串，默认 `QBotMessager`，最长 128）与 `passkey_require_uv`（布尔，默认 true）。`session_ttl_hours` SHALL 只影响新登录；`public_base_url` 为 `https://` 时 SHALL 实际启用 Secure Cookie。

#### Scenario: 修改会话 TTL

- **WHEN** 管理员把 `session_ttl_hours` 改为 24
- **THEN** 新登录会话有效期 24 小时，已有会话不延长

#### Scenario: HTTPS 公开地址

- **WHEN** `public_base_url` 以 `https://` 开头
- **THEN** Cookie 使用 Secure

### Requirement: 登录保护设置

系统 SHALL 支持 `login_max_failures`（整数，默认 5，范围 1..1000）、`login_ip_max_failures`（整数，默认 30，范围 1..10000）与 `login_window_seconds`（整数，默认 900，范围 60..86400）。

#### Scenario: 调整登录阈值

- **WHEN** 管理员修改登录失败阈值
- **THEN** 下一次登录请求立即使用新阈值

#### Scenario: 非法范围

- **WHEN** PATCH 提交超出范围的登录窗口
- **THEN** 系统返回 400

### Requirement: 邮件服务连接设置

系统 SHALL 支持 `smtp_host`（字符串，默认空，最长 255）、`smtp_port`（整数，默认 587，范围 1..65535）、`smtp_security`（枚举，默认 `starttls`，仅 `starttls`/`ssl`/`none`）、`smtp_username`（字符串，默认空，最长 255）、`smtp_password`（字符串，默认空，最长 512，敏感）、`smtp_from`（字符串，默认空，最长 255）与 `smtp_timeout`（整数，默认 15，范围 1..120）。`smtp_host` 为空时邮件验证码停用；`smtp_from` 为空时使用 `smtp_username`。

#### Scenario: 未配置 SMTP

- **WHEN** `smtp_host` 为空
- **THEN** 邮件验证码功能停用

#### Scenario: 非法邮件安全模式

- **WHEN** PATCH `smtp_security` 为未知值
- **THEN** 系统返回 400

### Requirement: 邮件验证码设置

系统 SHALL 支持 `email_code_ttl_minutes`（整数，默认 10，范围 1..60）、`email_code_resend_seconds`（整数，默认 60，范围 30..600）、`email_code_hourly_limit`（整数，默认 5，范围 1..50）与 `email_code_ip_hourly_limit`（整数，默认 30，范围 1..600）。

#### Scenario: 调整验证码有效期

- **WHEN** 管理员修改 `email_code_ttl_minutes`
- **THEN** 新签发的验证码使用新有效期

#### Scenario: 调整发码配额

- **WHEN** 管理员修改每小时发码上限
- **THEN** 后续发码请求立即使用新配额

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

### Requirement: 敏感项加密与展示

有主密钥时敏感值 SHALL 落库为 `enc1:` 前缀密文；仅 `ALLOW_PLAINTEXT_SECRETS=true` 时允许 `plain1:` 前缀明文；空串保持空。系统 SHALL 支持读取 `enc1:`、`plain1:` 与无前缀值。内存缓存 SHALL 保留明文供服务使用；管理端响应中敏感项 `value` SHALL 恒为空串，并用 `has_value` 表示是否已设置；审计日志 SHALL 固定显示 `******`。

#### Scenario: 保存 SMTP 密码

- **WHEN** 管理员设置 `smtp_password`
- **THEN** 数据库保存密文，响应不回显明文，审计显示掩码

#### Scenario: 查看设置

- **WHEN** 管理员 GET 设置目录
- **THEN** 敏感项 `value` 为空串，`has_value` 反映是否已设置

### Requirement: 副作用重建

`apply_side_effects` SHALL 重建 QQ 频控器（`qq_qps`、`qq_qpm`、`qq_min_interval`）、登录失败限流器（`login_max_failures`、`login_ip_max_failures`、`login_window_seconds`）与邮件发码来源 IP 限流器（`email_code_ip_hourly_limit`，固定 3600 秒窗口）。

#### Scenario: 修改 QQ 频控

- **WHEN** PATCH 任一 QQ 频控设置
- **THEN** 新的 QQ 频控器立即替换旧实例

#### Scenario: 修改登录阈值

- **WHEN** PATCH 登录失败阈值
- **THEN** 登录限流器立即使用新参数

### Requirement: 拆分 worker 周期重载

仅 `APP_MODE=worker` SHALL 每 60 秒以只读方式重载数据库运行期设置（不导入环境变量、不写库）：克隆当前设置、重新加载、执行副作用、写锁整体替换；首个 tick SHALL 立即执行，失败只告警并保留旧值。`all`/`web` 模式 SHALL 不周期重载，因为管理端 PATCH 直接更新共享 `AppState`。

#### Scenario: 拆分 worker

- **WHEN** 其他进程修改设置后最多 60 秒
- **THEN** worker 进程采用新设置并重建限流器，且不导入环境变量或写入设置表

#### Scenario: 重载失败

- **WHEN** 周期重载遇到数据库错误
- **THEN** worker 保留旧设置并记录告警

### Requirement: 管理端设置响应

`GET /api/admin/settings` 与 `PATCH /api/admin/settings` SHALL 要求超管；PATCH 还要求 10 分钟内 step-up。响应 SHALL 包含 `register_enabled`、`register_enabled_source`、`env_default` 与按目录首次出现顺序分组的 `groups`；每项字段集合、`kind` 取值、来源与 `env_default` 规则见场景。

#### Scenario: 读取设置

- **WHEN** 超管 GET 设置
- **THEN** 响应按分组返回 34 项与来源信息，且文本设置项的 `kind` 为 `str`

#### Scenario: 非超管写入

- **WHEN** 普通用户 PATCH 设置
- **THEN** 系统返回 403

### Requirement: 主密钥启动约束

缺少 `APP_SECRET_KEY` 时系统 SHALL 默认拒绝启动；仅 `ALLOW_PLAINTEXT_SECRETS=true` 时允许降级为明文存储。主密钥必须是合法 Fernet key，非法值 SHALL 导致启动失败。

#### Scenario: 缺少主密钥

- **WHEN** 未设置 `APP_SECRET_KEY` 且未允许明文
- **THEN** 进程拒绝启动

#### Scenario: 非法主密钥

- **WHEN** `APP_SECRET_KEY` 不是合法 Fernet key
- **THEN** 进程拒绝启动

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
