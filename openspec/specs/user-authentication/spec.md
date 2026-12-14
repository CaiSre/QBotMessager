# user-authentication Specification

## Purpose

让用户通过密码、OAuth2 授权码或 WebAuthn 通行密钥登录，签发统一会话，并对高风险操作执行近期身份验证。

## Requirements

### Requirement: 密码登录
系统 SHALL 允许使用用户名或邮箱加密码登录；用户名比较忽略大小写，邮箱先去除首尾空白再转小写。账号不存在、账号无密码和密码错误 MUST 返回同一错误，避免枚举账号。

证据：`backend/src/api/auth.rs:534-591`、`backend/src/services/users.rs:374-452`、`backend/src/services/throttle.rs:232-264`。

#### Scenario: 登录成功
- **WHEN** 用户名或邮箱与密码正确
- **THEN** 返回用户公开字段、下发会话 Cookie，并更新最后登录时间

#### Scenario: 凭据失败
- **WHEN** 账号不存在、账号无密码或密码错误
- **THEN** 返回 401「用户名或密码错误」

#### Scenario: 登录限速
- **WHEN** 同一 IP 与账号在 900 秒内失败达到 5 次
- **THEN** 返回 429 并携带 `Retry-After`

### Requirement: 密码存储策略
系统 MUST 仅接受 8 到 256 字符的密码，并使用 PBKDF2-HMAC-SHA256 存储，默认 600000 轮、16 字节 salt、32 字节 digest，格式为 `pbkdf2_sha256$rounds$salt$digest`。校验历史哈希时轮数上限 MUST 为 2000000；哈希计算 MUST 在阻塞线程池执行并受进程级并发限制。

证据：`backend/src/auth/passwords.rs:27-134`、`backend/src/services/users.rs:119-128`。

#### Scenario: 长度非法
- **WHEN** 新密码少于 8 字符或多于 256 字符
- **THEN** 返回 422「密码长度需在 8 到 256 位之间」

#### Scenario: 哈希损坏
- **WHEN** 存储的哈希格式非法或轮数为 0
- **THEN** 密码校验失败

### Requirement: 会话签发与 Cookie
登录、注册、OAuth 或通行密钥成功后，系统 MUST 生成 32 字节随机 token，库内只存 SHA-256 哈希，并下发 `HttpOnly; SameSite=Lax; Path=/` 的会话 Cookie。`Secure` MUST 由配置与 HTTPS 决定；HTTPS 下 Cookie 名 MUST 使用 `__Host-` 前缀且不设置 Domain。

证据：`backend/src/auth/sessions.rs:58-171`、`backend/src/state.rs:130-133`。

#### Scenario: 创建会话
- **WHEN** 任一登录方式成功
- **THEN** 下发会话 Cookie，数据库只保存 token 哈希

#### Scenario: 安全 Cookie
- **WHEN** 站点启用安全 Cookie 或请求通过 HTTPS
- **THEN** Cookie 带 `Secure`，名称为 `__Host-sid`

### Requirement: 会话失效
会话 MUST 在过期、撤销或所属账号停用后失效；登出 MUST 撤销当前 token 并清理 Cookie。停用账号的既有会话 MUST 在后续请求中立即被拒绝，无需等待自然过期。

证据：`backend/src/auth/sessions.rs:173-218`、`backend/src/services/users.rs:489-497`、`backend/tests/auth_it.rs:659-774`。

#### Scenario: 过期或撤销
- **WHEN** 会话已过期或 `revoked_at` 非空
- **THEN** 受保护接口返回 401「未登录」

#### Scenario: 账号停用
- **WHEN** 会话所属账号已停用
- **THEN** 返回 403「账号已停用」

#### Scenario: 登出
- **WHEN** 调用登出
- **THEN** 撤销当前会话、清理 Cookie 并返回 `{"ok":true}`

### Requirement: Step-up 时间窗
高风险操作 MUST 要求当前会话在最近 10 分钟内完成过身份验证；`verified_at` 为空或恰好超过 10 分钟 MUST 视为过期。密码、注册、OAuth 与通行密钥登录创建的新会话 MUST 在创建时视为已验证。`POST /api/auth/me/verify` 在当前密码正确时 MUST 刷新该时间。

证据：`backend/src/auth/sessions.rs:49-52,201-235`、`backend/src/api/auth.rs:251-274`。

#### Scenario: 窗口有效
- **WHEN** `verified_at` 距当前不超过 10 分钟
- **THEN** 允许执行敏感操作

#### Scenario: 窗口过期
- **WHEN** `verified_at` 超过 10 分钟
- **THEN** 返回 403「请重新验证身份后再操作」

#### Scenario: 重新验证
- **WHEN** 当前密码正确
- **THEN** 刷新当前会话的 `verified_at`

### Requirement: OAuth 授权起点
OAuth 登录 MUST 先通过 `prepare` 将邀请码写入与提供方绑定的短时 HttpOnly Cookie，再由 `start` 从该 Cookie 读取并清除；邀请码 MUST NOT 出现在授权 URL 中。`start` MUST 生成一次性 state 并跳转到提供方授权地址。

证据：`backend/src/api/auth.rs:680-785`、`backend/src/auth/oauth.rs:30-153`。

#### Scenario: 准备邀请码
- **WHEN** `prepare` 收到有效邀请码
- **THEN** 写入 pending Cookie；空邀请码则清除 pending

