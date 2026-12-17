# QBotMessager 前端

Next.js 16 App Router 静态导出，构建产物输出到 `web/out`，由 Rust 服务同服托管。

```bash
bun install
bun run typecheck
bun run build
```

静态导出不支持 headers、rewrites、Server Actions 或依赖请求的服务端 API。控制台页面均为客户端组件，浏览器直接请求 `/api/*`；推送调试页直接请求 `/webhook/*`。

## 投递中心

`/bots` 分为三个 Tab：

- **投递账号**：QQ 与微信 iLink 账号。微信扫码登录使用 `/api/delivery-accounts/{id}/wechat-login` 会话，并轮询登录状态。
- **接收人**：逻辑接收人及其账号级 QQ/微信绑定。绑定会话只展示掩码身份；重新绑定会先解绑并要求确认。
- **Webhook 通道**：配置 `single` 或 `failover` 模式、provider 账号与目标；历史 `parallel` 通道只读展示并提示迁移。

命名契约：

- 投递账号与通道 destination 的 provider 为 `qq` / `wechat_ilink`。
- 通道 target 与接收人绑定的 provider 为 `qq` / `wechat`；共用目标为 `both`。
- 两种 provider 集合不可混用。

通道保存的 `targets` 是数组，一个 leg 可执行多个 target。主备模式只把失败接收人交给备用 leg；主 target 失败但 fallback 成功时，delivery 最终状态仍以 `delivered` 展示。`binding_missing`、`binding_changed` 不新增 delivery/target 状态，而是 target `failed` 的 `error_code`。

## 投递记录

`/logs` 读取 `/api/deliveries`，详情时间线按 delivery → leg → target 展示：

- `delivered_unconfirmed` 显示为黄色，计入送达但不自动重试。
- `failed`、`expired` 显示失败原因；`binding_missing`、`binding_changed` 等配置阻断以错误码展示。
- 仅 `partial`、`failed`、`expired` delivery 提供“重试失败目标”，重试会创建新 delivery。

## 推送调试

`/debug` 只负责按通道试发测试消息。投递目标完全来自通道配置，页面不提供请求体 `openid`、`group_openid` 或 `wechat_user_id` 输入；旧请求带这些字段时后端返回 400，页面会显示对应说明。面向外部 Webhook 的文案统一使用“消息”语义，业务测试标识使用 `msg-`，提醒/通知使用 `notice-`。

## 微信 iLink 实验性验证

微信 iLink 入口标记为实验性，首版主要依赖 mock 测试，必须在真实微信环境完成以下验证：

1. 扫码登录投递账号，确认状态变为正常。
2. 创建接收人，生成微信绑定码，用目标微信私聊机器人发送绑定码，产生首个 `context_token`。
3. 创建单通道或主备通道（旧并行通道需先显式迁移），保存一次性 Webhook Token。
4. 在“推送调试”页发送测试消息；目标完全来自通道配置，请求体中的 `openid`、`group_openid`、`wechat_user_id` 会返回 400。
5. 在“投递记录”确认 QQ/微信 leg 与 target 状态：`delivered` 为成功，`delivered_unconfirmed` 为黄色未确认，`waiting_token` 等待私聊恢复，`failed` / `expired` 查看错误码并按需重试。
6. 验证上下文过期、恢复私聊补发和登录失效重新扫码；拆分 `worker` 模式不运行微信 poller。

`context_token` 只能通过用户私聊获得，页面不会伪造或冷启动生成。

交付前执行：

```bash
bun run typecheck
bun run build
```
