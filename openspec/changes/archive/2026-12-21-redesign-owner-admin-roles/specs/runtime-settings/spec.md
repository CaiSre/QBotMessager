# Spec Delta

## REMOVED Requirements

### Requirement: 管理端设置响应

**Reason**: `/api/admin/settings` 的访问主体由超管改为唯一所有者，响应中的引导配置字段更名为 `bootstrap_owner_configured`。

**Migration**: 使用「所有者专属设置接口与响应」要求；管理员与普通用户访问设置接口返回 403「仅所有者可操作」，前端读取 `deployment.bootstrap_owner_configured`。

## ADDED Requirements

### Requirement: 所有者专属设置接口与响应

`GET /api/admin/settings` 与 `PATCH /api/admin/settings` SHALL 仅允许 `owner` 角色访问，管理员与普通用户访问返回 403「仅所有者可操作」；PATCH 还要求 10 分钟内 step-up。响应 SHALL 包含 `register_enabled`、`register_enabled_source`、`env_default`、按目录首次出现顺序分组的 `groups` 与只读 `deployment` 启动信息；每项字段集合包含原有字段及 `section` 小节标识，`deployment` 字段见场景。

#### Scenario: 读取设置

- **WHEN** 所有者 GET 设置
- **THEN** 响应按 8 个分组返回 50 项、小节标识与只读启动信息，且文本设置项的 `kind` 为 `str`

#### Scenario: 管理员与普通用户访问设置

- **WHEN** 管理员或普通用户 GET 或 PATCH `/api/admin/settings`
- **THEN** 系统返回 403「仅所有者可操作」

#### Scenario: 只读启动配置信息

- **WHEN** 所有者 GET 设置
- **THEN** `deployment` 返回 `app_mode`、`worker_shards`、`worker_shard_indices`、`http_port`、`worker_health_bind`、`actix_workers`、`static_dir`、`db_pool_size`、`db_max_overflow`、`db_pool_timeout`、`qq_allowed_hosts`、`mysql_configured`、`app_secret_key_configured`、`plaintext_secrets` 与 `bootstrap_owner_configured`，不返回连接串、密码、邮箱或密钥原文

## MODIFIED Requirements

### Requirement: 设置目录与来源

系统 SHALL 维护 50 项设置，按 8 个可编辑分组（站点与访问、网络与反向代理、账号与安全、邮件服务、QQ 推送、微信 iLink、推送队列、数据保留）组织，并可按小节标识展示；类型为 `bool`、`int`、`float`、`str` 或 `select`。每项来源 SHALL 标记为 `default`、`environment` 或 `database`；仅 `smtp_password` 为敏感项。未命中的来源 SHALL 回退 `default`。

#### Scenario: 读取来源

- **WHEN** 某设置从未从环境变量或数据库导入
- **THEN** 来源为 `default`

#### Scenario: 敏感项

- **WHEN** 检查设置目录
- **THEN** 只有 `smtp_password` 标记为敏感项

#### Scenario: 分组目录

- **WHEN** 所有者读取设置目录
- **THEN** 目录包含 8 个可编辑分组共 50 项，邮件服务与数据保留项带小节标识

### Requirement: 注册与会话设置

系统 SHALL 支持 `register_enabled`（布尔，默认 false）、`session_ttl_hours`（整数，默认 72，范围 1..8760）、`cookie_name`（字符串，默认 `sid`，1..64 字符，仅 RFC 6265 token 字符且不得以 `__Host-` 或 `__Secure-` 开头）、`cookie_secure`（布尔，默认 false）、`rp_id`（字符串，默认空，最长 255）、`rp_name`（字符串，默认 `QBotMessager`，最长 128）与 `passkey_require_uv`（布尔，默认 true）。`session_ttl_hours` SHALL 只影响新登录；`public_base_url` 为 `https://` 时 SHALL 实际启用 Secure Cookie。修改 `cookie_name` SHALL 立即以新名称签发和读取会话 Cookie，旧名称不再被认证，现有登录用户需要重新登录。

#### Scenario: 修改会话 TTL

- **WHEN** 所有者把 `session_ttl_hours` 改为 24
- **THEN** 新登录会话有效期 24 小时，已有会话不延长

