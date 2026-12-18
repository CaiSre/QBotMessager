# Spec Delta

## MODIFIED Requirements

### Requirement: 注册 begin

注册 begin SHALL 要求登录与有效 step-up。选项 SHALL 使用 `str(user_id)` 作为 user handle，算法限制为 EdDSA、ES256、RS256，attestation 为 none，resident key 为 preferred，UV 按设置取 required 或 preferred，超时 300 秒。系统 SHALL 签发按 flow 隔离的 challenge、user 与 state Cookie，属性为 `HttpOnly; SameSite=Lax; Path=/; Max-Age=300`，HTTPS 下使用 `__Host-` 前缀并带 `Secure`，HTTP 下使用原名；读取只认当前规范名，清理同时覆盖规范名与旧无前缀名。响应 JSON 返回 flow。

#### Scenario: 未完成 step-up

- **WHEN** 已登录但 step-up 已过期
- **THEN** 注册 begin 返回 403

#### Scenario: 生成注册选项

- **WHEN** 注册 begin 成功
- **THEN** 响应包含 challenge 选项与 16 字符 flow，三个临时 Cookie 有效期为 300 秒

#### Scenario: HTTPS 下临时 Cookie 前缀

- **WHEN** `cookie_secure=true` 或 `public_base_url` 以 `https://` 开头
- **THEN** challenge、user 与 state Cookie 名称均以 `__Host-` 开头并设置 Secure

### Requirement: 登录 begin

Passkey 登录 begin SHALL 不要求登录，SHALL 使用可发现凭据流程，`allowCredentials` 为空，并按设置要求 UV；签发的 challenge 与 state 临时 Cookie 命名与注册 begin 一致，HTTPS 下使用 `__Host-` 前缀。

#### Scenario: 未登录发起登录

- **WHEN** 未登录用户请求登录 begin
- **THEN** 系统返回挑战与 flow，不要求会话

#### Scenario: HTTPS 下登录临时 Cookie

- **WHEN** HTTPS 下发起 Passkey 登录
- **THEN** challenge 与 state Cookie 使用 `__Host-` 前缀并带 Secure

### Requirement: 登录 finish

登录 finish SHALL 读取 flow 对应的 challenge 与 state Cookie（只认当前规范名）；flow 缺失、非字符串或格式非法时返回 400「登录会话已过期，请重试」；Cookie 缺失时同样返回 400「登录会话已过期，请重试」。未绑定凭据返回 401「该 Passkey 未绑定」；challenge 不匹配返回 401「Passkey 校验失败：challenge 不匹配」；签名计数回退（当前与存储值任一大于 0 且当前不大于存储值）返回 401「Passkey 校验失败：签名计数回退，凭据可能已被复制」。账号不存在或停用返回 403「账号不可用」。成功 SHALL 回写签名计数、最后使用时间、设备类型与备份状态，审计 `auth.login_passkey`，创建会话并清理 Cookie；失败也 SHALL 清理当前 flow 的 ceremony Cookie（同时覆盖规范名与旧名）。

#### Scenario: 签名计数回退

- **WHEN** 认证器返回的签名计数不大于已存值且任一值大于 0
- **THEN** 系统拒绝登录并返回 401

#### Scenario: 登录成功

- **WHEN** 凭据签名有效且账号可用
- **THEN** 系统更新凭据状态、创建会话并清理临时 Cookie

#### Scenario: 登录失败

- **WHEN** challenge 不匹配或凭据未知
- **THEN** 系统返回 401，并仍清理该 flow 的 ceremony Cookie

#### Scenario: 登录 flow 非法

- **WHEN** finish 请求体缺少 flow 或 flow 非字符串/格式非法
- **THEN** 系统返回 400「登录会话已过期，请重试」，不返回通用反序列化 422
