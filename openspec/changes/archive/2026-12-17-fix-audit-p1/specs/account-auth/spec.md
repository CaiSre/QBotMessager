# Spec Delta

## MODIFIED Requirements

### Requirement: 会话 token 与 Cookie

会话 token SHALL 为 32 字节随机值的无填充 base64url 编码（43 字符），数据库只存其 SHA-256 十六进制。Cookie 名默认 `sid`，HTTPS 下使用 `__Host-sid`；属性 SHALL 包含 `HttpOnly`、`SameSite=Lax`、`Path=/` 与 `Max-Age=ttl*3600`，HTTPS 下包含 `Secure`。读取只认当前规范名，不回退旧无前缀名；清理同时覆盖 `__Host-sid` 与旧 `sid`。默认 TTL 为 72 小时，范围 1..8760 小时，修改只影响新登录。

#### Scenario: HTTPS 环境

- **WHEN** `cookie_secure=true` 或 `public_base_url` 以 `https://` 开头
- **THEN** 系统使用 `__Host-sid` 并设置 `Secure`，且只读取该名称

#### Scenario: 修改会话 TTL

- **WHEN** 管理员修改 `session_ttl_hours`
- **THEN** 新登录使用新 TTL，已有会话保持原过期时间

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
