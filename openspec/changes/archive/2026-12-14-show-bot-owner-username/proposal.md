# Proposal

## Why

超级管理员在机器人页查看归属时，当前“所属用户”列展示邮箱，与系统中以用户名标识账号的习惯不一致，也不便于快速识别资源归属。改为展示用户名可减少邮箱暴露并提升管理效率。

## What Changes

- 机器人列表响应增加所属用户名字段 `owner_name`，数据来源为 `users.name`；保留现有 `owner_email`，避免破坏已有调用方。
- 前端机器人列表的“所属用户”列改用 `owner_name` 展示用户名。
- 补充后端接口断言，覆盖普通用户与超级管理员机器人列表中的用户名返回值。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `web-console`: 超管机器人列表的“所属用户”列由邮箱改为展示用户名。

## Impact

- 后端：`backend/src/db/queries.rs` 的机器人列表查询需同时读取用户邮箱与用户名；`backend/src/api/admin.rs` 的 `BotProfileView` 增加 `owner_name`。
- 前端：`web/lib/types.ts` 的 `BotProfile` 增加 `owner_name`；`web/components/bots/bots-card.tsx` 改用该字段。
- 测试：更新 `backend/tests/admin_it.rs` 与 `backend/tests/auth_it.rs` 中相关列表断言。
- 接口兼容性：`GET /api/bot-profiles` 为增量字段变更，现有字段与调用方式不变；无数据库迁移、新依赖或破坏性变更。
