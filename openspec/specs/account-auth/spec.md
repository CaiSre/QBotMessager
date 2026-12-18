# account-auth Specification

<!-- 基线证据：backend/src/api/auth.rs、backend/src/auth/sessions.rs、passwords.rs、cookies.rs、backend/src/services/email_codes.rs、mail.rs、users.rs、backend/tests/auth_it.rs（HEAD 7930841） -->

## Purpose

管理本地账号的注册、登录、登出、会话、密码与邮箱验证码，并为修改安全信息等敏感操作提供 step-up 身份验证。

## Requirements

### Requirement: 认证请求与公开用户字段

认证接口 SHALL 把请求体限制为 64 KiB；JSON 解析失败返回 422，超过上限返回 400「请求体过大」。公开用户字段 SHALL 为 `id`、`email`、`name`、`role`、`status`、`has_password`；`/api/auth/me` 额外返回 `passkey_count` 与 `step_up_valid`。

#### Scenario: 请求体过大

- **WHEN** 认证请求体超过 64 KiB
- **THEN** 系统返回 400「请求体过大」

#### Scenario: JSON 解析失败

- **WHEN** 认证请求体不是合法 JSON
- **THEN** 系统返回 422

### Requirement: 提供登录方式元数据

`GET /api/auth/providers` SHALL 返回 `app_name`、`registration_enabled`、`password_enabled`（固定为 true）、`passkey_enabled`、`email_code_enabled`、`rp_id` 与 `oauth_providers`。`app_name` SHALL 来自系统设置 `app_name`，默认 `QBotMessager`；`passkey_enabled` SHALL 只在 RP ID 与 origin 都可解析时为 true。

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** `passkey_enabled` 为 false

#### Scenario: 已配置 OAuth 提供方

- **WHEN** 存在启用的 OAuth 提供方
- **THEN** 响应包含每个提供方的 `key` 与 `display_name`

#### Scenario: 返回应用名称

- **WHEN** 客户端读取 `/api/auth/providers`
- **THEN** 响应包含当前系统设置的 `app_name`，未配置时为 `QBotMessager`

### Requirement: 会话 token 与 Cookie

会话 token SHALL 为 32 字节随机值的无填充 base64url 编码（43 字符），数据库只存其 SHA-256 十六进制。Cookie 名来自系统设置 `cookie_name`（默认 `sid`，1..64 位 RFC 6265 token 且禁止 `__Host-`/`__Secure-` 前缀），HTTPS 下使用 `__Host-{cookie_name}`；属性 SHALL 包含 `HttpOnly`、`SameSite=Lax`、`Path=/` 与 `Max-Age=ttl*3600`，HTTPS 下包含 `Secure`。读取只认当前规范名，不回退旧无前缀名；清理同时覆盖 `__Host-{cookie_name}` 与 `{cookie_name}`。修改 `cookie_name` SHALL 立即生效，旧名称 Cookie 不再被认证，现有登录用户需要重新登录。默认 TTL 为 72 小时，范围 1..8760 小时，修改只影响新登录。

#### Scenario: HTTPS 环境

- **WHEN** `cookie_secure=true` 或 `public_base_url` 以 `https://` 开头
- **THEN** 系统使用 `__Host-{cookie_name}` 并设置 `Secure`，且只读取该名称

#### Scenario: 修改会话 TTL

- **WHEN** 管理员修改 `session_ttl_hours`
- **THEN** 新登录使用新 TTL，已有会话保持原过期时间

#### Scenario: 使用自定义 Cookie 名

- **WHEN** 管理员把 `cookie_name` 改为 `qbot_sid`
- **THEN** 新会话写入并读取 `qbot_sid`（HTTPS 下为 `__Host-qbot_sid`），原 `sid` 不再被认证

#### Scenario: 修改 Cookie 名后旧会话失效

- **WHEN** 管理员修改 `cookie_name` 后浏览器继续携带旧名称 Cookie 请求受保护接口
- **THEN** 系统按未登录返回 401

### Requirement: 会话有效期与停用账号

会话 SHALL 只在 `revoked_at IS NULL` 且 `expires_at > now` 时有效；缺失、过期或撤销均按未登录返回 401「未登录」。有效会话对应的账号不是 `active` 时 SHALL 返回 403「账号已停用」。创建会话与更新 `last_login_at` SHALL 在同一事务完成，User-Agent 按字符截断到 255，空串存 NULL。

#### Scenario: 会话过期

- **WHEN** 请求携带过期会话
- **THEN** 系统返回 401「未登录」

#### Scenario: 账号被停用

- **WHEN** 会话有效但账号状态为 `disabled`
- **THEN** 系统返回 403「账号已停用」

### Requirement: 登出

`POST /api/auth/logout` SHALL 撤销当前会话、清理当前与旧名 Cookie，并返回 `{"ok":true}`。

