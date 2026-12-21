# Design

## Context

参见 `proposal.md` 的 Why 与 `specs/` 下的增量需求。当前基线是 PR #47 合并后的 `owner` / `admin` / `user` 三级权限：

- `backend/src/api/admin/users.rs` 已有 `GET /api/admin/users`、`PATCH /api/admin/users/{user_id}` 与 `POST /api/admin/owner/transfer`；`/api/admin/users/{user_id}` 挂在 `require_admin_step_up_mw` 下（管理员/所有者共用 + 10 分钟 step-up）。
- `backend/src/services/users.rs::admin_update_user` 已使用 `queries::users::find_by_id_for_update` 锁定目标行并维护角色边界；`transfer_ownership` 先锁当前所有者行，再锁目标管理员行。
- 指向 `users(id)` 的外键现有 13 处且均无级联：`auth_identities`、`webauthn_credentials`、`sessions`、`invite_codes.created_by`（可空）、`admin_audit_logs.actor_user_id`（可空）、`channels`、`delivery_accounts`、`recipients`、`deliveries`、`delivery_legs`、`delivery_notices`、`recipient_bind_sessions.created_by`、`wechat_login_sessions`；另有 `custom_plugins.created_by`（`NOT NULL`、无外键）。`deliveries` 已有向 `delivery_legs`、`delivery_leg_targets`、`delivery_notices`、`wechat_pending_outbox` 的 `ON DELETE CASCADE`。
- `delivery_notices.delivery_id` 可为空（纯提醒），仅按 delivery 级联无法清干净；`jobs` 表由 `apalis-mysql` 在 `PushQueue::connect` 时创建，不在 SQL 迁移中，测试夹具默认 `state.queue = None` 时可能没有该表；队列任务 JSON 已使用 `JSON_EXTRACT(CAST(job AS CHAR CHARACTER SET utf8mb4), '$.owner_user_id')` 的既有模式。
- 前端 `web/app/(console)/users/page.tsx` 已有 `useConfirm`、`useStepUp`、`ConfirmDialog`、`StepUpDialog` 与 `canEditUser` 隐藏惯例；现有删除按钮统一使用 `size="sm" variant="ghost"`，按钮组件已提供 `destructive` 变体。

## Goals / Non-Goals

**Goals:**

- 在单个数据库事务内完成硬删除，并满足三级权限矩阵与 owner/自删保护。
- 保持既有 `PATCH` 与所有权转让的并发安全模型：目标用户行 `FOR UPDATE` 串行化角色判定。
- 完整处理所有指向 `users` 的外键与逻辑引用，避免悬空引用或删除中断。
- 清理历史投递及其队列任务，保证删除后不再残留投递正文或无效任务。
- 在用户管理页提供与角色边界一致、使用现有确认弹窗与 step-up 流程的删除入口。

**Non-Goals:**

- 不新增角色、权限体系或所有者删除路径；不实现普通用户自助注销。
- 不修改已有「停用」流程与 `GET/PATCH /api/admin/users` 的权限矩阵。
- 不引入数据库迁移、软删除或匿名化墓碑账号；不重构队列实现。
- 不改变其他资源的删除规则（投递账号、接收人、通道、自定义插件等）。

## Decisions

### 1. 接口与事务边界

- 路由：在 `backend/src/api/admin/mod.rs` 的 `/api/admin/users/{user_id}` 资源上增加 `web::delete().to(users::delete_user)`，沿用 `require_admin_step_up_mw`；处理器读取 `AuthUser`、`client_ip` 后调用新的 `services::users::admin_delete_user`。
- 服务开始即 `pool.begin()`，用现有 `queries::users::find_by_id_for_update` 锁定目标行（与 `PATCH`、`transfer_ownership` 同一把行锁），再按顺序校验：
  1. 目标不存在 → 404「用户不存在」；
  2. `target.id == actor.id` → 400「不能删除自己的账号」（同时覆盖 owner 自删）；
  3. `!is_owner(actor) && target.role != ROLE_USER` → 403「仅所有者可删除管理员账号」（管理员不能删除管理员或 owner）；
  4. 防御性检查 `target.role == ROLE_OWNER` → 拒绝（唯一 owner 下只可能是自己，已被第 2 步拦截）。
