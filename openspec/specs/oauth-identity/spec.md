# oauth-identity Specification

<!-- 基线证据：backend/src/auth/oauth.rs、backend/src/api/auth.rs、backend/src/api/admin.rs、backend/tests/auth_it.rs（HEAD 7930841） -->

## Purpose

通过 OAuth2 授权码流程完成第三方登录、注册、账号绑定与解绑，并保证邀请码、state、提供方与邮箱可信度校验不被绕过。

## Requirements

### Requirement: OAuth 提供方管理

超管 SHALL 通过 `/api/admin/oauth-providers` 管理提供方。`key` 必须为 1..64 个小写字母、数字、连字符或下划线；`display_name` 1..128；`client_id` 1..255；`client_secret` 1..512；授权、令牌与用户信息 URL 必填、不超过 512 字符且为 `https`（localhost、127.0.0.1、::1 可用 `http`），禁止用户信息、查询与锚点；`scopes` 不超过 255；字段名 1..64。密钥 SHALL 加密保存，列表 SHALL 只返回掩码。

#### Scenario: 非 HTTPS 提供方地址

- **WHEN** 提供方 URL 使用非回环主机的 `http`
- **THEN** 系统拒绝保存

#### Scenario: GitHub 预设

- **WHEN** `key=github` 且 `use_github_preset=true`
- **THEN** 系统为空字段填入 GitHub 预设地址，且 `email_verified` 默认为 false

#### Scenario: 更新密钥

- **WHEN** PATCH 提交非空 `client_secret`
- **THEN** 系统加密替换旧密钥；空字符串表示清空

### Requirement: prepare 阶段保存邀请码

`POST /api/auth/oauth/{provider_key}/prepare` SHALL 要求提供方存在且启用，否则返回 404。邀请码不超过 64 字符且只允许 `[A-Za-z0-9_-]`，否则返回 422。非空邀请码 SHALL 写入 `oauth_invite_pending` Cookie，值为 `{provider_key_hex}:{invite}`，属性为 `HttpOnly; SameSite=Lax; Path=/; Max-Age=600`；空邀请码 SHALL 清除该 Cookie。邀请码 SHALL 不出现在跳转 URL 中。

#### Scenario: 保存邀请码

- **WHEN** 用户提交有效邀请码
- **THEN** 系统写入短时 HttpOnly Cookie 并返回 `{"ok":true}`

#### Scenario: 邀请码出现在 URL

- **WHEN** 回调 URL 携带 `invite_code`
- **THEN** 系统不读取该参数，只使用 Cookie 中的邀请码

### Requirement: 启动授权流程

`GET /api/auth/oauth/{provider_key}/start` SHALL 要求提供方存在且启用、client secret 可解密，且 `public_base_url` 已配置，否则返回 404 或 503。state SHALL 为 `{flow16}.{state32}`，flow 为 8 随机字节小写十六进制，state 为 24 随机字节 base64url。系统 SHALL 签发按 flow 隔离的 state、provider、可选 link 与邀请码 Cookie，然后 302 到授权地址。已登录用户发起绑定但 step-up 过期时 SHALL 302 到 `/security?oauth=fail&message=请重新验证身份后再绑定第三方账号`。

#### Scenario: 已登录绑定

- **WHEN** 已登录且 step-up 有效的用户启动 OAuth
- **THEN** 系统签发 link Cookie，并在回调中按绑定处理

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** 系统返回 503，不生成授权跳转

#### Scenario: 并行授权流程

- **WHEN** 同一浏览器同时启动两个提供方的授权流程
- **THEN** 两个 flow 的临时 Cookie 互不覆盖

### Requirement: 回调校验 state 与提供方

回调 SHALL 对 state 做常量时间比较，并要求 `oauth_provider_{flow}` 与路径中的提供方 key 一致，否则失败。缺少授权码 SHALL 返回 400「缺少授权码」；令牌或用户信息请求非 2xx、格式非法 SHALL 返回 502「OAuth 登录失败…」。第三方用户 ID SHALL 只接受字符串或数字，其他类型视为非法。GitHub SHALL 额外尝试获取 primary+verified 邮箱，失败不阻断流程。

#### Scenario: state 不匹配

- **WHEN** 回调 state 与 Cookie 不一致
- **THEN** 系统拒绝该流程并跳转失败页

#### Scenario: 提供方不匹配

- **WHEN** 路径中的提供方与 Cookie 记录的提供方不一致
- **THEN** 系统拒绝该流程

#### Scenario: 第三方用户 ID 类型非法

- **WHEN** 用户信息中的 ID 是对象或数组
- **THEN** 系统按非法响应处理

### Requirement: OAuth 登录、自动关联与注册

已有 `(provider, provider_user_id)` 身份 SHALL 直接登录对应用户。无身份但第三方邮箱匹配本地账号时，只有邮箱被可信验证才自动关联，否则返回 409 并提示改用密码登录。无本地账号时，必须同时满足注册入口开启、邮箱可信验证、flow 内存在邀请码，才能在同一事务内建号并绑定身份；停用账号 SHALL 返回 403「账号不可用」。登录成功 SHALL 创建会话、302 到 `/` 并清理当前 flow 的临时 Cookie。

#### Scenario: 已绑定身份

- **WHEN** 回调身份已存在
- **THEN** 系统直接登录对应用户

#### Scenario: 邮箱未可信验证

- **WHEN** 第三方邮箱匹配本地账号但提供方或响应未标记邮箱已验证
- **THEN** 系统返回 409，不自动关联

#### Scenario: 新用户通过 OAuth 注册

- **WHEN** 注册入口开启、邮箱可信、邀请码有效且本地无账号
- **THEN** 系统原子创建用户与身份绑定，并占用邀请码名额

### Requirement: OAuth 绑定与解绑

已登录且带 link Cookie 的回调 SHALL 按绑定处理：身份已绑定当前用户时提示无需重复操作；绑定其他用户时返回 409；未绑定则插入身份并审计 `auth.oauth.bind`，跳回 `/security?oauth=ok&message=绑定成功`，不换发会话。`GET /api/auth/oauth/identities` SHALL 返回当前用户的绑定列表。解绑 SHALL 要求 step-up；非本人绑定返回 404「绑定不存在」；若解绑后账号没有密码、没有 Passkey 且只剩这一条绑定，SHALL 返回 409 并提示先设置密码或通行密钥。

#### Scenario: 重复绑定

- **WHEN** 第三方身份已绑定当前用户
- **THEN** 系统提示「该账号已绑定，无需重复操作」

#### Scenario: 绑定他人身份

- **WHEN** 第三方身份已绑定其他用户
- **THEN** 系统返回 409

#### Scenario: 解绑最后一个登录方式

- **WHEN** 账号无密码、无 Passkey 且只剩这一条 OAuth 绑定
- **THEN** 系统返回 409，拒绝解绑

### Requirement: 回调失败统一处理

回调中的任何错误 SHALL 302 到 `/oauth/failure?message=第三方登录失败，请稍后重试`，不把内部错误细节带进 URL；能解析 flow 时 SHALL 清理该 flow 的临时 Cookie。

#### Scenario: 令牌交换失败

- **WHEN** 令牌端点返回非 2xx
- **THEN** 用户被重定向到固定失败页，URL 不包含内部错误

#### Scenario: 清理临时状态

- **WHEN** 回调失败且 flow 可解析
- **THEN** 系统删除该 flow 的 state、provider、link 与邀请码 Cookie
