# Tasks

## 1. 后端：token-only 机会性防重放

- [x] 1.1 修改 `backend/src/plugins/custom.rs`：`replay_guard()` 在 token 模式下仅当请求携带配置的投递请求头或 `X-QBot-Nonce` 时返回 `true`，signature 模式保持始终 `true`；同步模块头注释；验证 `cargo test --lib --all-features` 通过。
- [x] 1.2 更新 `backend/src/plugins/custom.rs` 单测：token 无投递头 `replay_guard=false`、缺失投递 ID 不要求 400，带 nonce/配置投递头 `replay_guard=true`，signature 与旧通道断言不变；验证 `cargo test --lib --all-features` 通过。

## 2. 后端：缺省认证方式与测试、文档

- [x] 2.1 修改 `backend/src/api/admin/channels.rs` 的 `auth_mode` 缺省判定：显式值优先；未传且有非空 `secret` → `signature`；否则支持 token-only 的插件 → `token`；其余 → `signature`；验证 `cargo clippy --all-targets --all-features -- -D warnings` 通过。
- [x] 2.2 更新 `backend/tests/admin_it.rs`：`custom_plugin_crud_validation_and_channel_lifecycle` 显式传 `auth_mode: "signature"`；`custom_plugin_token_only_channel_lifecycle` 去掉缺少投递 ID 的 400 断言并覆盖缺省即 token；补充「未传 `auth_mode` 但传 secret 推断签名」断言；验证 `cargo test --test admin_it --all-features` 通过（需本地 MySQL/MariaDB 测试库）。
- [x] 2.3 同步 `README.md`（自定义插件与通道创建章节）与 `AGENTS.md`（自定义插件不变量行）的默认认证方式与防重放表述；人工通读 diff 确认与规格一致。

## 3. 前端：折叠「高级选项」与文案

- [x] 3.1 修改 `web/components/bots/channel-dialog.tsx`：把「认证方式」移入默认折叠的「高级选项」区域；默认值与钩子类型切换按 `supports_token_only` 设为 `token`/`signature`；更新选项标签与说明文案；验证 `bun run typecheck` 通过。
- [x] 3.2 修改 `web/app/(console)/plugins/page.tsx`：自定义插件卡片说明更新；弹窗「识别请求头」移入默认折叠的「高级选项」并更新说明；验证 `bun run build` 通过。
- [x] 3.3 运行 `bun run test`、`bun run typecheck`、`bun run build` 全部通过。

## 4. 集成验证

- [x] 4.1 更新 `backend/tests/webhook_it.rs` 的 `token_only_custom_webhook_accepts_header_token_and_dedupes_delivery`：无投递头正常投递且不去重；带投递头重复请求仍去重；验证 `cargo test --test webhook_it --all-features` 通过（需本地 MySQL/MariaDB 测试库）。
- [x] 4.2 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features` 全部通过。

## Workflow follow-up

- 在实现与验证完成后，使用 OpenSpec 归档本次 change，将三份 delta 合并到 `openspec/specs/` 并运行 `openspec validate --strict`。