#### Scenario: 跨提供方隔离
- **WHEN** 为提供方 A 准备的邀请码用于提供方 B
- **THEN** 邀请码不生效

#### Scenario: 跳转授权
- **WHEN** 调用 `start`
- **THEN** 302 跳转到授权地址，state 与临时 Cookie 有效期均为 600 秒

### Requirement: OAuth 回调与建号
回调 MUST 常量时间校验 state、提供方 Cookie 与路径 key，并要求授权码非空。已有身份 MUST 直接登录；无身份但邮箱命中本地账号时，仅当提供方配置信任邮箱且本次响应声明邮箱已验证才允许自动关联。新账号 MUST 同时满足注册开启、可信已验证邮箱和有效邀请码，角色固定为 `user`。

证据：`backend/src/api/auth.rs:787-1122`、`backend/src/auth/oauth.rs:170-338`、`backend/src/api/admin.rs:2321`。

#### Scenario: 已有身份登录
- **WHEN** OAuth 身份已绑定本地用户
- **THEN** 登录该用户并下发会话

#### Scenario: 可信邮箱自动关联
- **WHEN** 提供方邮箱可信、响应声明已验证且命中本地账号
- **THEN** 绑定身份并登录原账号

#### Scenario: 新账号创建
- **WHEN** 注册开启、邮箱可信已验证且邀请码有效
- **THEN** 同事务建号并绑定身份；缺少任一条件则不建号

#### Scenario: 校验失败
- **WHEN** state、提供方或授权码校验失败
- **THEN** 302 跳转失败页，不签发会话

### Requirement: OAuth 解绑保护
解绑 OAuth 身份 MUST 要求 step-up，并 MUST 保证账号仍保留密码、通行密钥或其他 OAuth 身份中的至少一种，否则 MUST 拒绝。绑定同一身份到其他用户 MUST 被拒绝。

证据：`backend/src/api/auth.rs:1124-1199`、`backend/tests/auth_it.rs:3323-3670`。

#### Scenario: 最后登录方式
- **WHEN** 解绑后账号没有任何登录方式
- **THEN** 返回 409「解绑后账号将没有任何登录方式」

#### Scenario: 他人身份
- **WHEN** 解绑不属于当前用户的身份
- **THEN** 返回 404「绑定不存在」

#### Scenario: 重复绑定
- **WHEN** 身份已绑定当前用户
- **THEN** 提示该账号已绑定，无需重复操作

### Requirement: 通行密钥注册
Passkey 注册 MUST 要求登录且 step-up 有效，使用用户 ID 的 UTF-8 字节作为 user handle，支持 EdDSA、ES256、RS256，attestation 为 none，resident key 为 preferred。挑战与流程 Cookie MUST 按 flow 隔离并在 300 秒后过期；凭据 ID 已存在时 MUST 拒绝。

证据：`backend/src/api/auth.rs:1226-1359,1824-1966`、`backend/src/auth/passkey.rs:88-219`。

#### Scenario: 注册成功
- **WHEN** 浏览器完成 attestation 且校验通过
- **THEN** 保存凭据公钥、签名计数、UV 结果与备份状态

#### Scenario: 凭据重复
- **WHEN** 凭据 ID 已存在
- **THEN** 返回 409「该 Passkey 已绑定」

#### Scenario: 流程过期
- **WHEN** flow、挑战 Cookie 缺失或用户不匹配
- **THEN** 返回 400「注册会话已过期，请重试」

### Requirement: 通行密钥登录与 UV
Passkey 登录起点 MUST 允许匿名并使用可发现凭据；完成时必须校验 challenge、签名与签名计数回退。`passkey_require_uv=true` 时注册与登录 MUST 要求 UV；为 false 时新注册使用 preferred，但历史注册为 required 的凭据登录仍 MUST 强制 UV。

证据：`backend/src/auth/passkey.rs:221-398`、`backend/src/api/auth.rs:1413-1597`、`backend/src/services/runtime_settings.rs:333-344`。

#### Scenario: 登录成功
- **WHEN** 凭据、挑战与签名均有效
- **THEN** 更新签名计数与使用时间并创建会话

#### Scenario: 计数回退
- **WHEN** 签名计数小于已保存值
- **THEN** 返回 401「凭据可能已被复制」

#### Scenario: UV 继承
- **WHEN** 设置已关闭但凭据注册策略为 required
- **THEN** 该凭据登录仍要求 UV

### Requirement: 匿名接口边界
`/api/auth` MUST 按各 handler 单独决定是否允许匿名。提供方列表、发码、重置密码、登录、登出、注册、OAuth prepare/start/callback 与 Passkey 登录 MUST 允许匿名；资料、身份与通行密钥管理接口 MUST 要求有效会话。

证据：`backend/src/api/auth.rs:41-86,1601-1619`、`backend/tests/auth_it.rs:485-553`。

#### Scenario: 匿名调用
- **WHEN** 未带会话调用登录或发码
- **THEN** 正常执行，并受邀请码、注册开关与限流约束

#### Scenario: 受保护接口
- **WHEN** 未带会话访问 `/me` 或身份/通行密钥管理
- **THEN** 返回 401「未登录」

#### Scenario: 无会话登出
- **WHEN** 未带会话调用登出
- **THEN** 仍返回 200 并清理 Cookie
