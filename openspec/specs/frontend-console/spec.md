# frontend-console Specification

<!-- 基线证据：web/app/**、web/lib/api.ts、hooks.ts、stepup.ts、swr.ts、web/next.config.ts、backend/src/web.rs（HEAD 7930841） -->

## Purpose

定义静态导出的控制台页面、登录重定向、API 与 SWR 客户端契约、step-up 重试、缓存清理，以及浏览器直接访问 `/api` 与 `/webhook` 的约束。

## Requirements

### Requirement: 页面与导航

`/` SHALL 在客户端重定向到 `/dashboard`。控制台页面 SHALL 包括 `/dashboard`、`/bots`、`/debug`、`/logs`、`/security`、`/account`；超管额外包括 `/plugins`、`/users`、`/audit`、`/settings`。公共页面 SHALL 包括 `/login`、`/register`、`/forgot-password`、`/oauth/failure`。普通用户导航不得显示管理项。

#### Scenario: 根路径

- **WHEN** 用户访问 `/`
- **THEN** 浏览器跳转到 `/dashboard`

#### Scenario: 普通用户导航

- **WHEN** `user` 角色登录
- **THEN** 导航只显示六项普通控制台页面

#### Scenario: 超管导航

- **WHEN** `super_admin` 登录
- **THEN** 导航额外显示插件、用户、审计与设置

### Requirement: 控制台登录守卫与登出

控制台布局 SHALL 在挂载时请求 `/api/auth/me`；401 SHALL 先调用 `clearApiCache()` 清空 SWR 缓存再替换到 `/login`；其他错误 SHALL 显示重试。登出 SHALL POST `/api/auth/logout`，即使返回 401 也视为成功，随后清空 SWR 缓存并跳转登录；登出失败 SHALL 提示并仍清理缓存。

#### Scenario: 会话失效

- **WHEN** 控制台加载时 `/api/auth/me` 返回 401
- **THEN** 客户端清空全部缓存并跳转到 `/login`

#### Scenario: 登出

- **WHEN** 用户点击退出登录
- **THEN** 当前会话被撤销，缓存被清空，页面回到登录页

### Requirement: API 客户端契约

`api<T>()` SHALL 使用 `credentials: "include"` 与 `cache: "no-store"`，有 JSON 请求体时自动设置 `Content-Type: application/json`。默认超时 20 秒，超时抛出 `ApiError(408, "请求超时，请稍后重试")`；网络异常抛出 `ApiError(0, "网络异常，无法连接服务")`。非 2xx SHALL 优先取响应 `detail`；响应状态为 408 或 504 且没有 `detail` 时 SHALL 使用 `请求超时，请稍后重试`，其他无 `detail` 情况使用 `请求失败（HTTP n）`。

#### Scenario: 请求超时

- **WHEN** 请求超过 20 秒未完成
- **THEN** 客户端抛出 408 与中文提示

#### Scenario: 服务端超时无 detail

- **WHEN** 响应状态为 408 或 504 且响应体没有 `detail`
- **THEN** 客户端抛出对应状态与「请求超时，请稍后重试」

#### Scenario: 网络断开

- **WHEN** 浏览器无法连接服务
- **THEN** 客户端抛出状态 0 与「网络异常，无法连接服务」

#### Scenario: 服务端错误

- **WHEN** 响应非 2xx 且包含 `detail`
- **THEN** 客户端使用该 `detail` 作为错误信息

### Requirement: SWR 数据获取

`useApi<T>()` SHALL 基于 SWR 对路径去重，启用 `keepPreviousData`，不聚焦重验证，失败不自动重试。请求返回 401 时 SHALL 清空 SWR 缓存并跳转 `/login`。

#### Scenario: 页面切换

- **WHEN** 同一路径的多个组件同时请求
- **THEN** SWR 只发起一次请求

#### Scenario: 401

- **WHEN** SWR 请求返回 401
- **THEN** 客户端清空缓存并跳转登录

### Requirement: 缓存清理时机

`clearApiCache()` SHALL 清空全部 SWR 缓存，并在登录成功、登出成功与控制台确认会话失效（`/api/auth/me` 或 SWR 返回 401）时调用，避免共享浏览器读到上一账号的数据。

#### Scenario: 登录成功

- **WHEN** 密码或 Passkey 登录成功
- **THEN** 客户端清空旧缓存后再进入控制台

#### Scenario: 登出成功

- **WHEN** 登出接口成功或返回 401
- **THEN** 客户端清空全部缓存

#### Scenario: 控制台会话失效

- **WHEN** 控制台布局请求 `/api/auth/me` 返回 401
- **THEN** 客户端先清空全部缓存再跳转登录

### Requirement: Step-up 客户端流程

客户端 SHALL 只在响应 403 且 `detail` 包含「请重新验证身份」时触发 step-up；验证成功后只重试原操作一次，其他 403 直接报错。弹窗 SHALL 提交 `POST /api/auth/me/verify`，成功后刷新 `/api/auth/me`；无密码账号 SHALL 提供重新登录入口。安全设置、插件、用户与系统设置页的敏感写操作 SHALL 使用该流程；个人中心为无密码账号设置首个密码 SHALL 使用该流程。安全设置页绑定第三方账号前，因整页跳转无法捕获 403，SHALL 在跳转前显式完成 step-up 预检；超管编辑自己时只提交 `name`，不携带 `role`/`status`。

#### Scenario: 触发 step-up

- **WHEN** 敏感写操作返回 403 且提示重新验证
- **THEN** 客户端弹出验证框，成功后只重试一次

#### Scenario: 其他 403

- **WHEN** 403 的 `detail` 不是重新验证提示
- **THEN** 客户端直接展示错误，不弹验证框

#### Scenario: 绑定第三方账号前预检

- **WHEN** 安全设置页在 step-up 失效时点击绑定
- **THEN** 客户端先弹出并完成 step-up 验证，通过后才整页跳转到 OAuth 授权入口

#### Scenario: 无密码账号设置首个密码

- **WHEN** 无密码账号在个人中心设置首个密码
- **THEN** 客户端通过 step-up 流程提交敏感操作

#### Scenario: 超管编辑自己

- **WHEN** 超管编辑自己的用户信息
- **THEN** 请求体只包含 `name`，不包含角色与状态

### Requirement: 关键页面流程

登录页 SHALL 支持密码登录、在浏览器支持且 `passkey_enabled` 时展示通行密钥，以及先 `POST /api/auth/oauth/{key}/prepare` 再整页跳转 `/start`。注册页 SHALL 收集邀请码、邮箱、密码与可选邮箱验证码；忘记密码页 SHALL 先请求 `reset_password` 验证码，再提交 `/api/auth/password/reset`。安全页 SHALL 只识别固定结果码 `oauth=ok|fail`，不渲染 URL 中的任意文本，并只对固定白名单文案（如「该账号已绑定，无需重复操作」「请重新验证身份后再绑定第三方账号」）展示对应提示，其他文案回退通用失败提示。`/oauth/failure`  SHALL 仅作为静态兜底页展示固定提示，不再由 OAuth 回调重定向进入。调试页 SHALL 直接 `fetch("/webhook/{hookType}")` 并展示状态码、耗时与响应体。

#### Scenario: OAuth 登录

- **WHEN** 用户选择第三方登录并填写邀请码
- **THEN** 客户端先 prepare，再跳转授权入口

#### Scenario: 忘记密码

- **WHEN** 用户提交邮箱并获取验证码
- **THEN** 客户端使用 `reset_password` 用途发码，再提交新密码

#### Scenario: 推送调试

- **WHEN** 用户在调试页发送 Webhook
- **THEN** 浏览器直接 POST `/webhook/{hookType}` 并展示原始响应

#### Scenario: 白名单 OAuth 提示

- **WHEN** 安全页回跳携带 `oauth=fail` 与白名单文案「该账号已绑定，无需重复操作」
- **THEN** 页面按固定白名单展示该提示；未在白名单的 `message` 一律忽略并展示通用提示

### Requirement: 概览页消息投递术语

概览页面向用户的消息投递统计区块 SHALL 使用「消息投递」作为展示名称，并且 SHALL 不再向用户展示「业务投递」。

#### Scenario: 查看概览页

- **WHEN** 用户打开概览页
- **THEN** 页面描述和消息投递统计区块使用「消息投递」表述

### Requirement: 最近失败展示消息来源

概览页最近失败表格 SHALL 在时间列后展示消息来源列，并 SHALL 显示每条失败记录的推送来源。

#### Scenario: 查看最近失败

- **WHEN** 概览页存在失败记录
- **THEN** 最近失败表格的列顺序为时间、消息来源、后续既有列

#### Scenario: 消息来源为空

- **WHEN** 失败记录没有推送来源
- **THEN** 消息来源列显示「未设置」

### Requirement: 静态导出约束

前端 SHALL 使用 `output: "export"`，不得使用 Next 的 headers、rewrites 或服务端 API。数据请求 SHALL 由浏览器直接访问 `/api/*`，推送调试直接访问 `/webhook/*`。控制台页面 SHALL 全部为客户端组件；安全头与 CSP 由 Rust 服务注入。生产构建 SHALL 移除 `console.*` 但保留 `console.error`。

#### Scenario: 构建

- **WHEN** 执行生产构建
- **THEN** 产物为静态文件并导出到 `web/out`

#### Scenario: 安全头

- **WHEN** 浏览器加载页面
- **THEN** 安全头与 CSP 来自 Rust 服务，而不是 Next 配置

### Requirement: 推送调试入口术语

控制台侧边栏、推送调试页标题以及指向该页的用户可见提示 SHALL 统一使用「推送调试」，不得向用户展示「消息调试」。

#### Scenario: 查看侧边栏

- **WHEN** 用户打开控制台侧边栏
- **THEN** 调试入口显示为「推送调试」

#### Scenario: 打开调试页

- **WHEN** 用户进入 `/debug`
- **THEN** 页面标题显示为「推送调试」

### Requirement: 插件管理页面文案

插件管理页 SHALL 说明页面同时管理内置插件与自定义插件；内置插件描述 SHALL 与通道可配置的 QQ / 微信投递能力一致，不得暗示仅支持 QQ 投递。

#### Scenario: 查看插件管理页

- **WHEN** 超级管理员打开插件管理页
- **THEN** 页面说明同时覆盖内置插件与自定义插件的管理

#### Scenario: 查看内置插件描述

- **WHEN** 插件管理页展示钉钉、企业微信、飞书、GitHub 或 RustFS 插件
- **THEN** 插件描述按通道配置说明 QQ / 微信投递，不出现仅转换到 QQ 的表述

### Requirement: 敏感信息展示

凭据 SHALL 只在创建或轮换响应中展示一次；列表中的密钥 SHALL 使用掩码。OAuth 失败页与安全页 SHALL 只显示固定中文提示或固定白名单提示，不渲染 URL 中的任意文本。第三方登录回跳 SHALL 只接受固定结果码；安全页的 `message` 只允许白名单固定文案。OAuth 回调失败现直接返回真实状态码与 JSON，`/oauth/failure` 仅作静态兜底。

#### Scenario: 查看通道列表

- **WHEN** 用户打开机器人或通道列表
- **THEN** 页面只显示掩码或占位符，不显示明文 token

#### Scenario: OAuth 失败

- **WHEN** 回调跳转到 `/oauth/failure`
- **THEN** 页面显示固定提示，不读取并渲染 URL 文本

#### Scenario: 安全页回跳文案

- **WHEN** 安全页接收到任意 `message` 查询参数
- **THEN** 仅白名单固定文案被展示，其余不渲染

### Requirement: 投递详情时间线转投状态

投递详情时间线 SHALL 把主备下被 QQ 接管的微信 target/leg 显示为“已转投”终态，并同时展示接管原因和原始微信失败原因。已失效的待补发 SHALL NOT 显示“待补发至”；仍活跃且 `pending_expires_at` 未过期的待补发 SHALL 保持等待展示。前端 SHALL 在 `pending_expires_at` 不晚于当前时间时隐藏该时间，即使后端字段存在。

#### Scenario: 主备转投成功

- **WHEN** 主备 delivery 由 QQ 备用 leg 以 `delivered` 或 `delivered_unconfirmed` 送达，微信 target 为 `cancelled`、取消原因为 `superseded_by_provider` 且原始错误为 `-2`
- **THEN** 时间线把微信 target/leg 显示为“已转投”，同时显示“微信上下文已过期（-2）”和“因 QQ 已送达而取消”，delivery 显示“已送达”，QQ target 按既有规则显示送达或未确认送达

#### Scenario: 等待微信上下文

- **WHEN** 没有 QQ 备用送达，且微信 target 仍为活跃 `pending`（`-2`）且待补发截止时间未过期
- **THEN** 时间线继续显示等待状态并显示“待补发至”

#### Scenario: 待补发时间已过期

- **WHEN** 前端收到 `pending_expires_at` 不晚于当前时间
- **THEN** 时间线不显示“待补发至”

#### Scenario: 混合结果

- **WHEN** 同一主备 delivery 中部分接收人已由 QQ 接管、部分接收人仍在等待微信上下文
- **THEN** 各 target 分别显示“已转投”或等待状态，仅活跃等待者显示待补发时间

#### Scenario: 非接管取消保持原义

- **WHEN** target/leg 状态为 `cancelled` 但取消原因不是 `superseded_by_provider`
- **THEN** 继续显示既有“已取消”语义，不误标为“已转投”

#### Scenario: 历史并行记录

- **WHEN** 管理员查看移除并行模式前产生且模式为 `parallel` 的历史 delivery
- **THEN** 时间线保留“历史并行”标识和既有目标结果，不显示主备“已转投”文案，也不触发新的过期转投提醒

### Requirement: 通道模式与保活开关展示

通道配置界面 SHALL 只提供 `single` 和 `failover` 选项；旧 `parallel` 通道 SHALL 显示迁移提示且不能执行新投递。微信绑定 SHALL 显示默认关闭的“保活提醒”开关，并反馈保存成功或失败。

#### Scenario: 新建或编辑通道

- **WHEN** 用户打开通道配置界面
- **THEN** 模式选项只包含“单通道”和“主备”，不提供“并行”

#### Scenario: 旧并行通道

- **WHEN** 用户查看仍为 `parallel` 的旧通道
- **THEN** 界面显示“旧并行模式，需迁移”，禁用新投递并在修改后要求选择 `single` 或 `failover`

#### Scenario: 保活开关

- **WHEN** 用户查看微信绑定
- **THEN** 界面显示“保活提醒”开关及默认关闭状态，切换后保存结果与后端一致，保存失败时恢复原状态并显示错误