- 选择原因：与 `admin_update_user` 一样把角色读取与判定放在锁内，避免「检查时是 user、删除时已被转让成 owner」的 TOCTOU；沿用同一路由中间件即可继承 step-up 与「仅管理员可操作」拦截，不另写中间件。

### 2. 活跃资源阻塞（409）

- 在目标行锁内统计 `channels`、`delivery_accounts`、`recipients` 三表 `WHERE owner_user_id = ?` 的数量；任一非零即返回 `AppError::conflict`，消息按非零项拼接，例如「该用户名下仍有资源：2 个通道、1 个投递账号、3 个接收人。请先清理或改用停用」。
- 选择原因：与现有「投递账号/接收人被通道引用返回 409」的保护一致，避免级联误删线上 Webhook 资源或跨表级联复杂度；`channels` 等表指向 `users` 的外键是 `RESTRICT`，锁住父行还会阻塞并发的子行插入（InnoDB 外键检查需要父行共享锁），从而关闭阻塞检查的并发窗口。
- 备选：级联删除或转移资源到操作者——会误停线上推送、破坏归属并触发唯一名称冲突，不采用。

### 3. 历史投递与队列任务清理

- 在同一事务内按以下顺序执行：
  1. 若 `information_schema.tables` 中存在当前库的 `jobs` 表，执行 `DELETE FROM jobs WHERE job_type LIKE 'push%' AND status IN ('Pending','Queued','Done','Failed','Killed') AND JSON_EXTRACT(CAST(job AS CHAR CHARACTER SET utf8mb4), '$.delivery_id') IN (SELECT id FROM deliveries WHERE owner_user_id = ?)`；保留 `Running` 行。该 SQL 放在 `backend/src/services/queue.rs` 的新 helper 中，复用既有 `pending_for_user` 的 JSON 提取写法与 `LIKE 'push%'` 多分片覆盖方式。
  2. `DELETE FROM deliveries WHERE owner_user_id = ?`，由既有外键级联移除 `delivery_legs`、`delivery_leg_targets`、`delivery_notices`、`wechat_pending_outbox`。
  3. `DELETE FROM delivery_legs WHERE owner_user_id = ?` 与 `DELETE FROM delivery_notices WHERE owner_user_id = ?` 兜底清理纯提醒（`delivery_id IS NULL`）及潜在归属不一致残留。
- 选在删 `deliveries` 之前清理 `jobs`，否则子查询已为空；`jobs` 表存在性检查避免测试或未初始化队列的环境因表不存在而失败。`Running` 保留时 runner 首次查询 `delivery_legs::find_by_id` / `deliveries::find_by_id` 缺失即返回空 outcome（已有逻辑），不会误发。
- 备选：阻塞存在历史投递的用户或把历史转给操作者——前者让几乎全部真实用户不可删除，后者改变归属且需要额外产品语义，均不采用。

### 4. 凭据、审计与逻辑引用清理

- 在同一事务内删除：`sessions`、`auth_identities`、`webauthn_credentials`、`wechat_login_sessions WHERE owner_user_id = ?`、`recipient_bind_sessions WHERE created_by = ?`；删除 `admin_audit_logs WHERE actor_user_id = ?`；`UPDATE invite_codes SET created_by = NULL WHERE created_by = ?`；`UPDATE custom_plugins SET created_by = ? WHERE created_by = ?`（新值为操作者 ID）；最后 `DELETE FROM users WHERE id = ?`。
- 事务提交后调用 `record_audit_best_effort` 写 `action="user.delete"`、`target_type="user"`、`target_id`、detail 快照（`email`/`name`/`role`/`status`）、`actor_user_id=操作者`、`ip`。由于禁止自删，操作者必然不是被删用户，这条审计不会被前面的 actor 清理误删；审计失败只打 `tracing::warn!`。
- 选择原因：数据库外键全部是 `RESTRICT`，删除顺序必须覆盖所有引用；`invite_codes.created_by` 可空且界面/权限不依赖创建者，置 NULL 保留邀请码；`custom_plugins.created_by` 为 `NOT NULL` 且无外键，改归操作者避免悬空；删除被删用户作为 actor 的审计记录满足已确认的语义，其他操作者对该用户的操作记录保留。
- 备选：把审计 actor 置 NULL 会显示为「系统」且改变审计列表语义，不采用；为 `users` 增加软删除状态与停用重叠，不采用。

