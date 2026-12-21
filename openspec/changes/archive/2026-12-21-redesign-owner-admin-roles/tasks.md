# Tasks

## 1. 数据库迁移与唯一所有者约束

- [x] 1.1 新增 `backend/migrations/20261224000000_owner_admin_roles.sql`：按“启用 `super_admin` 中 `id` 最小者转 `owner`、其余 `super_admin`（含停用）转 `admin`，无启用超管时不产生 owner”的规则转换角色，并添加 `owner_guard` 生成列与唯一索引 `uq_users_single_owner`；验证方式：在 MySQL 8.4 与 MariaDB 11.8 的测试库上执行迁移，确认枚举转换结果与第二个 `owner` 写入被唯一约束拒绝。
- [x] 1.2 在 `backend/tests/bootstrap_it.rs` 增加存量角色迁移用例：多个启用超管取最小 id、全部停用超管不产生 owner、无超管保持不变、唯一约束拒绝第二个 owner；验证方式：分别使用 MySQL 8.4 与 MariaDB 11.8 运行 `cargo test --test bootstrap_it --all-features migration_and_role`（或新增对应用例名）。

## 2. 后端角色模型、鉴权与业务权限

- [x] 2.1 更新 `backend/src/db/models.rs` 与 `backend/src/db/queries/users.rs`：以 `ROLE_OWNER` / `ROLE_ADMIN` / `ROLE_USER` 与三值 `ROLES` 替换 `ROLE_SUPER_ADMIN`，新增查询活跃 owner、按条件锁定用户行、查询启用的 owner/admin 邮箱等能力，移除超管专用查询；验证方式：在全仓无 `super_admin` / `require_super_admin` / `is_super_admin` 残留，并运行 `cargo test --lib --all-features`。
- [x] 2.2 更新 `backend/src/services/users.rs` 与 `backend/src/services/alerts/mod.rs`：实现管理员/owner 共用权限判定、owner 专属判定、`admin_update_user` 的角色边界与 owner 保护、所有权转让事务（锁行、校验活跃管理员、交换角色、写 `owner.transfer` 审计），以及向启用 owner/admin 发送告警邮件；验证方式：补齐并运行 `services/users.rs` 单元测试与 `cargo test --lib --all-features`。
- [x] 2.3 更新 `backend/src/api/mod.rs`、`backend/src/api/admin/mod.rs`、`backend/src/api/admin/users.rs`、`backend/src/api/delivery.rs` 及 `api/admin/{channels,plugins,stats}.rs`、`services/delivery/identity.rs`：拆分管理员/owner 与 owner 专属的普通/step-up 中间件，按资源挂载 `/api/admin/*` 路由，新增 `POST /api/admin/owner/transfer` 处理器，并将 `/api/admin/alerts` 与所有全局数据范围判断切换为新 helper；验证方式：`cargo check --all-targets --all-features`，并验证普通用户访问共享管理接口返回「仅管理员可操作」、管理员访问设置/OAuth/转让返回「仅所有者可操作」。
- [x] 2.4 更新 `backend/src/config.rs`、`backend/src/bootstrap.rs` 与 `backend/src/api/admin/settings.rs`：把引导环境变量与配置字段改为 `BOOTSTRAP_OWNER_*`（不再读取旧变量），实现活跃 owner 跳过、无活跃 owner 时创建/密码匹配提升或恢复、不得创建第二个 owner 的幂等引导，`BootstrapSummary` 字段改为 `owner_created` / `owner_promoted`，并将 `deployment.bootstrap_admin_configured` 更名 `bootstrap_owner_configured`；验证方式：运行 `cargo test --lib --all-features` 与 bootstrap 相关集成用例。
- [x] 2.5 更新后端全部测试夹具与集成用例（`backend/tests/admin_it.rs`、`auth_it.rs`、`bootstrap_it.rs` 及其他 Config 构造处），覆盖 owner/admin/user 权限矩阵、管理员无法提交 `role` 或编辑管理员/owner、owner 不可被停用/降级、所有权转让成功/失败/step-up、告警收件人、bootstrap 新变量与恢复语义；验证方式：在 MySQL 8.4 与 MariaDB 11.8 上分别运行 `cargo test --all-features`，确认八个集成套件全部通过。
- [x] 2.6 更新 `README.md`、`.env.example`、`AGENTS.md` 中角色说明、权限表、`BOOTSTRAP_OWNER_*` 示例、升级迁移与启动步骤；验证方式：通读 diff，确认文档中不再出现 `super_admin`/`BOOTSTRAP_ADMIN_*` 作为当前配置或角色描述（仅可出现在历史迁移说明中）。

## 3. 前端角色与页面交互

- [x] 3.1 更新 `web/lib/types.ts`、`web/lib/me.tsx`、`web/lib/system-settings.ts` 与 `web/lib/system-settings.test.js`：`Role` 改为 `owner | admin | user`，角色标签改为「所有者/管理员/普通用户」，新增 `isOwner` / `isAdminOrOwner` 并移除 `isSuperAdmin`，`DeploymentInfo.bootstrap_owner_configured` 与「引导所有者」文案及测试同步；验证方式：运行 `bun run test` 与 `bun run typecheck`。
- [x] 3.2 更新 `web/app/(console)/layout.tsx` 及 `plugins`、`audit`、`dashboard`、`logs`、`bots`、`account`、`settings`、`security` 页面：管理员导航显示插件/用户/审计并隐藏系统设置，owner 显示全部管理入口；非 owner 访问系统设置显示「仅所有者可访问」且不请求设置接口；安全设置页仅 owner 展示注册开关与 OAuth2 提供方管理区；其余页面把超管判定替换为角色 helper；验证方式：`bun run typecheck` 通过并逐页核对导航与空态文案。
- [x] 3.3 更新 `web/app/(console)/users/page.tsx`：角色选项只保留普通用户/管理员；管理员仅能完整编辑普通用户行、自己的行仅允许改用户名，隐藏其他管理员与 owner 的编辑入口；owner 可编辑所有账号且自己的角色/状态禁用；owner 在活跃管理员行显示「转让所有权」，经确认框与 step-up 调用 `POST /api/admin/owner/transfer`，并处理成功/失败提示；验证方式：`bun run typecheck` 与 `bun run build` 通过，并人工检查各角色界面状态。
- [x] 3.4 检查前端测试与静态构建：确认无残留 `super_admin` / `isSuperAdmin` / `bootstrap_admin_configured` 引用，运行 `bun run test`、`bun run typecheck`、`bun run build` 并全部通过。

## 4. 集成验证与收尾

- [x] 4.1 运行后端完整质量门禁：`cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`、`cargo test --all-features`（MySQL 8.4 与 MariaDB 11.8 各执行一次八个集成套件）；确认全部通过。
- [x] 4.2 运行前端完整质量门禁：`bun run test`、`bun run typecheck`、`bun run build`；确认全部通过。
- [x] 4.3 端到端手工验收：空库以 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD` 启动确认创建 owner；存量库升级确认角色迁移与 owner 选择；验证 owner 可访问系统设置/OAuth2/转让与管理员任免，管理员可访问插件/用户/邀请码/审计/告警及全站投递数据但被系统设置与 OAuth 管理拒绝，普通用户仍按 `owner_user_id` 隔离；验证停用管理员不再收到告警邮件。

## Workflow follow-up

- 评审通过后按 OpenSpec 归档流程合并增量规格并归档本变更。
- 归档前确认所有任务已完成且 `openspec validate redesign-owner-admin-roles --type change --strict` 通过。