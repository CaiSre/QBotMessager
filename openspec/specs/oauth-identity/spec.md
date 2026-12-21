# oauth-identity Specification

<!-- 基线证据：backend/src/auth/oauth.rs、backend/src/api/auth.rs、backend/src/api/admin.rs、backend/tests/auth_it.rs（HEAD 7930841） -->

## Purpose

通过 OAuth2 授权码流程完成第三方登录、注册、账号绑定与解绑，并保证邀请码、state、提供方与邮箱可信度校验不被绕过。

## Requirements

### Requirement: OAuth 提供方管理

仅 `owner` SHALL 可通过 `/api/admin/oauth-providers` 管理提供方；管理员与普通用户访问返回 403「仅所有者可操作」。`key` 必须为 1..64 个小写字母、数字、连字符或下划线；`display_name` 1..128；`client_id` 1..255；`client_secret` 1..512；授权、令牌与用户信息 URL 必填、不超过 512 字符且为 `https`（localhost、127.0.0.1、::1 可用 `http`），禁止用户信息、任一查询分隔符 `?` 与锚点 `#`（即使为空）；`scopes` 不超过 255；字段名 1..64。密钥 SHALL 加密保存，列表 SHALL 只返回掩码。

#### Scenario: 非 HTTPS 提供方地址

- **WHEN** 提供方 URL 使用非回环主机的 `http`
- **THEN** 系统拒绝保存

#### Scenario: GitHub 预设

- **WHEN** `key=github` 且 `use_github_preset=true`
- **THEN** 系统为空字段填入 GitHub 预设地址，且 `email_verified` 默认为 false

#### Scenario: 更新密钥

- **WHEN** PATCH 提交非空 `client_secret`
- **THEN** 系统加密替换旧密钥；空字符串表示清空

#### Scenario: 空查询或锚点

- **WHEN** 提供方 URL 以空 `?` 或 `#` 结尾
- **THEN** 系统拒绝保存

#### Scenario: 管理员访问提供方管理

- **WHEN** 管理员或普通用户请求 `/api/admin/oauth-providers`
- **THEN** 系统返回 403「仅所有者可操作」

### Requirement: prepare 阶段保存邀请码

`POST /api/auth/oauth/{provider_key}/prepare` SHALL 要求提供方存在且启用，否则返回 404。邀请码不超过 64 字符且只允许 `[A-Za-z0-9_-]`，否则返回 422。非空邀请码 SHALL 写入 `oauth_invite_pending` Cookie（HTTPS 下使用 `__Host-oauth_invite_pending`），值为 `{provider_key_hex}:{invite}`，属性为 `HttpOnly; SameSite=Lax; Path=/; Max-Age=600`，HTTPS 下同时包含 `Secure`；空邀请码 SHALL 清除该 Cookie（清理时同时覆盖 `__Host-` 与旧无前缀名）。邀请码 SHALL 不出现在跳转 URL 中。

#### Scenario: 保存邀请码

- **WHEN** 用户提交有效邀请码
- **THEN** 系统写入短时 HttpOnly Cookie 并返回 `{"ok":true}`

#### Scenario: 邀请码出现在 URL

- **WHEN** 回调 URL 携带 `invite_code`
- **THEN** 系统不读取该参数，只使用 Cookie 中的邀请码

#### Scenario: HTTPS 下使用 Host 前缀

- **WHEN** 公开地址或 `cookie_secure` 启用 HTTPS Cookie
- **THEN** 系统使用 `__Host-oauth_invite_pending` 且只读取该规范名

### Requirement: 启动授权流程

`GET /api/auth/oauth/{provider_key}/start` SHALL 要求提供方存在且启用（否则 404）、client secret 可解密（失败返回 503）且 `public_base_url` 已配置（缺失返回 503）。系统 SHALL 签发按 flow 隔离的 state、provider、可选 link 与邀请码临时 Cookie，随后 302 到授权地址；state 格式、Cookie 命名与清理、邀请码转存及已登录绑定边界见场景。

#### Scenario: 已登录绑定

