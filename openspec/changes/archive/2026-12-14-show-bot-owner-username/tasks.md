# Tasks

## 1. 后端返回所属用户名

- [x] 1.1 扩展 `queries::bots::list_with_owner`，联表同时读取 `u.email` 与 `u.name`，返回机器人、邮箱和用户名；运行 `cargo check` 验证查询类型与调用签名通过编译。
- [x] 1.2 在 `BotProfileView` 增加 `owner_name`，由 `list_bots` 从查询结果传入，并保留现有 `owner_email`；运行机器人列表相关测试验证 `GET /api/bot-profiles` 同时返回两个字段。
- [x] 1.3 更新 `backend/tests/auth_it.rs` 与 `backend/tests/admin_it.rs` 中的列表断言，验证普通用户和超级管理员响应的 `owner_name` 等于所属用户的 `name`；运行 `cargo test --test auth_it` 与 `cargo test --test admin_it`。

## 2. 前端展示用户名

- [x] 2.1 在 `web/lib/types.ts` 的 `BotProfile` 中增加 `owner_name: string`，与后端响应字段保持一致；在 `web/` 目录运行 `bun run typecheck`。
- [x] 2.2 修改 `web/components/bots/bots-card.tsx`，让超级管理员看到的“所属用户”单元格渲染 `bot.owner_name`；运行 `bun run typecheck`，并确认该列不再渲染 `owner_email`。

## 3. 集成验证

- [x] 3.1 运行后端相关集成测试，验证机器人列表响应的 `owner_name` 与用户当前用户名一致，且 `owner_email` 仍保持兼容。
- [x] 3.2 在 `web/` 目录运行 `bun run build`，验证静态导出构建成功。
- [x] 3.3 运行 `openspec validate show-bot-owner-username --strict`，验证变更规格与任务工件通过严格校验。
