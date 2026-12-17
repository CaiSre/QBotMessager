# passkey-auth Specification

<!-- 基线证据：backend/src/auth/passkey.rs、backend/src/api/auth.rs、backend/tests/auth_it.rs（HEAD 7930841） -->

## Purpose

通过 WebAuthn 支持通行密钥注册、登录与凭据管理，并在账号没有其他登录方式时阻止删除最后一条凭据。

## Requirements

### Requirement: Passkey 启用条件

RP ID SHALL 优先取运行期设置 `rp_id`，留空时取 `public_base_url` 的主机名（去掉 IPv6 方括号）；origin SHALL 只取 `public_base_url` 并去掉尾斜杠，不得回退请求 Host。`public_base_url` 缺失时 `passkey_enabled` 为 false，注册或登录 begin 返回 503。`rp_name` 默认 `QBotMessager`，`passkey_require_uv` 默认 true。

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** 系统关闭 Passkey 登录并拒绝 begin 请求

#### Scenario: 自定义 RP ID

- **WHEN** 运行期设置提供了非空 `rp_id`
- **THEN** 系统使用该值而不是从公开地址推导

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

### Requirement: 注册 finish

注册 finish SHALL 要求登录与有效 step-up，并校验 flow、challenge Cookie、user Cookie 与当前用户一致；不满足时返回 400「注册会话已过期，请重试」。凭据必须是 JSON 对象；challenge 不匹配返回 400「Passkey 校验失败：challenge 不匹配」；凭据已存在返回 409「该 Passkey 已绑定」。成功 SHALL 保存 credential ID、COSE 公钥、签名计数、AAGUID、transports、设备类型、备份状态、UV 状态、注册策略与标签，标签默认「通行密钥」并按字符截断到 64。

#### Scenario: 临时会话过期

- **WHEN** challenge 或 state Cookie 缺失
- **THEN** 系统返回 400「注册会话已过期，请重试」

#### Scenario: 重复注册

- **WHEN** 同一 credential ID 已存在
- **THEN** 系统返回 409「该 Passkey 已绑定」

#### Scenario: 注册成功

- **WHEN** 凭据校验通过
- **THEN** 系统保存凭据、清理当前 flow 的 Cookie，并审计 `auth.passkey.add`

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

### Requirement: 凭据列表与删除

`GET /api/auth/passkey` SHALL 返回当前用户凭据的 `id`、`label`、`device_type`、`backed_up`、`created_at` 与 `last_used_at`。删除 SHALL 要求登录与有效 step-up，且凭据必须属于当前用户，否则返回 404「凭证不存在」。若删除后账号没有密码、没有其他 Passkey 且没有 OAuth 绑定，SHALL 返回 409 并提示先设置密码或绑定第三方账号。

#### Scenario: 删除他人凭据

- **WHEN** 用户尝试删除不属于自己的 credential ID
- **THEN** 系统返回 404「凭证不存在」

#### Scenario: 删除最后登录方式

- **WHEN** 账号无密码、无其他 Passkey 且无 OAuth 绑定
- **THEN** 系统返回 409，拒绝删除

#### Scenario: 删除成功

- **WHEN** 删除后仍有其他登录方式
- **THEN** 系统删除凭据并审计 `auth.passkey.delete`