- **WHEN** 已登录且 step-up 有效的用户启动 OAuth
- **THEN** 系统签发 link Cookie，并在回调中按绑定处理

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** 系统返回 503，不生成授权跳转

#### Scenario: 并行授权流程

- **WHEN** 同一浏览器同时启动两个提供方的授权流程
- **THEN** 两个 flow 的临时 Cookie 互不覆盖

#### Scenario: 提供方密钥无法解密

- **WHEN** 提供方 `client_secret` 密文无法解密
- **THEN** 系统返回 503「提供方密钥无法解密」

#### Scenario: HTTPS 临时 Cookie

- **WHEN** HTTPS 下启动授权流程
- **THEN** state、provider、link 与 invite Cookie 使用 `__Host-` 前缀并带 Secure

#### Scenario: 停用账号发起绑定

- **WHEN** 停用账号使用既有会话访问 `/start`
- **THEN** 系统返回 403「账号已停用」，不签发流程 Cookie

### Requirement: 回调校验 state 与提供方

回调 SHALL 对 state 做常量时间比较，并要求 `oauth_provider_{flow}` 与路径中的提供方 key 一致，否则返回 400「OAuth state 校验失败」。缺少授权码 SHALL 返回 400「缺少授权码」。提供方不存在或未启用 SHALL 返回 404；client secret 解密失败或公开地址缺失 SHALL 返回 503。令牌或用户信息请求非 2xx、格式非法 SHALL 返回 502「OAuth 登录失败…」。第三方用户 ID SHALL 只接受字符串或数字，其他类型视为非法并按 502 处理。GitHub SHALL 额外尝试获取 primary+verified 邮箱，失败不阻断流程。回调读取的临时 Cookie SHALL 只认当前规范名（HTTPS 下为 `__Host-` 前缀）。

#### Scenario: state 不匹配

- **WHEN** 回调 state 与 Cookie 不一致
- **THEN** 系统返回 400「OAuth state 校验失败」，并清理该 flow 的临时 Cookie

#### Scenario: 提供方不匹配

- **WHEN** 路径中的提供方与 Cookie 记录的提供方不一致
- **THEN** 系统返回 400，拒绝该流程

#### Scenario: 缺少授权码

- **WHEN** 回调没有 `code` 参数
- **THEN** 系统返回 400「缺少授权码」

#### Scenario: 第三方用户 ID 类型非法

- **WHEN** 用户信息中的 ID 是对象或数组
- **THEN** 系统按非法响应处理并返回 502

#### Scenario: 令牌或用户信息接口失败

- **WHEN** 令牌交换或用户信息请求返回非 2xx 或响应格式非法
- **THEN** 系统返回 502「OAuth 登录失败…」

#### Scenario: 提供方密钥无法解密

- **WHEN** 当前提供方密钥无法解密
- **THEN** 系统返回 503，不发起令牌交换

### Requirement: OAuth 登录、自动关联与注册

已有 `(provider, provider_user_id)` 身份 SHALL 直接登录对应用户。无身份但第三方邮箱匹配本地账号时，只有邮箱被可信验证才自动关联，否则返回 409 并提示改用密码登录。无本地账号时，必须同时满足注册入口开启（关闭返回 403）、邮箱可信验证（未验证返回 403）、flow 内存在有效邀请码，才能在同一事务内建号并绑定身份；邀请码校验失败按校验错误返回 400。停用账号 SHALL 返回 403「账号不可用」。登录成功 SHALL 创建会话、302 到 `/` 并清理当前 flow 的临时 Cookie。失败响应 SHALL 使用真实 HTTP 状态码与 `{"detail":"中文信息"}` JSON，不重定向到失败页。

#### Scenario: 已绑定身份

- **WHEN** 回调身份已存在且账号启用
- **THEN** 系统直接登录对应用户，创建会话并 302 到 `/`

#### Scenario: 邮箱未可信验证

- **WHEN** 第三方邮箱匹配本地账号但提供方或响应未标记邮箱已验证
- **THEN** 系统返回 409，不自动关联

#### Scenario: 新用户通过 OAuth 注册

- **WHEN** 注册入口开启、邮箱可信、邀请码有效且本地无账号
- **THEN** 系统原子创建用户与身份绑定，并占用邀请码名额

