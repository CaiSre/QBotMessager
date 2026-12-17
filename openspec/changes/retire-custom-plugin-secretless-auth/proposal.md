# Proposal

## Why

自定义插件签名模式的旧通道在缺少 `extra.secret_cipher` 时，只要请求带路径 token 就被放行，把「无签名」变成长期合法状态；同时没有显式 `auth_mode` 的旧通道被推断为 token 模式，token 模式在缺少投递 ID 时 `replay_guard=false` 允许重放。这两条兼容路径让鉴权与防重放规则依赖通道历史状态，放大安全风险并让 verify interface 长期存在第三种分支。

## What Changes

- **BREAKING** 移除签名模式无密钥通道的路径 token 放行分支；签名模式（含无显式 `auth_mode` 的旧通道）缺少存储密钥时一律返回 401「旧版通道请先轮换凭据以启用签名」。
- 旧通道通过管理端轮换凭据生成新的签名密钥后恢复访问；不提供静默补发密钥。
- 自定义插件在签名与 token-only 两种模式下都启用投递防重放；投递 ID 取 `delivery_headers` 中第一个非空请求头，缺省回退 `X-QBot-Nonce`，两者都缺失时由 Webhook 主流程返回 400「缺少投递 ID，无法防重放」。
- 更新插件管理页说明、通道轮换与自定义插件单元/集成测试，移除旧版兼容放行与可重放行为断言。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `hook-plugins`: 自定义插件签名模式不再兼容无密钥旧通道；两种鉴权模式均要求投递 ID 并启用防重放。

## Impact

- 后端：`backend/src/plugins/custom.rs`、`backend/src/api/admin.rs` 的通道认证模式展示/轮换逻辑。
- 前端：`web/app/(console)/plugins/page.tsx` 的「识别请求头」说明文案。
- 测试：`backend/src/plugins/custom.rs` 单元测试、`backend/tests/webhook_it.rs` 的旧版无密钥通道用例。
- 规格：`openspec/specs/hook-plugins/spec.md` 对应 requirement。