#### Scenario: HTTPS 公开地址

- **WHEN** `public_base_url` 以 `https://` 开头
- **THEN** Cookie 使用 Secure

#### Scenario: 自定义会话 Cookie 名

- **WHEN** 所有者把 `cookie_name` 改为 `qbot_sid`
- **THEN** 新会话使用 `qbot_sid`（HTTPS 下为 `__Host-qbot_sid`），旧 `sid` Cookie 不再被识别

#### Scenario: 非法 Cookie 名

- **WHEN** PATCH `cookie_name` 为空、超过 64 字符、含空白/分号等非 token 字符或以 `__Host-`/`__Secure-` 开头
- **THEN** 系统返回 400

### Requirement: 登录保护设置

系统 SHALL 支持 `login_max_failures`（整数，默认 5，范围 1..1000）、`login_ip_max_failures`（整数，默认 30，范围 1..10000）与 `login_window_seconds`（整数，默认 900，范围 60..86400）。

#### Scenario: 调整登录阈值

- **WHEN** 所有者修改登录失败阈值
- **THEN** 下一次登录请求立即使用新阈值

#### Scenario: 非法范围

- **WHEN** PATCH 提交超出范围的登录窗口
- **THEN** 系统返回 400

### Requirement: 邮件验证码设置

系统 SHALL 支持 `email_code_ttl_minutes`（整数，默认 10，范围 1..60）、`email_code_resend_seconds`（整数，默认 60，范围 30..600）、`email_code_hourly_limit`（整数，默认 5，范围 1..50）与 `email_code_ip_hourly_limit`（整数，默认 30，范围 1..600）。

#### Scenario: 调整验证码有效期

- **WHEN** 所有者修改 `email_code_ttl_minutes`
- **THEN** 新签发的验证码使用新有效期

#### Scenario: 调整发码配额

- **WHEN** 所有者修改每小时发码上限
- **THEN** 后续发码请求立即使用新配额

### Requirement: QQ 推送与长度设置

系统 SHALL 支持 `qq_host`（字符串，默认 `https://api.bot.qq.com`，最长 255，必须为非空安全 HTTPS 地址且主机在白名单）、`qq_qps`（整数，默认 5，范围 1..1000）、`qq_qpm`（整数，默认 30，范围 1..100000）、`qq_min_interval`（浮点数，默认 0.21，范围 0..60 秒）、`markdown_max_len`（整数，默认 4000，范围 1..100000）与 `text_max_len`（整数，默认 2000，范围 1..100000）。PATCH `qq_host` SHALL 拒绝空或纯空白（400「QQ API 域名不能为空」）、校验安全 HTTPS 语法与 `QQ_ALLOWED_HOSTS` 白名单，并把主机规范化为小写后以 `https://{host}` 写回设置；空查询或空锚点 SHALL 拒绝。

#### Scenario: 修改 QPS

- **WHEN** 所有者把 `qq_qps` 改为 10
- **THEN** 频控器立即按 10 QPS 生效

#### Scenario: 非法 QQ 主机

- **WHEN** PATCH `qq_host` 的主机不在白名单、不是 HTTPS、带路径/查询/锚点（含空 `?`/`#`）或为空字符串
- **THEN** 系统返回 400，不写入数据库

#### Scenario: QQ 主机规范化写回

- **WHEN** 所有者 PATCH `qq_host` 为 `https://API.BOT.QQ.COM:443/`
- **THEN** 系统校验通过后保存并缓存 `https://api.bot.qq.com`

### Requirement: 事务持久化与缓存更新

PATCH SHALL 在单事务内对每个 key 执行 upsert，任一项失败整体回滚。写库成功后 SHALL 更新内存缓存、把来源标记为 `database`，并立即执行 `apply_side_effects`。进程内互斥锁 SHALL 覆盖校验、落库、内存应用、副作用重建与审计的完整流程；并发 PATCH 必须串行，后一个请求的校验基于前一个请求提交后的内存状态，避免跨字段规则（如 `wechat_context_token_reminder_at < wechat_context_token_send_limit`）被并发组合绕过。

#### Scenario: 部分写入失败