#### Scenario: 注册入口关闭

- **WHEN** 无本地账号且 `register_enabled=false`
- **THEN** 系统返回 403，不创建账号且不占用邀请码

#### Scenario: 停用账号

- **WHEN** 身份关联的本地账号状态为 `disabled`
- **THEN** 系统返回 403「账号不可用」

### Requirement: OAuth 绑定与解绑

已登录且带 link Cookie 的回调 SHALL 按绑定处理：若 link Cookie 存在但当前会话缺失或已失效，系统 SHALL 返回 401「登录状态已失效，请重新登录后再绑定第三方账号」，不得降级为登录或注册；当前用户停用返回 403。身份已绑定当前用户时提示「该账号已绑定，无需重复操作」，不换发会话；绑定其他用户时返回 409；未绑定则插入身份并审计 `auth.oauth.bind`，跳回 `/security?oauth=ok&message=绑定成功`，不换发会话。`GET /api/auth/oauth/identities` SHALL 返回当前用户的绑定列表。解绑 SHALL 要求 step-up；非本人绑定返回 404「绑定不存在」；若解绑后账号没有密码、没有 Passkey 且只剩这一条绑定，SHALL 返回 409 并提示先设置密码或通行密钥。

#### Scenario: 重复绑定

- **WHEN** 第三方身份已绑定当前用户
- **THEN** 系统提示「该账号已绑定，无需重复操作」，不新增身份

#### Scenario: 绑定他人身份

- **WHEN** 第三方身份已绑定其他用户
- **THEN** 系统返回 409

#### Scenario: 绑定会话已失效

- **WHEN** link Cookie 存在但会话 Cookie 缺失或对应会话已撤销/过期
- **THEN** 系统返回 401，不登录、不注册、不绑定第三方身份

#### Scenario: 解绑最后一个登录方式

- **WHEN** 账号无密码、无 Passkey 且只剩这一条 OAuth 绑定
- **THEN** 系统返回 409，拒绝解绑

### Requirement: 回调失败统一处理

OAuth 回调中的任何错误 SHALL 直接返回真实 HTTP 状态码与 `{"detail":"中文信息"}` JSON，不得 302 重定向到 `/oauth/failure`，也不得把内部错误细节写入 Location 或响应体。状态码映射 SHALL 至少覆盖：state/提供方不匹配或缺少授权码 400、提供方不存在 404、link 会话失效 401、账号停用/注册关闭/缺少邀请码等禁止访问 403、邮箱未可信或身份/邮箱冲突 409、邀请码或字段校验失败 400/422、令牌或用户信息上游失败 502、密钥无法解密或公开地址缺失 503。能解析 flow 时 SHALL 清理该 flow 的临时 Cookie（同时覆盖 `__Host-` 与旧名）；flow 不可解析时不下发清除指令以免误清其他并行流程。`/oauth/failure` 页面仅保留为静态兜底入口，不再由回调重定向进入。

#### Scenario: 令牌交换失败

- **WHEN** 令牌端点返回非 2xx
- **THEN** 系统返回 502 与 JSON `detail`，不泄漏上游响应细节，并清理该 flow 的临时 Cookie

#### Scenario: 校验类失败

- **WHEN** 回调 state 不匹配或缺少授权码
- **THEN** 系统分别返回 400 与中文 `detail` JSON

#### Scenario: 绑定会话失效

- **WHEN** link Cookie 存在但会话失效
- **THEN** 系统返回 401 与中文 `detail` JSON，不降级登录或注册

#### Scenario: 配置类失败

- **WHEN** 提供方密钥无法解密或公开地址缺失
- **THEN** 系统返回 503，不重定向到失败页

#### Scenario: 清理临时状态

- **WHEN** 回调失败且 flow 可解析
- **THEN** 系统删除该 flow 的 state、provider、link 与邀请码 Cookie（含旧无前缀名）

#### Scenario: 静态失败页

- **WHEN** 用户访问 `/oauth/failure`
- **THEN** 页面仅显示固定中文提示，不解析或渲染 URL 文本
