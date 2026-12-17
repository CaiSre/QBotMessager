# Design

## Context

`CustomPlugin::verify` 在签名模式下先读取 `extra.secret_cipher`；为空时只要请求路径带 token 就放行，否则返回 401。`auth_mode(channel)` 在 `extra.auth_mode` 缺失时返回 `None`，`verify` 只有在 `Some(Token)` 时才跳过 HMAC；`replay_guard` 对 token 模式且未配置 `delivery_headers` 返回 false，对无密钥且未配置投递头的签名通道也返回 false。前端插件页说明仍描述这一旧行为。

## Goals / Non-Goals

**Goals:**

- 自定义插件鉴权只有 `signature` 与 `token` 两条明确路径，无密钥签名通道不接受任何请求。
- 两种模式都启用防重放，投递 ID 缺失按主流程现有规则 400。
- 旧通道通过显式轮换获得密钥后即可恢复。

**Non-Goals:**

- 不自动生成或静默补发旧通道密钥；旧通道需管理员在控制台轮换。
- 不修改其他内置插件的鉴权或防重放行为。
- 不修改 Webhook 主流程防重放窗口与容量。

## Decisions

1. **无显式 `auth_mode` 一律视为签名模式**：提供 `effective_auth_mode(channel)`（或让 `auth_mode` 返回默认 `Signature`），`verify`、`replay_guard`、`rotate_channel` 与通道展示统一使用该判定，避免遗留通道被推断为 token 模式。
2. **删除路径 token 放行分支**：`verify` 在签名模式下若 `stored_secret` 为空直接返回 401「旧版通道请先轮换凭据以启用签名」；不再接受路径 token 作为替代认证。
3. **`replay_guard` 恒为 true**：自定义插件 `delivery_id` 已回退 `X-QBot-Nonce`；删除 `replay_guard` 对 token 模式或无密钥通道的特殊返回，只保留 `true`。
4. **轮换语义保持**：`rotate_channel` 对 token-only 通道保留 extra 不返回 secret；对签名模式（含旧通道）生成新的 `secret_cipher` 与 `auth_mode=signature`，返回一次性明文 secret。旧通道轮换后新请求必须带 HMAC 签名头。
5. **测试与文档同步**：删除「旧版无密钥通道可放行/可重放」测试分支，改断言 401 与轮换后 HMAC 成功；更新插件管理页与模块头注释。

## Risks / Trade-offs

- [旧通道升级后立即 401] → 这是有意的破坏性变更；spec delta 的 Migration 与前端错误提示都指向管理端轮换凭据。
- [token-only 模式调用方未发送 `X-QBot-Nonce` 或配置投递头] → 现在会 400；该行为与 hook-plugins 规格的投递 ID 回退规则一致，需在文案与文档中说明。

## Migration Plan

1. 修改 `custom.rs` 的 `auth_mode`、`verify`、`replay_guard`、`rotate_channel` 与头注释。
2. 更新 `admin.rs` 认证模式展示与 `web/app/(console)/plugins/page.tsx` 文案。
3. 更新单元/集成测试并运行后端检查与 `webhook_it` `admin_it`；前端运行 `bun run typecheck`。

## Open Questions

None.