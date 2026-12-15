# web-console Specification

## Purpose

提供静态导出的管理控制台，覆盖登录、机器人、通道、日志、审计、插件、设置与安全页面的用户可见行为与状态约定。

## Requirements

### Requirement: 控制台壳层与导航
登录后控制台 MUST 提供概览、机器人、推送调试、推送日志、安全设置、个人中心六个基础页面；超管 MUST 额外看到插件管理、用户管理、审计日志与系统设置。未登录访问受保护页面 MUST 跳转登录页。

证据：`web/app/(console)/layout.tsx:28-167`、`web/app/page.tsx:6`。

#### Scenario: 未登录访问
- **WHEN** `/api/auth/me` 返回 401
- **THEN** 客户端跳转 `/login`

#### Scenario: 角色菜单
- **WHEN** 当前用户为 `super_admin`
- **THEN** 导航显示基础菜单与管理菜单；普通用户只显示基础菜单

### Requirement: 登录与恢复页面
登录页 MUST 支持密码、浏览器与配置允许时的通行密钥，以及已启用的 OAuth2 提供方。注册页 MUST 要求邀请码、邮箱与密码，邮箱验证码开启时 MUST 要求 6 位验证码。找回密码页 MUST 在邮件未配置时提示不支持自助找回。

证据：`web/app/login/page.tsx:35-180`、`web/app/register/page.tsx:38-146`、`web/app/forgot-password/page.tsx:44-90`。

#### Scenario: 字段为空
- **WHEN** 账户或密码为空
- **THEN** 显示字段错误且不发送请求

#### Scenario: 注册关闭
- **WHEN** 注册入口关闭
- **THEN** 显示关闭说明与返回登录链接

#### Scenario: 第三方登录
- **WHEN** 点击 OAuth2 登录
- **THEN** 先提交邀请码准备请求，再整页跳转授权地址

### Requirement: 机器人管理
机器人页 MUST 支持新增、编辑、启停、删除与扫码绑定；新增 MUST 要求名称、AppID 与 AppSecret；编辑时 AppSecret 留空 MUST 表示不修改。删除确认 MUST 说明会同时删除关联通道且不可恢复。超级管理员查看机器人列表时，“所属用户”列 MUST 展示所属账号的用户名。默认接收方 MUST 展示为「默认群」「N 个默认用户」或「未设置」；AppID、API 域名与默认群 openid 等长文本 MUST 单行截断，并通过悬停提示展示完整值。

证据：`web/components/bots/bot-dialog.tsx`、`web/app/(console)/bots/page.tsx`、`web/components/bots/bots-card.tsx`。

#### Scenario: 新建校验
- **WHEN** 新建机器人缺少名称、AppID 或 AppSecret
- **THEN** 显示对应字段错误

#### Scenario: 删除机器人
- **WHEN** 点击删除
- **THEN** 确认框说明关联通道一并删除且不可恢复

#### Scenario: 所属用户展示
- **WHEN** 超级管理员查看机器人列表
- **THEN** “所属用户”列展示所属账号的用户名，而不是邮箱

#### Scenario: 默认接收方展示
- **WHEN** 机器人配置了默认群或默认用户
- **THEN** 列表显示「默认群」或「N 个默认用户」

#### Scenario: 长文本展示
- **WHEN** AppID、API 域名或默认群 openid 超出单元格宽度
- **THEN** 内容单行截断，悬停时展示完整值

### Requirement: 通道管理
通道页 MUST 支持创建、轮换、启停与删除；创建 MUST 选择已启用插件与机器人，仅 token-only 插件显示认证方式。创建或轮换成功 MUST 弹出一次性凭据框，展示 Webhook 地址、Token 与存在时的 Secret，并提示只显示一次。通道列表 MUST NOT 单独展示 Token 说明列；认证列 MUST 显示「签名」或「Token」，签名模式缺少密钥时 MUST 显示「签名（缺密钥）」。插件不可用时 MUST 在钩子类型旁显示「插件不可用」；长文本 MUST 单行截断并悬停展示完整值。超管查看通道列表时，“所属用户”列 MUST 展示用户名，邮箱 MUST 通过悬停提示查看。

证据：`web/components/bots/channel-result-dialog.tsx`、`web/components/bots/channel-dialog.tsx`、`web/components/bots/channels-card.tsx`、`web/app/(console)/bots/page.tsx`。

#### Scenario: 一次性凭据
- **WHEN** 创建或轮换成功
- **THEN** 展示凭据并提示令牌只显示这一次

#### Scenario: 轮换确认
- **WHEN** 点击轮换
- **THEN** 确认文案说明旧 Token 与签名密钥立即失效

#### Scenario: 通道所属用户
- **WHEN** 超级管理员查看通道列表
- **THEN** “所属用户”列展示用户名，悬停时展示邮箱

#### Scenario: 认证异常
- **WHEN** 通道使用签名模式但缺少签名密钥
- **THEN** 认证列显示「签名（缺密钥）」

#### Scenario: 插件不可用
- **WHEN** 通道的钩子类型在当前服务注册表中不存在
- **THEN** 钩子类型旁显示「插件不可用」

#### Scenario: Webhook 地址过长
- **WHEN** Webhook 地址超出单元格宽度
- **THEN** 地址单行截断，悬停时展示完整地址

### Requirement: 扫码绑定
扫码绑定 MUST 生成二维码并轮询状态；成功后 MUST 展示 openid 并刷新机器人默认目标。二维码过期 MUST 提供重新生成；连续轮询失败 3 次 MUST 进入错误态。

证据：`web/components/bots/qr-bind-dialog.tsx:122-175`。

