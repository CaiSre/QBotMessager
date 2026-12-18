# Spec Delta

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

- **WHEN** 超管读取设置目录
- **THEN** 目录包含 8 个可编辑分组共 50 项，邮件服务与数据保留项带小节标识

### Requirement: 站点与访问设置

系统 SHALL 支持 `public_base_url`（字符串，默认空，最长 512，空合法，非空必须是 `http(s)://host[:port]` origin，不能带用户信息、路径（单个尾 `/` 允许）、查询或锚点）、`app_name`（字符串，默认 `QBotMessager`，最长 64，去除首尾空白后非空）、`timezone`（字符串，默认空，最长 64，空或合法时区）、`max_body_bytes`（整数，默认 65536，范围 1024..10485760）、`github_max_body_bytes`（整数，默认 2097152，范围 1024..26214400）与 `webhook_allow_query_token`（布尔，默认 false）。未配置 `public_base_url` 时 Webhook 地址 SHALL 返回相对路径，不按请求 Host 推导。

#### Scenario: 非法公开地址

- **WHEN** PATCH `public_base_url` 为带路径或查询的 URL
- **THEN** 系统返回 400

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** Webhook 地址使用相对路径

#### Scenario: 非法应用名称

- **WHEN** PATCH `app_name` 为空、纯空白或超过 64 字符
- **THEN** 系统返回 400

### Requirement: 注册与会话设置

系统 SHALL 支持 `register_enabled`（布尔，默认 false）、`session_ttl_hours`（整数，默认 72，范围 1..8760）、`cookie_name`（字符串，默认 `sid`，1..64 字符，仅 RFC 6265 token 字符且不得以 `__Host-` 或 `__Secure-` 开头）、`cookie_secure`（布尔，默认 false）、`rp_id`（字符串，默认空，最长 255）、`rp_name`（字符串，默认 `QBotMessager`，最长 128）与 `passkey_require_uv`（布尔，默认 true）。`session_ttl_hours` SHALL 只影响新登录；`public_base_url` 为 `https://` 时 SHALL 实际启用 Secure Cookie。修改 `cookie_name` SHALL 立即以新名称签发和读取会话 Cookie，旧名称不再被认证，现有登录用户需要重新登录。

#### Scenario: 修改会话 TTL

- **WHEN** 管理员把 `session_ttl_hours` 改为 24
- **THEN** 新登录会话有效期 24 小时，已有会话不延长

#### Scenario: HTTPS 公开地址

- **WHEN** `public_base_url` 以 `https://` 开头
- **THEN** Cookie 使用 Secure

#### Scenario: 自定义会话 Cookie 名

- **WHEN** 管理员把 `cookie_name` 改为 `qbot_sid`
- **THEN** 新会话使用 `qbot_sid`（HTTPS 下为 `__Host-qbot_sid`），旧 `sid` Cookie 不再被识别

#### Scenario: 非法 Cookie 名

- **WHEN** PATCH `cookie_name` 为空、超过 64 字符、含空白/分号等非 token 字符或以 `__Host-`/`__Secure-` 开头
- **THEN** 系统返回 400

### Requirement: PATCH 校验

`PATCH /api/admin/settings` SHALL 要求请求体为 JSON 对象，否则返回 400「请求体必须是 JSON 对象」。未知 key SHALL 返回 400「未知设置项：…」。类型转换 SHALL 支持 JSON 布尔值以及布尔真值字符串（`1`/`true`/`yes`/`on`/`y`/`t`）与假值字符串（`0`/`false`/`no`/`off`/`n`/`f`，忽略大小写与首尾空白）；其他布尔字符串 SHALL 返回 400。整数与浮点支持数字与数字字符串，数值校验上下限，文本按字符数校验最大长度，`select` 校验枚举。`public_base_url`、`timezone`、`wechat_ilink_channel_version` 与 `qq_host` SHALL 做语义校验；敏感项提交空字符串 SHALL 表示保持原值；若没有其他有效改动，SHALL 直接返回当前设置且不写库、不写审计。所有校验错误 SHALL 返回 400 与中文 `detail`。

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

### Requirement: 管理端设置响应

`GET /api/admin/settings` 与 `PATCH /api/admin/settings` SHALL 要求超管；PATCH 还要求 10 分钟内 step-up。响应 SHALL 包含 `register_enabled`、`register_enabled_source`、`env_default`、按目录首次出现顺序分组的 `groups` 与只读 `deployment` 启动信息；每项字段集合包含原有字段及 `section` 小节标识，`deployment` 字段见场景。

#### Scenario: 读取设置

- **WHEN** 超管 GET 设置
- **THEN** 响应按 8 个分组返回 50 项、小节标识与只读启动信息，且文本设置项的 `kind` 为 `str`

#### Scenario: 非超管写入

- **WHEN** 普通用户 PATCH 设置
- **THEN** 系统返回 403

#### Scenario: 只读启动配置信息

