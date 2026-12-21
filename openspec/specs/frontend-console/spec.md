# frontend-console Specification

<!-- 基线证据：web/app/**、web/lib/api.ts、hooks.ts、stepup.ts、swr.ts、web/next.config.ts、backend/src/web.rs（HEAD 7930841） -->

## Purpose

定义静态导出的控制台页面、登录重定向、API 与 SWR 客户端契约、step-up 重试、缓存清理，以及浏览器直接访问 `/api` 与 `/webhook` 的约束。

## Requirements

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

### Requirement: 控制台操作与数据刷新

控制台 SHALL 区分首次加载与已有数据的刷新。投递中心和投递详情中保持打开的弹窗 SHALL 在弹窗内展示当前操作的失败原因。

#### Scenario: 绑定关系变化

- **WHEN** 用户在接收人弹窗中完成绑定或解绑，列表重新加载完成
- **THEN** 弹窗按接收人 ID 显示最新绑定，后续操作使用最新状态，无需重新打开弹窗

#### Scenario: 投递记录刷新和重试

- **WHEN** 用户刷新已有数据的投递记录或时间线
- **THEN** 对应按钮显示刷新中并禁用，重试成功时当前详情只触发一次重新验证

#### Scenario: 用户和邀请码独立分页

- **WHEN** 管理员或所有者翻动用户或邀请码列表
- **THEN** 仅切换所选列表页码；修改自己的用户名后，列表和控制台当前用户名同步刷新

#### Scenario: 调试输入已变化

- **WHEN** 用户在发送后变更通道、消息内容或其他请求输入
- **THEN** 页面清空旧结果，先前请求的迟到响应不得覆盖当前状态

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

- **WHEN** 管理员或所有者打开插件管理页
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

### Requirement: 系统设置分类导航

系统设置页 SHALL 仅允许 `owner` 角色访问，管理员与普通用户直接访问时显示「仅所有者可访问」且不请求设置接口。系统设置页 SHALL 提供按顺序排列的分类导航：站点与访问、网络与反向代理、账号与安全、邮件服务、QQ 推送、微信 iLink、推送队列、数据保留、启动与部署（只读）。桌面端使用左侧导航，窄屏使用顶部横向滚动；一次只展示一个分类的表单；当前分类 SHALL 写入 URL 的 hash 或查询参数，刷新后保持。邮件服务与数据保留分类 SHALL 在内部用小节标题分组。

#### Scenario: 默认分类

- **WHEN** 所有者打开 `/settings`
- **THEN** 页面显示「站点与访问」分类，导航按约定顺序列出全部分类

#### Scenario: 刷新保持当前分类

- **WHEN** 所有者切换到「QQ 推送」分类并刷新页面
- **THEN** 页面仍显示「QQ 推送」分类

#### Scenario: 分类内部小节

- **WHEN** 所有者打开「邮件服务」或「数据保留」分类
- **THEN** 页面按小节标题分组展示相应设置项

#### Scenario: 非所有者访问系统设置

- **WHEN** 管理员或普通用户直接访问 `/settings`
- **THEN** 页面显示「仅所有者可访问」提示，不请求 `/api/admin/settings`

### Requirement: 系统设置按分类保存

系统设置页 SHALL 按分类保存，只提交当前分类中与已保存值不同的字段；无改动时保存按钮禁用；保存 SHALL 通过 `withStepUp` 流程并在成功后更新已保存值与成功提示；有未保存改动时切换分类、点击搜索结果或离开页面 SHALL 先确认留下或放弃；保存失败 SHALL 保留草稿。

#### Scenario: 仅提交变更字段

- **WHEN** 所有者只修改当前分类中的 `qq_qps` 并点击保存
- **THEN** PATCH 请求体只包含 `qq_qps`

#### Scenario: 无改动禁用保存

- **WHEN** 当前分类没有未保存改动
- **THEN** 保存按钮处于禁用状态

#### Scenario: 切换分类前确认

- **WHEN** 当前分类有未保存改动且所有者点击另一分类
- **THEN** 页面先弹出留下或放弃修改的确认提示

#### Scenario: 保存失败保留草稿

- **WHEN** PATCH 返回 400 或网络错误
- **THEN** 所有者已填写的草稿保持不变并显示错误信息

### Requirement: 系统设置校验与错误展示

系统设置页 SHALL 在提交前做必填、数值范围与格式等本地校验，并把字段错误显示在对应字段下方；服务端返回的 400 `detail` SHALL 显示在分类保存操作区附近；保存期间 SHALL 禁用重复提交；错误响应契约保持 `{"detail":"中文信息"}`。

#### Scenario: 本地校验定位字段

- **WHEN** 所有者在数值字段输入超出范围的值并点击保存
- **THEN** 请求不发送，对应字段下方显示中文错误信息

#### Scenario: 服务端错误就近展示

- **WHEN** 系统设置 PATCH 返回 400 `detail`
- **THEN** 页面在分类保存操作区附近展示该 `detail`，草稿不丢失

#### Scenario: 防止重复提交

- **WHEN** 所有者点击保存后请求尚未返回
- **THEN** 保存按钮禁用并显示保存中状态

### Requirement: 系统设置来源徽标与搜索

系统设置项 SHALL 仅在例外状态显示徽标：来源为环境变量导入时显示「来自环境变量」，已保存值偏离默认值时显示「已自定义」，草稿与已保存值不同时显示未保存提示且对应分类导航项显示小圆点；默认项不显示徽标。页面 SHALL 提供跨分类搜索，结果带所属分类标签，点击结果跳转到对应分类并滚动高亮字段，清空搜索后回到原分类。

#### Scenario: 显示环境变量来源

- **WHEN** 某设置项来源为 `environment`
- **THEN** 该项显示「来自环境变量」徽标

#### Scenario: 默认项不显示徽标

- **WHEN** 某设置项来源为 `default` 且值等于默认值
- **THEN** 该项不显示来源徽标

#### Scenario: 跨分类搜索跳转

- **WHEN** 所有者在搜索框输入关键字并点击跨分类匹配结果
- **THEN** 页面切换到所属分类并滚动高亮该字段

### Requirement: 系统设置恢复默认与只读启动信息

系统设置页 SHALL 为非敏感项提供「恢复默认」，仅把草稿改为该字段默认值且仍需保存；敏感项 SHALL NOT 提供恢复并保持留空表示不修改。「启动与部署」分类 SHALL 只读展示环境变量启动信息、连接池参数与 QQ 白名单，并对数据库连接、主密钥/明文模式与引导所有者只显示配置状态，不显示具体值。

#### Scenario: 非敏感项恢复默认

- **WHEN** 所有者点击某非敏感项的「恢复默认」
- **THEN** 该字段草稿变为默认值且处于未保存状态，不会自动发送 PATCH

#### Scenario: 敏感项不提供恢复默认

- **WHEN** 页面展示 `smtp_password`
- **THEN** 不显示恢复默认操作，留空提交仍表示保持原值

#### Scenario: 只读启动信息

- **WHEN** 所有者打开「启动与部署」分类
- **THEN** 页面只读展示 `deployment` 信息，连接串、密钥、密码与邮箱显示为已配置/未配置状态而非明文

### Requirement: 应用名称品牌展示

前端 SHALL 从公开只读接口 `/api/auth/providers` 返回的 `app_name` 读取应用名称，并用于浏览器标题、登录页、控制台侧栏、兜底/错误页标题与调试页默认文案；加载前或读取失败时回退为 `QBotMessager`；所有者修改 `app_name` 后刷新页面或重新获取公开元数据即显示新名称。

#### Scenario: 展示配置的应用名称

- **WHEN** 系统设置 `app_name` 为「我的推送台」且页面已读取公开元数据
- **THEN** 浏览器标题、登录页、控制台侧栏、兜底/错误页标题与调试页默认文案显示「我的推送台」

#### Scenario: 读取失败回退默认名称

- **WHEN** 公开元数据请求失败或尚未完成
- **THEN** 上述位置显示 `QBotMessager`

#### Scenario: 修改应用名称后刷新

- **WHEN** 所有者把 `app_name` 改为新值后刷新页面
- **THEN** 页面品牌文案显示新值

### Requirement: 控制台页面与角色导航

`/` SHALL 在客户端重定向到 `/dashboard`。控制台页面 SHALL 包括 `/dashboard`、`/bots`、`/debug`、`/logs`、`/security`、`/account`；`admin` 额外包括 `/plugins`、`/users`、`/audit`；`owner` 额外包括 `/plugins`、`/users`、`/audit`、`/settings`。公共页面 SHALL 包括 `/login`、`/register`、`/forgot-password`、`/oauth/failure`。普通用户导航不得显示管理项。

#### Scenario: 根路径

- **WHEN** 用户访问 `/`
- **THEN** 浏览器跳转到 `/dashboard`

#### Scenario: 普通用户导航

- **WHEN** `user` 角色登录
- **THEN** 导航只显示六项普通控制台页面

#### Scenario: 管理员导航

- **WHEN** `admin` 角色登录
- **THEN** 导航额外显示插件、用户与审计，不显示系统设置

#### Scenario: 所有者导航

- **WHEN** `owner` 角色登录
- **THEN** 导航额外显示插件、用户、审计与系统设置

### Requirement: Step-up 客户端流程与自我编辑

客户端 SHALL 只在响应 403 且 `detail` 包含「请重新验证身份」时触发 step-up；验证成功后只重试原操作一次，其他 403 直接报错。弹窗 SHALL 提交 `POST /api/auth/me/verify`，成功后刷新 `/api/auth/me`；无密码账号 SHALL 提供重新登录入口。安全设置、插件、用户与系统设置页的敏感写操作 SHALL 使用该流程；个人中心为无密码账号设置首个密码 SHALL 使用该流程。安全设置页绑定第三方账号前，因整页跳转无法捕获 403，SHALL 在跳转前显式完成 step-up 预检；所有者或管理员编辑自己时只提交 `name`，不携带 `role`/`status`。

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

#### Scenario: 所有者或管理员编辑自己

- **WHEN** 所有者或管理员编辑自己的用户信息
- **THEN** 请求体只包含 `name`，不包含角色与状态

### Requirement: 用户管理页角色操作与所有权转让

用户管理页 SHALL 用「所有者」「管理员」「普通用户」标签展示角色。编辑弹窗的角色选项仅包含「普通用户」与「管理员」，不提供「所有者」。管理员只能完整编辑普通用户行，自己所在行仅允许修改用户名，其他管理员与所有者行不可编辑；所有者可编辑所有用户，自己的行禁用角色与状态；仅所有者可在活跃管理员行看到「转让所有权」操作，经确认框与 step-up 调用 `POST /api/admin/owner/transfer`。

#### Scenario: 角色标签展示

- **WHEN** 管理员或所有者打开用户管理页
- **THEN** 用户角色分别显示为「所有者」「管理员」「普通用户」

#### Scenario: 编辑弹窗角色选项

- **WHEN** 所有者打开编辑用户弹窗
- **THEN** 角色下拉只包含「普通用户」与「管理员」，不包含「所有者」

#### Scenario: 管理员编辑范围

- **WHEN** 管理员打开用户管理页
- **THEN** 普通用户行显示完整编辑，自己所在行仅允许修改用户名，其他管理员与所有者行不显示编辑操作

#### Scenario: 管理员编辑自己的角色或状态

- **WHEN** 管理员编辑自己的用户信息
- **THEN** 请求体只提交用户名，不携带角色与状态

#### Scenario: 所有者编辑自己

- **WHEN** 所有者编辑自己的用户信息
- **THEN** 角色与状态控件禁用，仅允许修改用户名并在提交时只携带 `name`

#### Scenario: 转让所有权入口

- **WHEN** 所有者查看用户管理页
- **THEN** 仅活跃管理员行显示「转让所有权」操作，点击后经确认框与 step-up 调用 `POST /api/admin/owner/transfer`

### Requirement: 安全设置页分区

安全设置页 SHALL 对所有登录用户展示个人安全区（通行密钥与 OAuth 身份绑定）；注册开关与 OAuth2 提供方管理区 SHALL 仅对 `owner` 展示与请求，管理员与普通用户看不到这些管理区域。

#### Scenario: 管理员访问安全设置页

- **WHEN** 管理员打开 `/security`
- **THEN** 页面只展示个人通行密钥与 OAuth 绑定，不展示注册开关与 OAuth2 提供方管理区，也不请求相关管理接口

#### Scenario: 所有者访问安全设置页

- **WHEN** 所有者打开 `/security`
- **THEN** 页面同时展示个人安全区与注册开关、OAuth2 提供方管理区

#### Scenario: 普通用户访问安全设置页

- **WHEN** 普通用户打开 `/security`
- **THEN** 页面只展示个人安全设置，不请求管理接口

### Requirement: OAuth2 提供方弹窗回调地址预告

所有者打开新增或编辑 OAuth2 提供方弹窗时，界面 SHALL 在「标识」字段之后、显示名称与 Client ID 之前展示只读「回调地址」展示块与复制操作，地址为 `{public_base_url 去除尾部斜杠}/api/auth/oauth/{key}/callback`；新增时随标识输入实时更新，编辑时标识禁用且地址固定。

#### Scenario: 新增提供方展示回调地址

- **WHEN** 所有者打开新增提供方弹窗，`public_base_url` 为 `https://messager.example.com/`，且标识输入 `github`
- **THEN** 弹窗在标识字段之后、显示名称与 Client ID 之前显示 `https://messager.example.com/api/auth/oauth/github/callback`，并提供一键复制

#### Scenario: 标识输入实时更新回调地址

- **WHEN** 所有者在新增弹窗中把标识从 `github` 改为 `gitlab`
- **THEN** 回调地址实时变为 `{public_base_url}/api/auth/oauth/gitlab/callback`

#### Scenario: 编辑提供方展示固定回调地址

- **WHEN** 所有者打开编辑提供方弹窗
- **THEN** 标识字段禁用，弹窗在标识下方展示该提供方固定标识对应的完整回调地址并可复制

### Requirement: 回调地址标识校验提示

标识为空时，弹窗回调地址块 SHALL 显示占位「填写标识后生成回调地址」并禁用复制；标识含 `[a-z0-9_-]` 以外字符时 SHALL 实时提示「标识只能包含小写字母、数字、- 与 _」，超过 64 字符时 SHALL 实时提示「标识最多 64 个字符」，且不自动改写用户输入；标识唯一性不在前端预检查，由保存时后端冲突提示处理。

#### Scenario: 标识为空

- **WHEN** 新增弹窗的标识输入为空
- **THEN** 回调地址块显示「填写标识后生成回调地址」，复制操作禁用

#### Scenario: 标识含非法字符

- **WHEN** 标识输入包含大写字母、空格或 `/` 等非法字符
- **THEN** 界面实时提示「标识只能包含小写字母、数字、- 与 _」，输入内容保持原样不被自动改写

#### Scenario: 标识超长

- **WHEN** 标识输入超过 64 个字符
- **THEN** 界面实时提示「标识最多 64 个字符」，输入内容保持原样

### Requirement: 回调地址统一来源与未配置公开地址提示

OAuth2 提供方列表与弹窗的回调地址 SHALL 统一以运行期设置 `public_base_url`（去除尾部斜杠）拼接，而非浏览器当前 origin；`public_base_url` 为空时 SHALL NOT 展示回调地址，改为显示「尚未配置对外访问地址，请先在「系统设置 → 站点与访问」中填写「对外访问地址」」并提供指向 `/settings#site` 的链接、禁用复制，但不阻断保存提供方；设置数据加载期间 SHALL 显示占位，不闪现未配置提示。

#### Scenario: 公开地址与浏览器地址不同

- **WHEN** 所有者通过 `https://internal.example.com` 访问控制台，而系统设置 `public_base_url` 为 `https://messager.example.com/`，提供方标识为 `github`
- **THEN** 列表与弹窗均显示 `https://messager.example.com/api/auth/oauth/github/callback`，与后端授权跳转使用的 `redirect_uri` 一致且无双斜杠

#### Scenario: 未配置公开地址

- **WHEN** 系统设置 `public_base_url` 为空
- **THEN** 提供方列表与弹窗不显示回调地址，改为显示未配置提示与指向 `/settings#site` 的链接，复制禁用，但新增与编辑提供方仍可保存

#### Scenario: 设置数据加载中

- **WHEN** 安全页已加载提供方列表但 `/api/admin/settings` 尚未返回
- **THEN** 回调地址区域显示加载占位，不显示未配置提示

### Requirement: 提供方弹窗引导文案与列表描述

回调地址展示块下方 SHALL 显示「请先将回调地址填入提供方后台，再回填 Client ID 与 Client Secret」；提供方列表卡片描述 SHALL 为「采用授权码模式；新增或编辑提供方时可直接复制回调地址填入平台后台」；GitHub 预设开关的位置与行为 SHALL 保持不变。

#### Scenario: 弹窗引导文案

- **WHEN** 所有者打开新增或编辑提供方弹窗且回调地址可用或加载中
- **THEN** 回调地址块下方显示「请先将回调地址填入提供方后台，再回填 Client ID 与 Client Secret」

#### Scenario: 列表卡片描述与 GitHub 预设

- **WHEN** 所有者查看安全页的 OAuth2 提供方管理区
- **THEN** 卡片描述显示「采用授权码模式；新增或编辑提供方时可直接复制回调地址填入平台后台」，新增弹窗中的 GitHub 预设开关保持原有位置与行为

### Requirement: 窄屏投递账号卡头

控制台在手机宽度下 SHALL 为投递账号说明提供完整内容宽度，将两个新增入口放在说明下方，允许按钮换行。

#### Scenario: 手机显示账号卡片

- **WHEN** 用户在 320px 或 390px 宽的视口打开投递账号
- **THEN** 标题和说明完整可读，新增 QQ 账号和新增微信账号均可直接点击，卡头不产生页面横向溢出

### Requirement: 窄屏列表操作可达

投递账号、逻辑接收人、Webhook 通道、用户和邀请码列表 SHALL 在窄屏上按记录呈现可辨识的字段及现有操作，无需横向滚动；各项权限、禁用状态、确认流程和分页 SHALL 保持一致。

#### Scenario: 从手机查看并操作记录

- **WHEN** 用户在 320px 或 390px 宽的视口纵向浏览上述任一列表
- **THEN** 可以辨别记录和字段，长值不遮挡操作，所有获准操作在原始水平位置可见且属于正确的记录

#### Scenario: 宽屏查看列表

- **WHEN** 用户在桌面宽屏查看相同数据
- **THEN** 列表仍有表头和多列记录，同一操作仅有一个可交互入口

### Requirement: 横向导航自动露出当前页

控制台 SHALL 在横向导航首次显示、当前页面改变或导航可用宽度改变时确保存在的当前项完整可见，定位仅影响导航的水平位置。

#### Scenario: 直接访问靠后的菜单项或切换屏幕宽度

- **WHEN** 所有者直接打开用户管理、切换到其他页面或从桌面宽度缩到手机宽度
- **THEN** 当前项在导航可见区域内，导航定位不移动页面纵向位置或抢夺焦点

#### Scenario: 用户主动横滑浏览菜单

- **WHEN** 用户横滑导航且路径和宽度均未改变
- **THEN** 导航保留用户选择的滚动位置

### Requirement: 通道长表单的关闭入口

Webhook 通道新建及编辑弹窗 SHALL 在正文滚动过程中保持顶部关闭入口可见、可用且不遮挡表单，保留键盘退出能力。

#### Scenario: 滚至通道表单底部后退出

- **WHEN** 用户将超过视口高度的表单滚至末尾
- **THEN** 底部操作可达，顶部关闭按钮仍在弹窗内，点击关闭或按 Escape 均能退出且不提交修改
