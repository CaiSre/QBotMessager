# Proposal

## Why

三级权限架构下，管理员与所有者目前只能停用账号，无法真正清除测试账号、离职人员或已停用账号；同时删除用户会牵涉渠道、投递账号、接收人、历史投递、审计、邀请码、插件创建者与登录凭据等多类引用。需要提供受角色边界与数据保护约束的硬删除能力，并在用户管理页提供对应的删除按钮与确认弹窗。

## What Changes

- 新增 `DELETE /api/admin/users/{user_id}`，挂在管理员与所有者共用的 `require_admin_step_up_mw` 下（10 分钟 step-up），按与 `PATCH /api/admin/users/{id}` 对齐的权限矩阵执行：
  - 管理员可删除普通用户（启用/停用均可），删除管理员或所有者返回 403「仅所有者可删除管理员账号」；
  - 所有者可删除管理员与普通用户；
  - 任何人不可删除自己（400「不能删除自己的账号」）；`owner` 账号不可被直接删除，需先通过 `POST /api/admin/owner/transfer` 转让所有权；
  - 目标不存在返回 404「用户不存在」；删除事务锁定目标用户行，与账号修改/所有权转让串行。
- 硬删除用户行，并清理登录凭据与会话（`sessions`、`auth_identities`、`webauthn_credentials`、`wechat_login_sessions`、`recipient_bind_sessions.created_by`）；成功返回 200 `{"ok": true}`，写入 `user.delete` 审计（detail 记录被删账号的 email/name/role/status 快照）。
- 名下仍拥有通道、投递账号或接收人时返回 409 并列出阻塞项与数量；历史投递随用户级联删除（`deliveries` 及其 legs/targets/notices/待补发 outbox），并清理 `jobs` 表中匹配这些 `delivery_id` 的 `Pending`/`Queued`/终态任务行（`Running` 留给 runner 缺失 no-op）。
- 删除该用户作为操作者（`actor_user_id`）的审计记录；保留其他操作者针对该用户的记录。`invite_codes.created_by` 置 NULL 保留邀请码；`custom_plugins.created_by` 改归操作者。
- 用户管理页按权限矩阵在「编辑」旁展示危险样式「删除」按钮（普通用户行对管理员/所有者展示，管理员行仅所有者展示，所有者行与本人行不展示），点击后用现有 `ConfirmDialog` 确认并经 `stepUp.withStepUp` 调用删除接口，成功后刷新列表，失败展示后端错误（含 409 阻塞说明）。
- 不新增数据库迁移与依赖；归档后同步更新主规格。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `access-control`: 新增管理端用户删除接口的权限矩阵、自删/所有者保护、step-up 与 `user.delete` 审计、活跃资源 409 阻塞、历史投递与队列任务级联清理、审计/邀请码/插件创建者引用处置，以及硬删除后邮箱与用户名释放。
- `frontend-console`: 新增用户管理页按角色显示「删除」按钮、确认弹窗、step-up 调用、成功刷新与失败错误展示要求。

## Impact

- 后端：`backend/src/api/admin/mod.rs`、`backend/src/api/admin/users.rs`、`backend/src/services/users.rs`、`backend/src/db/queries/users.rs`、`backend/src/db/queries/audit.rs`、`backend/src/db/queries/invites.rs`、`backend/src/db/queries/custom_plugins.rs`、`backend/src/db/queries/deliveries.rs`、`backend/src/services/queue.rs` 及必要的会话清理查询；`backend/tests/admin_it.rs` 等集成测试。
- 前端：`web/app/(console)/users/page.tsx` 及相关的纯函数/类型（若抽取权限判定 helper 则同步单测）。
- 接口：新增 `DELETE /api/admin/users/{user_id}`；错误响应继续使用 `{"detail":"中文信息"}`；不改变现有 `GET/PATCH /api/admin/users` 与其权限矩阵。
- 数据与运维：删除不可恢复；无数据库结构变更；删除包含硬删除用户行、级联删除历史投递与清理队列任务，需严格在事务内完成并遵守所有者/活跃资源保护。
- OpenSpec：新增 `access-control` 与 `frontend-console` 增量规格；不修改 `owner/admin/user` 既有角色定义与引导流程。