- **WHEN** 超管 GET 设置
- **THEN** `deployment` 返回 `app_mode`、`worker_shards`、`worker_shard_indices`、`http_port`、`worker_health_bind`、`actix_workers`、`static_dir`、`db_pool_size`、`db_max_overflow`、`db_pool_timeout`、`qq_allowed_hosts`、`mysql_configured`、`app_secret_key_configured`、`plaintext_secrets` 与 `bootstrap_admin_configured`，不返回连接串、密码、邮箱或密钥原文

## ADDED Requirements

### Requirement: 迁入设置的字段校验

`PATCH /api/admin/settings` SHALL 校验 `trusted_proxies` 逐项为合法 IP/CIDR（`trust_proxy=false` 时允许非空列表），`push_queue_max*` 均 ≥1 且单用户 ≤ 总上限（仅改一项时联合当前另一项）；失败时返回 400 与中文 `detail`，不写入数据库。

#### Scenario: 非法代理列表

- **WHEN** PATCH `trusted_proxies` 包含非法 IP/CIDR 或非列表格式
- **THEN** 系统返回 400

#### Scenario: 队列上限大小关系

- **WHEN** PATCH `push_queue_max_per_user` 大于当前或同批提交的 `push_queue_max`
- **THEN** 系统返回 400，不写入数据库

### Requirement: 网络与反向代理设置

系统 SHALL 提供 `trust_proxy`（布尔，默认 false）与 `trusted_proxies`（逗号分隔的 IP/CIDR 列表，默认空，最长 2048）设置。`trust_proxy=false` 时 SHALL 允许保留非空 `trusted_proxies` 但不生效；`trust_proxy=true` 且列表为空时 SHALL 信任回环与常见私网代理。修改后 SHALL 在下一次请求生效。

#### Scenario: 关闭时保留代理列表

- **WHEN** `trust_proxy=false` 且 `trusted_proxies` 为非空合法 CIDR 列表
- **THEN** 保存成功，转发头不被信任，列表保持保存

#### Scenario: 启用时留空使用默认列表

- **WHEN** `trust_proxy=true` 且 `trusted_proxies` 为空
- **THEN** 系统信任回环与常见私网代理

#### Scenario: 代理设置立即生效

- **WHEN** 管理员 PATCH `trust_proxy` 或 `trusted_proxies`
- **THEN** 后续请求的客户端 IP 与转发 HTTPS 判定立即使用新值

### Requirement: 推送队列设置

系统 SHALL 提供 `push_queue_max`（整数，默认 200，范围 1..1000000）与 `push_queue_max_per_user`（整数，默认 20，范围 1..1000000）设置。两项均 SHALL 为 ≥1 且单用户上限 SHALL 不大于总上限；修改 SHALL 在后续入队立即采用新上限。旧环境变量或数据库中的非法组合 SHALL 告警并回退对应默认值，来源仍按原规则记录。

#### Scenario: 默认值

- **WHEN** 系统读取推送队列设置默认值
- **THEN** `push_queue_max` 为 200，`push_queue_max_per_user` 为 20

#### Scenario: 修改立即影响入队

- **WHEN** 管理员把 `push_queue_max` 改为 50 后触发入队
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

- **WHEN** 管理员把某保留天数设为 0
- **THEN** 该项对应的清理在下一轮停用，其他项不受影响

#### Scenario: 超出保留范围

- **WHEN** PATCH 保留天数为负数或大于 36500，或清理间隔不在 1..8760
- **THEN** 系统返回 400，不写入数据库

### Requirement: 迁入设置的环境变量导入

系统 SHALL 按现有一次性导入规则导入 `APP_NAME`、`COOKIE_NAME`、`TRUST_PROXY`、`TRUSTED_PROXIES`、`PUSH_QUEUE_MAX`、`PUSH_QUEUE_MAX_PER_USER` 与 10 项 `RETENTION_*` 同名环境变量：仅 HTTP 模式启动且库中缺少该 key 时导入，非法值告警忽略，`TRUST_PROXY=false` 时的 `TRUSTED_PROXIES` 可导入为未生效，队列上限组合非法时告警忽略并退回默认值。环境变量专属项 `QQ_ALLOWED_HOSTS`、数据库连接、主密钥、引导管理员、进程与部署拓扑及连接池参数 SHALL NOT 导入 `system_settings`。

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

- **WHEN** `APP_MODE=all` 且管理员 PATCH `trust_proxy` 为 true
- **THEN** 下一次受保护请求的客户端 IP 判定立即使用新值

#### Scenario: 拆分 worker 重载

- **WHEN** `APP_MODE=worker` 且管理员在其他进程修改数据保留天数
- **THEN** 本进程最多 60 秒后采用新值并在下一轮清理使用

#### Scenario: Cookie 改名使旧会话失效

- **WHEN** 管理员修改 `cookie_name` 后旧 Cookie 继续访问
- **THEN** 系统按未登录返回 401

#### Scenario: 修改清理间隔

- **WHEN** 管理员把 `retention_interval_hours` 从 24 改为 1
- **THEN** 清理调度在约 60 秒内按新间隔重新排期，不立即执行一次清理