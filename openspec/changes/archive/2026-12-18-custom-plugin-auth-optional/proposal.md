# Proposal

## Why

自定义插件对接方通常只能发送固定 JSON 与 Webhook Token，无法附加签名或防重放请求头。当前自定义插件默认强制 HMAC 签名，并且即使选择 token-only 模式，也被强制要求提供投递 ID 请求头（配置的投递请求头或 `X-QBot-Nonce`），否则返回 400「缺少投递 ID，无法防重放」；「只校验 Webhook Token」实际仍需要额外请求头，对接成本过高。

## What Changes

- 新建自定义插件通道的默认认证方式由 `signature` 改为 `token`（仅对声明支持 token-only 的插件生效；内置插件默认不变）。
- 创建通道时未传 `auth_mode` 但传入非空 `secret` 的请求自动按 `signature` 处理（显式 `auth_mode` 优先）。
- token-only 模式不再强制投递 ID：请求携带配置的投递请求头或 `X-QBot-Nonce` 时照常做投递防重放去重；都未携带时直接放行并投递，不去重。`signature` 模式与无显式 `auth_mode` 的旧通道行为保持不变。
- **BREAKING**：token-only 请求缺少投递 ID 时不再返回 400「缺少投递 ID，无法防重放」，改为正常处理投递（不去重，可能因上游重试产生重复推送）。
- 前端：通道对话框的「认证方式」与新增自定义插件弹窗的「识别请求头」分别收进默认折叠的「高级选项」区域；认证方式默认选中「仅 Token」，签名校验标为高级选项；同步更新各处说明文案。
- 同步更新 README、AGENTS.md 与相关主规格。

## Capabilities

### New Capabilities

（无）

### Modified Capabilities

- `hook-plugins`: 自定义插件默认鉴权方式由 HMAC 签名改为 token-only；token-only 模式不再强制投递 ID，仅在请求携带投递 ID 时机会性启用防重放；签名模式、旧通道 401 与轮换恢复保持不变。
- `webhook-ingestion`: 投递防重放要求改为按当前请求生效（插件在该请求启用防重放但缺少投递 ID 时返回 400）；补充自定义插件 token-only 未携带投递 ID 时放行且不去重的场景。
- `bot-channel-admin`: 创建通道时 `auth_mode` 缺省值的判定规则改为按显式值、非空 `secret`、插件是否支持 token-only 依次决定。

## Impact

- 后端：`backend/src/plugins/custom.rs`（token-only 动态防重放判定与注释）、`backend/src/api/admin/channels.rs`（缺省认证方式判定）。
- 测试：`backend/src/plugins/custom.rs` 单测、`backend/tests/webhook_it.rs`、`backend/tests/admin_it.rs`。
- 前端：`web/components/bots/channel-dialog.tsx`、`web/app/(console)/plugins/page.tsx`（折叠高级选项与文案）。
- 文档：`README.md`、`AGENTS.md`；归档时更新 `openspec/specs/` 对应规格。