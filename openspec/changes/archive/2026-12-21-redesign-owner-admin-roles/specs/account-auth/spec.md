# Spec Delta

## MODIFIED Requirements

### Requirement: 会话 token 与 Cookie

会话 token SHALL 为 32 字节随机值的无填充 base64url 编码（43 字符），数据库只存其 SHA-256 十六进制。Cookie 名来自系统设置 `cookie_name`（默认 `sid`，1..64 位 RFC 6265 token 且禁止 `__Host-`/`__Secure-` 前缀），HTTPS 下使用 `__Host-{cookie_name}`；属性 SHALL 包含 `HttpOnly`、`SameSite=Lax`、`Path=/` 与 `Max-Age=ttl*3600`，HTTPS 下包含 `Secure`。读取只认当前规范名，不回退旧无前缀名；清理同时覆盖 `__Host-{cookie_name}` 与 `{cookie_name}`。修改 `cookie_name` SHALL 立即生效，旧名称 Cookie 不再被认证，现有登录用户需要重新登录。默认 TTL 为 72 小时，范围 1..8760 小时，修改只影响新登录。

#### Scenario: HTTPS 环境

- **WHEN** `cookie_secure=true` 或 `public_base_url` 以 `https://` 开头
- **THEN** 系统使用 `__Host-{cookie_name}` 并设置 `Secure`，且只读取该名称

#### Scenario: 修改会话 TTL

- **WHEN** 所有者修改 `session_ttl_hours`
- **THEN** 新登录使用新 TTL，已有会话保持原过期时间

#### Scenario: 使用自定义 Cookie 名

- **WHEN** 所有者把 `cookie_name` 改为 `qbot_sid`
- **THEN** 新会话写入并读取 `qbot_sid`（HTTPS 下为 `__Host-qbot_sid`），原 `sid` 不再被认证

#### Scenario: 修改 Cookie 名后旧会话失效

- **WHEN** 所有者修改 `cookie_name` 后浏览器继续携带旧名称 Cookie 请求受保护接口
- **THEN** 系统按未登录返回 401