### 5. 前端交互

- 在 `web/lib/users.ts` 提供纯函数 `canDeleteUser(me, user)`（`me` 只依赖 `id`/`role`，避免引入 React 上下文模块）：`user.id !== me.id && (me.role === "owner" ? user.role !== "owner" : user.role === "user")`，并在 `web/app/(console)/users/page.tsx` 使用，与 `canEditUser` 一样对无权行直接不渲染按钮；纯函数配套 `web/lib/users.test.js` 覆盖管理员与所有者视角。
- 操作列在「编辑」旁渲染 `size="sm" variant="destructive"` 的「删除」按钮；点击调用现有 `confirmDialog.ask({ title: "删除用户", description, action })`，描述包含 `user.name || user.email`、历史投递一并删除且不可恢复、活跃资源阻塞提示；`action` 内用 `stepUp.withStepUp(() => api(...DELETE...))`，成功 `setNotice(...)` 并 `users.reload()`，失败由 `useConfirm` 写入页面 `ErrorAlert`。不需要额外的邮箱输入确认。
- 选择原因：与「转让所有权」及邀请码作废共用同一个 `useConfirm` / `StepUpDialog`，行为（step-up 过期弹窗并重试一次、失败保留页面错误）已被现有测试与用户习惯验证。

## Risks / Trade-offs

- [删除不可恢复：级联删除历史投递、outbox 与目标用户审计] → 确认弹窗明确提示；`user.delete` 审计留存被删账号快照；运维依赖数据库备份回滚。
- [直接操作 apalis `jobs` 表并依赖任务 JSON 的 `$.delivery_id` 字段] → 集中放在 `services/queue.rs` helper，沿用 `pending_for_user` 的既有约定；集成测试用真实 `PushQueue::connect` 或插入任务行验证 `Pending/Queued/终态` 删除与 `Running` 保留。
- [删除与 worker 执行并发] → 仅删除非 `Running` 行；在途任务可能已通过 `find_by_id` 读到 leg，但后续删除会触发失败或 0 行更新，不会重新入队；`Running` 行最终由 apalis vacuum 清理。
- [活跃资源阻塞查询与资源创建并发] → 目标用户行 `FOR UPDATE` 阻塞新的子表外键插入；计数在锁后读取，已提交资源可见。
- [目标角色与所有权转让/PATCH 并发] → 删除锁目标行；转让先锁 owner 行再锁目标，`PATCH` 锁目标行；并发结果由锁顺序决定且不会删除新 owner（重新读取锁定行上的 `role` 后拒绝）。
- [`jobs` 表在部分环境不存在] → 通过 `information_schema.tables` 检查后跳过；生产启动由 `PushQueue::connect` 建表，不影响实际清理。
- [新增指向 users 的外键表可能遗漏] → 服务内集中列出清理顺序并加注释，集成测试覆盖当前全部 13 处外键与 `custom_plugins` 逻辑引用及清理后成功删除。

## Migration Plan

- 无数据库结构变更与数据迁移，前端与后端的发布可同步上线；旧客户端忽略新接口不受影响。
- 回滚：回退本次代码即可撤销路由与按钮；已执行硬删除的用户与关联历史无法通过回退恢复，需要数据库备份，且删除后释放的邮箱/用户名可被重新注册。

## Open Questions

无。