#### Scenario: 正常登出

- **WHEN** 已登录用户调用登出
- **THEN** 当前会话被撤销，后续请求按未登录处理

### Requirement: 登录

登录 SHALL 把账号去空白并转小写；含 `@` 时按邮箱查找，否则按用户名忽略大小写查找。空账号、长度超过 255 的账号、空密码或长度超过 256 的密码，均返回 422。未知账号、无密码账号与密码错误 SHALL 统一返回 401「用户名或密码错误」，并对未知/无密码账号执行等价 PBKDF2 计算以均衡时序。只有密码正确后才检查停用状态并返回 403。

#### Scenario: 密码错误

- **WHEN** 账号存在但密码错误
- **THEN** 系统返回 401「用户名或密码错误」

#### Scenario: 未知账号

- **WHEN** 账号不存在
- **THEN** 系统仍执行等价哈希计算并返回 401，不暴露账号是否存在

#### Scenario: 停用账号登录

- **WHEN** 账号密码正确但状态为 `disabled`
- **THEN** 系统返回 403「账号已停用」

### Requirement: 登录失败限速

登录失败 SHALL 同时按 `(IP, 账号)` 与 IP 两个维度计数，默认阈值分别为 5 次与 30 次，窗口 900 秒。回环或空 IP 只按组合维度计数。超限 SHALL 返回 429，文案包含剩余秒数，并带 `Retry-After`；成功登录只清除 `(IP, 账号)` 计数。

#### Scenario: 组合维度超限

- **WHEN** 同一 IP 对同一账号连续失败达到阈值
- **THEN** 系统返回 429 并带 `Retry-After`

#### Scenario: 成功登录

- **WHEN** 登录成功
- **THEN** 系统清除该 `(IP, 账号)` 的失败计数，保留 IP 维度计数

### Requirement: 注册开关与字段校验

注册默认关闭；关闭时 SHALL 返回 403「注册入口已关闭」，且不消耗邀请码。字段校验 SHALL 先于开关检查：邮箱需规范化并符合格式，密码长度必须为 8 到 256 个字符，用户名不超过 128 字符且拒绝 Unicode `Cf` 不可见字符，邀请码 1..64 字符。

#### Scenario: 注册关闭

- **WHEN** `register_enabled=false`
- **THEN** 系统返回 403，邀请码使用次数不变

#### Scenario: 非法用户名

- **WHEN** 用户名包含 Unicode `Cf` 不可见字符
- **THEN** 系统返回 422

### Requirement: 邀请码核销

注册 SHALL 校验邀请码存在、未撤销、未过期、未用尽且邮箱匹配；失败 SHALL 返回对应的中文 400。名额占用与建号 SHALL 在同一事务内通过条件更新原子完成，并发注册不得突破 `max_uses`。邮件服务已配置时，注册还必须提供 `register` 用途验证码。

#### Scenario: 邀请码用尽

- **WHEN** 邀请码的 `used_count` 已达到 `max_uses`
- **THEN** 系统返回 400 并拒绝注册

#### Scenario: 并发核销

- **WHEN** 两个注册请求同时使用最后一个名额
- **THEN** 只有一个成功，另一个返回邀请码不可用

### Requirement: 唯一性与默认用户名

邮箱冲突 SHALL 返回 409「该邮箱已注册」；用户名忽略大小写冲突 SHALL 返回 409「该用户名已被使用」。用户名为空时 SHALL 以邮箱前缀生成，冲突时追加 `-2`、`-3` 等后缀，总长不超过 128。新用户固定为 `role=user`、`status=active`，注册成功后立即创建会话。

#### Scenario: 邮箱重复

- **WHEN** 注册邮箱已存在
- **THEN** 系统返回 409「该邮箱已注册」

#### Scenario: 自动生成用户名

- **WHEN** 注册未提供用户名
- **THEN** 系统使用邮箱前缀生成唯一用户名

### Requirement: 密码哈希

密码派生使用 PBKDF2-HMAC-SHA256，默认 600000 轮、16 字节 salt、32 字节摘要，格式为 `pbkdf2_sha256$rounds$base64(salt)$base64(digest)`。校验 SHALL 使用常量时间比较，轮数从字符串读取并限制不超过 2,000,000；并发派生上限为 4，且通过阻塞线程池执行。

#### Scenario: 校验密码

- **WHEN** 用户提交密码
- **THEN** 系统按存储的轮数与 salt 重新计算并常量时间比较

#### Scenario: 并发哈希

- **WHEN** 同时有超过 4 个密码哈希请求
- **THEN** 系统按上限排队，不阻塞异步运行时

### Requirement: step-up 身份验证