#### Scenario: 二维码过期
- **WHEN** 二维码超过有效期
- **THEN** 显示过期提示与重新生成入口

#### Scenario: 绑定成功
- **WHEN** 轮询返回绑定成功
- **THEN** 展示 openid 并刷新默认目标

### Requirement: 推送调试
调试页 MUST 支持钉钉、企业微信与飞书模板；选择通道 MUST 同步钩子类型；发送 MUST 直接 POST `/webhook/{hookType}` 并展示真实 HTTP 状态、耗时与响应体。页面 MUST 实时生成 cURL、PowerShell 与 Python 样例。

证据：`web/app/(console)/debug/page.tsx:82-498`。

#### Scenario: 发送请求
- **WHEN** 参数有效并点击发送
- **THEN** 展示状态码、耗时与响应体

#### Scenario: 参数缺失
- **WHEN** 缺少 Token、内容或目标值
- **THEN** 显示对应校验错误

### Requirement: 推送日志与审计页面
推送日志页 MUST 按钩子、状态与关键词筛选，每页 20 条；超管 MUST 看到所属用户列。审计页 MUST 仅超管可用，按动作、操作者与关键词筛选，每页 50 条，并以只读表格展示时间、操作者、动作、目标、IP 与详情。

证据：`web/app/(console)/logs/page.tsx:44-227`、`web/app/(console)/audit/page.tsx:37-217`。

#### Scenario: 日志筛选
- **WHEN** 修改下拉筛选条件
- **THEN** 自动回到第 1 页

#### Scenario: 审计越权
- **WHEN** 非超管访问审计页
- **THEN** 显示「仅超级管理员可访问」

### Requirement: 管理页面
用户管理页 MUST 支持编辑用户名、角色、状态以及生成与作废邀请码；MUST NOT 允许修改自己的角色与状态。插件页 MUST 支持内置插件启停与自定义插件增删改。系统设置页 MUST 按分组编辑，保存后提示立即生效，敏感项留空 MUST 表示不修改。

证据：`web/app/(console)/users/page.tsx:100-344`、`web/app/(console)/plugins/page.tsx:172-350`、`web/app/(console)/settings/page.tsx:88-270`。

#### Scenario: 编辑自己
- **WHEN** 超管编辑自己的账号
- **THEN** 角色与状态控件禁用

#### Scenario: 停用内置插件
- **WHEN** 点击停用
- **THEN** 确认文案说明该类型通道停止接收新请求，已入队任务不受影响

#### Scenario: 保存设置
- **WHEN** 保存成功
- **THEN** 显示「设置已保存并立即生效」

### Requirement: 安全与个人中心
安全设置页 MUST 为所有用户提供通行密钥与第三方账号绑定，超管 MUST 额外看到注册开关与 OAuth2 提供方管理。个人中心 MUST 支持修改用户名、邮箱与密码；无密码账号 MUST 先设置密码才能修改邮箱，改密或换邮箱成功后 MUST 提示其他会话已退出。

证据：`web/app/(console)/security/page.tsx:58-243`、`web/app/(console)/account/page.tsx:61-365`。

#### Scenario: 添加通行密钥
- **WHEN** 浏览器支持且注册成功
- **THEN** 提示「通行密钥已添加」

#### Scenario: 无密码账号修改邮箱
- **WHEN** 账号尚未设置密码
- **THEN** 提示先设置密码

### Requirement: 主题与可访问性
主题 MUST 支持跟随系统、浅色与深色，默认跟随系统并持久化；首帧 MUST 避免闪白。窄屏 MUST 将侧边栏改为顶部区域并允许表格横向滚动。表单错误 MUST 使用 `aria-invalid`，复制与分页控件 MUST 提供可读标签。

证据：`web/components/theme-toggle.tsx:14-53`、`web/lib/theme.tsx:17-49`、`web/app/(console)/layout.tsx:109`。

#### Scenario: 切换主题
- **WHEN** 用户切换主题
- **THEN** 按系统、浅色、深色循环，并立即更新 DOM

#### Scenario: 窄屏布局
- **WHEN** 视口变窄
- **THEN** 导航横向滚动，表格横向滚动

### Requirement: 统一状态与 step-up 交互
列表与表单 MUST 使用统一状态契约：错误优先显示、加载优先于空态、空态显示业务文案。删除确认 MUST 在请求期间保持打开并禁用确认按钮。收到含「请重新验证身份」的 403 时 MUST 弹出验证并仅重试一次；取消时 MUST NOT 执行原操作。

证据：`web/components/page-state.tsx:27`、`web/lib/stepup.ts:6-19`、`web/hooks/use-step-up.ts:45`。

#### Scenario: 首次加载
- **WHEN** 列表首次加载
- **THEN** 显示加载中而不是空态

#### Scenario: step-up 成功
- **WHEN** 403 要求验证且当前密码正确
- **THEN** 自动重试原请求一次

#### Scenario: 取消验证
- **WHEN** 用户取消身份验证
- **THEN** 提示操作未执行

### Requirement: 静态导出约束
控制台 MUST 作为静态导出运行，MUST NOT 依赖 SSR API、服务端重定向或 Next rewrites 与 headers；浏览器 MUST 以同源相对路径访问 `/api` 与 `/webhook`，由 Rust 服务托管静态产物并处理接口。

证据：`web/next.config.ts:3`、`web/lib/api.ts:44`、`web/app/(console)/debug/page.tsx:437`。

#### Scenario: 登录态判定
- **WHEN** 访问受保护页面
- **THEN** 登录判定与重定向在客户端完成

#### Scenario: 调试请求
- **WHEN** 在调试页发送请求
- **THEN** 直接 fetch 同源 `/webhook/...`，不经过 Next API Route
