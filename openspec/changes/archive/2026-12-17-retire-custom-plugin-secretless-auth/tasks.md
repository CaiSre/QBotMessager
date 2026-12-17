# Tasks

## 1. 收束自定义插件鉴权

- [x] 1.1 在 `backend/src/plugins/custom.rs` 统一 `auth_mode` 默认语义（无显式字段视为 `signature`），移除 `verify` 中无密钥时以路径 token 放行的分支，缺少密钥一律返回 401「旧版通道请先轮换凭据以启用签名」。
- [x] 1.2 `replay_guard` 恒为 true，删除 token 模式与无密钥通道的可重放例外；确认 `rotate_channel` 对旧通道生成签名密钥并设置 `auth_mode=signature`。
- [x] 1.3 更新 `backend/src/api/admin.rs` 的通道认证模式展示/轮换逻辑与 `custom.rs` 模块头注释。

## 2. 测试与前端文案

- [x] 2.1 更新 `custom.rs` 单元测试：删除旧版路径 token 放行与可重放断言，新增无密钥 401、轮换后 HMAC 成功与 token-only 缺少投递 ID 400 用例。
- [x] 2.2 更新 `backend/tests/webhook_it.rs` 的 `legacy_custom_webhook_pushes_and_replays_until_rotation`：轮换前 401、轮换后使用 HMAC 推送成功且重复投递按防重放忽略。
- [x] 2.3 更新 `web/app/(console)/plugins/page.tsx` 的「识别请求头」说明，删除「旧通道留空时保持可重放行为」表述。

## 3. 验证

- [x] 3.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features` 与 `webhook_it`。
- [x] 3.2 在 `web/` 运行 `bun run typecheck`，并检查文档无旧版无密钥放行描述。