step-up 窗口 SHALL 为 10 分钟。新登录会话创建时 `verified_at` SHALL 初始化为当前时间，因此登录后 10 分钟内可执行敏感操作。`POST /api/auth/me/verify` SHALL 只接受当前密码，成功后刷新当前会话的 `verified_at` 并返回 `{"ok":true}`。验证 SHALL 按 `(IP, "stepup:<email>")` 限速，超限返回 429「验证过于频繁」；无密码账号 SHALL 返回 400 并提示先设置密码。窗口过期后的敏感操作 SHALL 返回 403「请重新验证身份后再操作」。

#### Scenario: 新登录会话

- **WHEN** 用户完成密码、Passkey 或 OAuth 登录并创建新会话
- **THEN** 新会话的 `verified_at` 初始化为登录时间，10 分钟内 step-up 有效

#### Scenario: 验证成功

- **WHEN** 用户提交正确的当前密码
- **THEN** 当前会话进入 10 分钟 step-up 窗口

#### Scenario: 窗口过期

- **WHEN** 距上次验证超过 10 分钟
- **THEN** 敏感写操作返回 403

#### Scenario: 无密码账号

- **WHEN** 无密码账号调用 step-up 验证
- **THEN** 系统返回 400 并提示先设置密码

### Requirement: 修改密码、邮箱与重置密码

已有密码的账号修改密码时必须校验当前密码且新旧不能相同；无密码账号 SHALL 必须提供 `set_password` 验证码且邮件已配置。成功后 SHALL 撤销除当前会话外的其他会话。修改邮箱 SHALL 先拒绝与当前邮箱相同的地址（返回 422），且不得写入验证码、审计记录或调用 `mark_verified`；随后校验当前密码与新邮箱 `change_email` 验证码，新邮箱必须唯一，成功后撤销其他会话并刷新 step-up。重置密码要求邮件已配置，对未知账号、停用账号、格式非法或错误验证码统一返回 400「验证码错误或已过期」，成功后撤销该用户全部会话。

#### Scenario: 修改密码

- **WHEN** 当前密码正确且新密码不同
- **THEN** 系统更新哈希并撤销其他会话

#### Scenario: 无密码账号设置首个密码

- **WHEN** 无密码账号提交有效的 `set_password` 验证码与新密码
- **THEN** 系统设置密码，且该操作要求 step-up

#### Scenario: 修改为相同邮箱

- **WHEN** 用户提交的新邮箱与当前邮箱相同
- **THEN** 系统返回 422，不跳过验证码校验且不产生验证码或审计副作用

#### Scenario: 重置密码

- **WHEN** 用户提交有效 `reset_password` 验证码与新密码
- **THEN** 系统更新密码并撤销该用户全部会话

#### Scenario: 重置密码验证码格式非法

- **WHEN** 用户提交格式非法的重置密码验证码
- **THEN** 系统与错误验证码走同一出口，返回 400「验证码错误或已过期」

### Requirement: 邮箱验证码

邮箱验证码 SHALL 为 6 位数字，只存 PBKDF2 哈希。用途 SHALL 包括 `register`、`reset_password`、`set_password`、`change_email`；公开发码接口只接受前两种。同一 `(email, purpose)` 同时只有最新一条有效，新码签发即作废旧码；冷却 SHALL 按该 `(email, purpose)` 的全部签发记录（含已消费记录）计算，防止消费验证码后立即重发绕过重发间隔；重发间隔默认 60 秒，同邮箱同用途每小时默认 5 次，同来源 IP 每小时默认 30 次。所有发码入口（包括 `/api/auth/me/password-code`）SHALL 使用来源 IP 发码限速器；超限 SHALL 返回 429 并带 `Retry-After`。单条验证码最多允许 5 次失败尝试，成功或尝试用尽后立即作废。邮件发送失败时，系统 SHALL 删除刚签发的未消费记录，作为冷却与小时配额的显式例外允许立即重试。

#### Scenario: 重发验证码

- **WHEN** 在冷却时间内再次请求同一邮箱同一用途
- **THEN** 系统返回 429 并带 `Retry-After`

#### Scenario: 已消费记录仍计入冷却

- **WHEN** 用户刚消费验证码后立即请求同一邮箱同一用途的新验证码
- **THEN** 系统仍按该已消费记录计算冷却并返回 429

#### Scenario: 验证码尝试用尽

- **WHEN** 单条验证码失败达到 5 次
- **THEN** 该验证码立即作废，后续提交返回 400

#### Scenario: 邮箱未注册

- **WHEN** 对未注册邮箱请求重置密码验证码
- **THEN** 系统静默返回 200，但冷却与配额判定与真实路径一致

#### Scenario: 邮件服务未配置

- **WHEN** 需要发码但 SMTP 未配置
- **THEN** 系统返回 503「邮件服务未配置」

#### Scenario: 邮件发送失败

- **WHEN** SMTP 发送失败
- **THEN** 系统删除刚签发的未消费验证码，允许用户立即重试且不受刚才的冷却阻塞
