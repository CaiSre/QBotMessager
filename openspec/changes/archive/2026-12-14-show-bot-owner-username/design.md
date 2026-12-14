# Design

## Context

`GET /api/bot-profiles` 当前通过 `list_with_owner` 联表读取 `users.email`，并由 `BotProfileView.owner_email` 返回给前端；`BotsCard` 直接渲染该字段。机器人列表只应对超级管理员展示“所属用户”列。参见 `proposal.md` 与 `specs/web-console/spec.md`。

## Goals / Non-Goals

**Goals:**

- 超级管理员机器人列表展示所属账号的用户名。
- 保持现有 `GET /api/bot-profiles` 字段兼容，避免影响其他调用方。
- 用后端接口测试覆盖用户名返回值。

**Non-Goals:**

- 不修改通道列表、推送日志或其他页面的所属用户展示。
- 不移除 `owner_email`，不调整用户表结构或新增数据库迁移。

## Decisions

### 决策：在机器人列表响应中新增 `owner_name`

查询同时读取 `users.email` 与 `users.name`，`BotProfileView` 增加 `owner_name`，前端类型同步增加该字段并用于表格渲染。

选择增量字段而不是把 `owner_email` 的内容替换为用户名，因为字段名与语义保持一致，现有调用方及测试不会因字段消失而破坏；选择后端联表返回而不是前端额外查询用户列表，因为可避免额外请求、分页与跨用户匹配问题。

### 决策：保留邮箱作为独立字段

`owner_email` 继续返回但不再用于该列展示，便于后续管理能力复用，也降低本次改动对现有 API 的兼容性风险。

## Risks / Trade-offs

- [前后端字段不同步] → 前后端随同一版本发布；TypeScript 类型与 Rust 序列化字段保持一致，并由接口测试校验 `owner_name`。
- [用户改名后列表未刷新] → 列表每次请求通过联表读取当前 `users.name`，重新加载即可获得最新用户名。
- [误改其他“所属用户”列] → 本次仅修改 `BotsCard` 的机器人列表，通道与日志页面保持不变。

## Migration Plan

无需数据库迁移。部署时同时发布后端与静态前端；回滚时还原前后端改动即可，已新增的响应字段为可忽略的增量字段。