- **WHEN** 多个 key 中有一个写入失败
- **THEN** 整个事务回滚，所有设置保持原值

#### Scenario: 并发 PATCH

- **WHEN** 两个所有者会话同时提交设置，其中一项单独修改 `wechat_context_token_send_limit`、另一项单独修改 `wechat_context_token_reminder_at`
- **THEN** 请求被串行处理，后一个请求基于前一个已提交值校验，非法组合被 400 拒绝，不存在并发绕过

### Requirement: 敏感项加密与展示

有主密钥时敏感值 SHALL 落库为 `enc1:` 前缀密文；仅 `ALLOW_PLAINTEXT_SECRETS=true` 时允许 `plain1:` 前缀明文；空串保持空。系统 SHALL 支持读取 `enc1:`、`plain1:` 与无前缀值。内存缓存 SHALL 保留明文供服务使用；管理端响应中敏感项 `value` SHALL 恒为空串，并用 `has_value` 表示是否已设置；审计日志 SHALL 固定显示 `******`。

#### Scenario: 保存 SMTP 密码

- **WHEN** 所有者设置 `smtp_password`
- **THEN** 数据库保存密文，响应不回显明文，审计显示掩码

#### Scenario: 查看设置

- **WHEN** 所有者 GET 设置目录
- **THEN** 敏感项 `value` 为空串，`has_value` 反映是否已设置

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

- **WHEN** 所有者把 `wechat_ilink_channel_version` 从 `2.4.10` 改为 `2.5.1`
- **THEN** 后续 iLink 请求的 `base_info.channel_version` 使用 `2.5.1`

#### Scenario: 说明额度来源

- **WHEN** 所有者打开系统设置的 `微信 iLink` 组
- **THEN** 系统展示 `context_token` 推送额度与提醒时机，并说明额度来自公开生态与生产观测、非官方承诺

### Requirement: 网络与反向代理设置

系统 SHALL 提供 `trust_proxy`（布尔，默认 false）与 `trusted_proxies`（逗号分隔的 IP/CIDR 列表，默认空，最长 2048）设置。`trust_proxy=false` 时 SHALL 允许保留非空 `trusted_proxies` 但不生效；`trust_proxy=true` 且列表为空时 SHALL 信任回环与常见私网代理。修改后 SHALL 在下一次请求生效。

#### Scenario: 关闭时保留代理列表

- **WHEN** `trust_proxy=false` 且 `trusted_proxies` 为非空合法 CIDR 列表
- **THEN** 保存成功，转发头不被信任，列表保持保存

#### Scenario: 启用时留空使用默认列表

- **WHEN** `trust_proxy=true` 且 `trusted_proxies` 为空
- **THEN** 系统信任回环与常见私网代理

#### Scenario: 代理设置立即生效

- **WHEN** 所有者 PATCH `trust_proxy` 或 `trusted_proxies`
- **THEN** 后续请求的客户端 IP 与转发 HTTPS 判定立即使用新值

### Requirement: 推送队列设置

系统 SHALL 提供 `push_queue_max`（整数，默认 200，范围 1..1000000）与 `push_queue_max_per_user`（整数，默认 20，范围 1..1000000）设置。两项均 SHALL 为 ≥1 且单用户上限 SHALL 不大于总上限；修改 SHALL 在后续入队立即采用新上限。旧环境变量或数据库中的非法组合 SHALL 告警并回退对应默认值，来源仍按原规则记录。

#### Scenario: 默认值

- **WHEN** 系统读取推送队列设置默认值
- **THEN** `push_queue_max` 为 200，`push_queue_max_per_user` 为 20

#### Scenario: 修改立即影响入队

- **WHEN** 所有者把 `push_queue_max` 改为 50 后触发入队
- **THEN** 后续积压判定与错误信息立即使用 50

#### Scenario: 非法组合回退

- **WHEN** 环境变量或数据库中的单用户上限为 0 或大于总上限
- **THEN** 系统告警并回退默认值，不阻止启动

### Requirement: 数据保留设置

