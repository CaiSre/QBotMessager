# QBotMessager 前端

Next.js 16 App Router 静态导出，构建产物输出到 `web/out`，由 Rust 服务同服托管。

```bash
bun install
bun run test
bun run typecheck
bun run build
```

静态导出不支持 headers、rewrites、Server Actions 或依赖请求的服务端 API。控制台页面均为客户端组件，浏览器直接请求 `/api/*`；推送调试页直接请求 `/webhook/*`。

前端没有组件/DOM 测试框架，不引入额外依赖；纯函数（状态文案等）由内置 `bun run test` 覆盖，类型与构建由 `bun run typecheck` / `bun run build` 验证，组件交互回归仍依赖后端集成测试与人工验证。

## 投递中心

`/bots` 分为三个 Tab：

- **投递账号**：QQ 与微信 iLink 账号。微信扫码登录使用 `/api/delivery-accounts/{id}/wechat-login` 会话，并轮询登录状态。
- **接收人**：逻辑接收人及其账号级 QQ/微信绑定。绑定会话只展示掩码身份；重新绑定会先解绑并要求确认；微信绑定支持每绑定保活提醒开关（默认关闭）。
- **Webhook 通道**：配置 `single` 或 `failover` 模式、provider 账号与目标；历史 `parallel` 通道只读展示并提示迁移。

命名契约：

- 投递账号与通道 destination 的 provider 为 `qq` / `wechat_ilink`。
- 通道 target 与接收人绑定的 provider 为 `qq` / `wechat`；共用目标为 `both`。
- 两种 provider 集合不可混用。

通道保存的 `targets` 是数组，一个 leg 可执行多个 target。主备模式只把失败接收人交给备用 leg；主 target 失败但 fallback 成功时，delivery 最终状态仍以 `delivered` 展示。`binding_missing`、`binding_changed` 不新增 delivery/target 状态，而是 target `failed` 的 `error_code`。

微信主动发送依赖目标微信最近私聊机器人时捕获的 `context_token`；该上下文只能由用户私聊获得，页面不会伪造或冷启动生成。

## 投递记录

`/logs` 读取 `/api/deliveries`，详情时间线按 delivery → leg → target 展示：

- `delivered_unconfirmed` 显示为黄色，计入送达但不自动重试。
- `failed`、`expired` 显示失败原因；`binding_missing`、`binding_changed` 等配置阻断以错误码展示。
- 仅 `partial`、`failed`、`expired` delivery 提供“重试失败目标”，重试会创建新 delivery。
- `waiting_token` 表示上下文已过期，等待目标微信再次私聊机器人后补发。

## 推送调试

`/debug` 只负责按通道试发测试消息。投递目标完全来自通道配置，页面不提供请求体 `openid`、`group_openid` 或 `wechat_user_id` 输入；旧请求带这些字段时后端返回 400，页面会显示对应说明。面向外部 Webhook 的文案统一使用“消息”语义，业务测试标识使用 `msg-`，提醒/通知使用 `notice-`。
