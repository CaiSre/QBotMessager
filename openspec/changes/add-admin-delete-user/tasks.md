# Tasks

## 1. 后端删除接口与数据清理

- [x] 1.1 在 `backend/src/services/queue.rs` 新增清理 helper：先查询 `information_schema.tables` 判断当前库是否存在 `jobs` 表（不存在时跳过），存在时删除 `job_type LIKE 'push%'`、`status IN ('Pending','Queued','Done','Failed','Killed')` 且负载 `$.delivery_id` 属于目标用户 deliveries 的任务行，保留 `Running` 行；验证方式：`cargo test --lib --all-features` 通过，并在 `admin_it` 删除用户用例中分别覆盖无 `jobs` 表与有队列任务行（含 `Running`）的场景。
- [x] 1.2 在 `backend/src/api/admin/mod.rs` 为 `/api/admin/users/{user_id}` 资源增加 `DELETE` 路由，并在 `backend/src/api/admin/users.rs` 增加 `delete_user` 处理器（从 `AuthUser` 取操作者、`client_ip` 取来源地址，调用 `services::users::admin_delete_user`，成功返回 200 `{"ok": true}`）；验证方式：`cargo check --all-targets --all-features` 通过，且 `admin_it` 中普通用户访问返回 403「仅管理员可操作」、step-up 过期返回 403「请重新验证身份后再操作」。
- [x] 1.3 在 `backend/src/services/users.rs` 实现 `admin_delete_user` 的事务与权限骨架：开启事务后用 `find_by_id_for_update` 锁定目标行；目标不存在返回 404「用户不存在」，删除自己返回 400「不能删除自己的账号」，管理员删除管理员或所有者返回 403「仅所有者可删除管理员账号」，对 `owner` 目标做防御性拒绝；事务提交后调用 `record_audit_best_effort` 写 `user.delete` 审计（`target_type="user"`、`target_id`、detail 记录 `email`/`name`/`role`/`status` 快照）；验证方式：在 `backend/tests/admin_it.rs` 增加用例覆盖管理员删普通用户成功、管理员删管理员/所有者 403、所有者删管理员成功、自删 400、目标不存在 404、所有权转让后新所有者删除原所有者成功、审计快照与审计写入失败不阻断，并运行 `cargo test --test admin_it --all-features`。
- [x] 1.4 在 `admin_delete_user` 内实现活跃资源阻塞与凭据/会话清理：锁定目标行后统计 `channels`、`delivery_accounts`、`recipients` 中 `owner_user_id = 目标` 的数量，任一非零返回 409 并列出非零项及数量；随后在事务内删除 `sessions`、`auth_identities`、`webauthn_credentials`、`wechat_login_sessions`（`owner_user_id`）与 `recipient_bind_sessions`（`created_by`）；验证方式：`admin_it` 用例断言存在阻塞资源时返回 409 且用户/资源/历史不变、清理后重试成功、被删用户旧 token 请求返回 401「未登录」、上述凭据与临时会话行全部清空。
- [x] 1.5 在 `admin_delete_user` 内实现历史与引用清理：调用 1.1 的队列 helper；删除目标 `owner_user_id` 的 `deliveries`（依赖外键级联移除 `delivery_legs`/`delivery_leg_targets`/`delivery_notices`/`wechat_pending_outbox`），再按 `owner_user_id` 兜底删除 `delivery_legs` 与 `delivery_notices`（含 `delivery_id IS NULL` 纯提醒）；删除 `admin_audit_logs` 中 `actor_user_id = 目标` 的记录；将 `invite_codes.created_by` 置 NULL；将 `custom_plugins.created_by` 改归操作者；最后删除 `users` 行；验证方式：`admin_it` 用例覆盖历史投递（含待补发与纯提醒）删除且其他用户历史保留、`jobs` 状态过滤（`Running` 保留）、目标 actor 审计被删而其他操作者对目标的 `user.update` 与本次 `user.delete` 保留、邀请码仍可列出/作废、自定义插件 `created_by = 操作者`、被删邮箱与用户名可重新邀请注册。
- [x] 1.6 更新 `README.md`（权限说明与 API 表）与 `AGENTS.md`（用户管理规则），补充 `DELETE /api/admin/users/{user_id}`、权限矩阵、所有者保护、409 活跃资源阻塞、历史/队列/审计/邀请码/插件引用清理与持久化语义；验证方式：通读 diff，确认文档与 `openspec/changes/add-admin-delete-user/specs/` 的行为一致且无旧角色措辞。

## 2. 前端用户管理页删除入口

- [x] 2.1 新增 `web/lib/users.ts` 纯函数 `canDeleteUser(me, user)`（自身行、owner 行、admin/owner 角色矩阵）与 `web/lib/users.test.js` 单元测试，覆盖管理员只看普通用户行、所有者看普通用户与管理员行、本人与 owner 行始终为 false；验证方式：`bun run test` 通过。
- [x] 2.2 更新 `web/app/(console)/users/page.tsx`：按 `canDeleteUser(me, user)` 在操作列「编辑」旁渲染 `size="sm" variant="destructive"` 的「删除」按钮；点击后用现有 `confirmDialog.ask` 弹出标题为「删除用户」的确认框（描述含目标用户名或邮箱、历史记录一并删除且不可恢复、活跃资源阻塞提示），`action` 内通过 `stepUp.withStepUp` 调用 `DELETE /api/admin/users/{id}`，成功设置成功提示并 `users.reload()`，失败沿用 `useConfirm` 错误展示；验证方式：`bun run typecheck` 与 `bun run build` 通过，并核对管理员/所有者页面按钮可见性、确认/取消、step-up 过期重试与 409 错误展示。

## 3. 集成验证

- [x] 3.1 运行后端完整质量门禁：`cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`、`cargo test --all-features`（MySQL 8.4 与 MariaDB 11.8 各执行一次八个集成套件）；验证方式：全部命令通过。
- [x] 3.2 运行前端质量门禁：`bun run test`、`bun run typecheck`、`bun run build`；验证方式：全部通过。
- [x] 3.3 端到端验收（MySQL/MariaDB + 构建后的静态前端）：管理员删除普通用户成功、尝试删除管理员/所有者 403；所有者删除管理员成功、删除自己 400；目标有活跃资源返回 409，清理后删除成功且旧会话失效、历史记录与队列任务清理、原邮箱可重新注册；验证方式：真实服务请求与页面操作结果符合预期。

## Workflow follow-up

- 评审通过后按 OpenSpec apply 流程实施本变更任务。
- 完成后运行验证/归档流程，合并增量规格并归档 `add-admin-delete-user`。
- 归档前确认 `openspec validate add-admin-delete-user --type change --strict --no-interactive` 通过。