系统 SHALL 在「数据保留」分组提供 `retention_sessions_days`、`retention_email_codes_days`、`retention_email_guards_days`、`retention_audit_days`、`retention_push_logs_days`、`retention_push_preview_days`、`retention_delivery_notice_days`、`retention_system_alert_days`、`retention_wechat_pending_days`（整数，默认 30/7/7/180/90/7/30/30/7，范围 0..36500）与 `retention_interval_hours`（整数，默认 24，范围 1..8760）。保留天数为 0 SHALL 关闭对应清理；修改后按运行期设置生效。

#### Scenario: 默认值

- **WHEN** 系统读取数据保留设置默认值
- **THEN** 各保留天数与清理间隔与既有默认值一致

#### Scenario: 关闭单表清理

- **WHEN** 所有者把某保留天数设为 0
- **THEN** 该项对应的清理在下一轮停用，其他项不受影响

#### Scenario: 超出保留范围

- **WHEN** PATCH 保留天数为负数或大于 36500，或清理间隔不在 1..8760
- **THEN** 系统返回 400，不写入数据库

### Requirement: 迁入设置的环境变量导入

系统 SHALL 按现有一次性导入规则导入 `APP_NAME`、`COOKIE_NAME`、`TRUST_PROXY`、`TRUSTED_PROXIES`、`PUSH_QUEUE_MAX`、`PUSH_QUEUE_MAX_PER_USER` 与 10 项 `RETENTION_*` 同名环境变量：仅 HTTP 模式启动且库中缺少该 key 时导入，非法值告警忽略，`TRUST_PROXY=false` 时的 `TRUSTED_PROXIES` 可导入为未生效，队列上限组合非法时告警忽略并退回默认值。环境变量专属项 `QQ_ALLOWED_HOSTS`、数据库连接、主密钥、引导所有者、进程与部署拓扑及连接池参数 SHALL NOT 导入 `system_settings`。

#### Scenario: 首次导入迁入设置

- **WHEN** HTTP 模式启动且库中缺少 `RETENTION_AUDIT_DAYS`，环境变量值为 `90`
- **THEN** 系统写入 `retention_audit_days=90`，来源记为 `environment`

#### Scenario: 关闭代理信任时导入代理列表

- **WHEN** HTTP 模式启动且库中缺少对应项，`TRUST_PROXY=false`、`TRUSTED_PROXIES=127.0.0.1`
- **THEN** 两项导入成功且代理列表保持未生效

#### Scenario: 非法旧环境变量

- **WHEN** `COOKIE_NAME` 含非法字符或 `TRUSTED_PROXIES` 含非法 CIDR
- **THEN** 系统告警并忽略对应项，不阻止启动

#### Scenario: 环境变量专属项不导入

- **WHEN** 设置了 `QQ_ALLOWED_HOSTS`、`APP_MODE` 或连接池环境变量
- **THEN** 系统不把这些项写入 `system_settings`

### Requirement: 迁入设置立即生效

迁入项 PATCH 成功 SHALL 在 `all`/`web` 进程立即更新缓存并生效，拆分部署的 worker SHALL 在 60 秒只读重载内采用新值：`trust_proxy`/`trusted_proxies` 下一请求生效，`push_queue_max*` 下次入队生效，`cookie_name` 改名立即导致旧 Cookie 不再被识别、现有登录需重新登录，保留天数在下一次清理生效且修改间隔在约 60 秒内按新间隔重新排期而不立即补跑，`app_name` 供公开元数据与前端读取。

#### Scenario: PATCH 后立即生效

- **WHEN** `APP_MODE=all` 且所有者 PATCH `trust_proxy` 为 true
- **THEN** 下一次受保护请求的客户端 IP 判定立即使用新值

#### Scenario: 拆分 worker 重载

- **WHEN** `APP_MODE=worker` 且所有者在其他进程修改数据保留天数
- **THEN** 本进程最多 60 秒后采用新值并在下一轮清理使用

#### Scenario: Cookie 改名使旧会话失效

- **WHEN** 所有者修改 `cookie_name` 后旧 Cookie 继续访问
- **THEN** 系统按未登录返回 401

#### Scenario: 修改清理间隔

- **WHEN** 所有者把 `retention_interval_hours` 从 24 改为 1
- **THEN** 清理调度在约 60 秒内按新间隔重新排期，不立即执行一次清理
