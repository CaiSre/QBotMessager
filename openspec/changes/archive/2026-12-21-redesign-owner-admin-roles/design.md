# Design

## Context

当前 `users.role` 只有 `super_admin` / `user` 两值（`backend/src/db/models.rs`），`/api/admin/*` 统一挂 `require_super_admin_step_up_mw`（`backend/src/api/mod.rs`），首个引导账号与后续提升的超管权限完全相同，且 `bootstrap.rs` 用“系统不存在其他启用超管”防止全部超管消失。前端以 `isSuperAdmin` 单点控制管理菜单、用户/插件/审计/设置页面与全局数据视图；告警收件人查询固定筛 `super_admin`。

约束：
- 必须同时兼容 MySQL 8.4 与 MariaDB 11.8，禁止改初始迁移 SQL；角色迁移只能新增迁移文件。
- `authenticate` 每次请求从数据库解析会话用户，角色变更无需额外会话失效即可在下一请求生效。
- 管理接口统一保持在 `/api/admin/*` 下，前端为静态导出，权限最终由后端中间件与服务层判定。
- 现有 step-up 窗口（10 分钟）、`{"detail":"中文信息"}` 错误契约与用户资源 `owner_user_id` 隔离不能退化。

## Goals / Non-Goals

**Goals:**
- 落地 `owner` / `admin` / `user` 三层角色，唯一 owner 由事务与数据库约束保证，且不可停用/降级。
- 将系统设置、OAuth2 提供方、管理员任免与所有权转让收拢为 owner 专属；其余管理能力与全站投递数据由 owner 与管理员共用。
- 兼容 MySQL/MariaDB 的存量角色迁移、唯一约束与新的 bootstrap 恢复语义。
- 前端按角色展示导航、安全设置页、用户管理页与系统设置页，并提供所有权转让交互。

**Non-Goals:**
- 不实现自定义权限矩阵、多 owner、管理员仅分配部分模块或资源级分享。
- 不提供 `super_admin` API 兼容别名、旧 `BOOTSTRAP_ADMIN_*` 回退或自动回滚迁移。
- 不改变个人安全（通行密钥、OAuth 绑定）、step-up 实现、邀请码注册规则（固定普通用户）与投递链路。
- 不增加用户删除接口或目标用户确认所有权转让的流程。

## Decisions

### 1. 角色模型与唯一 owner 约束

- `backend/src/db/models.rs` 用 `ROLE_OWNER`、`ROLE_ADMIN`、`ROLE_USER` 与三值 `ROLES` 替换 `ROLE_SUPER_ADMIN`。
- 新增迁移 `backend/migrations/20261224000000_owner_admin_roles.sql`：
  1. 先把“启用的 `super_admin` 中 `id` 最小者”转为 `owner`（无启用超管时该步零行），再把剩余 `super_admin`（含停用）全部转为 `admin`。选择 owner 用派生表包一层子查询，避免 MySQL 的“不能在子查询中引用被更新表”限制，MariaDB 同样适用。
  2. 增加生成列 `owner_guard TINYINT GENERATED ALWAYS AS (IF(role = 'owner', 1, NULL)) STORED` 与唯一索引 `uq_users_single_owner(owner_guard)`。MySQL/MariaDB 唯一索引允许多个 `NULL`，因此仅 `owner` 行非 NULL，第二个 owner 的插入或更新由数据库拒绝。
- 不把唯一性只放在应用层：并发转让/手工写库时仍会由数据库兜底。现有用户查询都显式列字段，新增生成列不会影响 `User` 行结构。
- 备选方案：用 `owner_user_id` 单独存在系统设置里——会在启动与并发下引入额外一致性窗口，故不采用。

### 2. 鉴权中间件与路由分层

`backend/src/api/mod.rs` 增加共享的授权辅助与两组中间件：
- `require_admin_mw` / `require_admin_step_up_mw`：允许 `admin` 与 `owner`；普通用户返回 403「仅管理员可操作」；非 GET/HEAD 要求 step-up。
- `require_owner_mw` / `require_owner_step_up_mw`：只允许 `owner`；管理员与普通用户返回 403「仅所有者可操作」；非 GET/HEAD 要求 step-up。
- 停用账号仍统一返回 403「账号已停用」。

`/api/admin` 作用域不再整体挂超管中间件，改为按资源挂载，保持路径不变：
- 仅 owner：`/api/admin/settings`、`/api/admin/oauth-providers`、`/api/admin/owner/transfer`。
- 管理员与 owner 共用：`/api/admin/plugins`、`/api/admin/custom-plugins`、`/api/admin/audit`、`/api/admin/users`、`/api/admin/invites`、`/api/admin/alerts`。
- 注意 `/api/admin/alerts` 当前在 `api/delivery.rs` 中因注册顺序要求提前注册，需同步改为管理员/owner 中间件。

业务层全局数据范围判断统一改用 `users::is_admin_or_owner`，覆盖 `services/users.rs`、`api/admin/{channels,plugins,stats}.rs`、`api/delivery.rs`、`services/delivery/identity.rs` 中的所有 `is_super_admin` 调用；语义是“普通用户只看 `owner_user_id`，管理员与 owner 看全站”，与是否可改配置无关。

### 3. 用户管理边界与 owner 保护

`services/users.rs` 去掉 `require_super_admin` 与“最后一个启用超管”锁定逻辑，改为：
- `list_users` 允许管理员与 owner 只读列出全部用户。
- `admin_update_user` 先校验目标存在，再按 actor 与被改字段判断：
  - 任何账号提交自己的 `role` 或 `status` 均返回 400（沿用现有文案），仅改自己 `name` 允许。
  - 非 owner 提交 `role`（即使值相同）→ 403「仅所有者可任免管理员」。
  - 非 owner 修改管理员或 owner 的状态/名称 → 403「仅所有者可修改管理员账号」。
  - 提交 `role: "owner"` → 400「所有者只能通过转让产生」；合法角色仅 `admin` / `user`。
  - 管理员对普通用户只允许 `name` / `status`；owner 可修改管理员或普通用户的角色、状态、名称。
- `user.update` 审计保持 best-effort，写入 patch 详情。

数据库唯一约束承担 owner 唯一性；不再需要锁定“全部启用超管行”的计数不变式。

### 4. 所有权转让

新增 `POST /api/admin/owner/transfer`，请求体 `{"user_id": <id>}`，挂 owner + step-up 中间件：
- 服务层事务内对当前 `owner` 行与目标用户行按 id 顺序 `FOR UPDATE`，重新确认 actor 仍为 owner、目标存在且为 `active` 的 `admin`。
- 目标不存在返回 404「用户不存在」；目标非活跃管理员返回 400「所有权只能转让给启用的管理员」。
- 事务内先把旧 owner 更新为 `admin`，再把目标更新为 `owner`（保证唯一约束不瞬时冲突），提交后写 `owner.transfer` 审计（`from_user_id`、`to_user_id`）。
- 角色从数据库实时读取，因此转让后原 owner 与管理员的既有会话下一请求即按新角色鉴权；不做全量会话撤销，也不要求目标确认。

### 5. Bootstrap 与角色迁移语义

- `Config` 字段改为 `bootstrap_owner_email` / `bootstrap_owner_password`，只读取 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD`，不再解析旧变量；检测到旧变量存在时只记录告警提示改名，不参与创建。
- `bootstrap::run` 流程：
  1. 两者任一为空：告警后返回。
  2. 规范化邮箱并校验邮箱/密码格式。
  3. 查询是否存在状态为 `active` 的 `owner`：存在则完全跳过（即使配置邮箱不同也不提升/修改）。
  4. 否则若存在任意 `owner` 行（停用或异常数据）：仅当邮箱一致且密码匹配时恢复为 `active` owner；邮箱不同或密码不匹配则告警跳过，绝不创建第二个 owner（唯一约束）。
  5. 无 owner 行：按邮箱查账号。命中时校验密码哈希，匹配则将其提升为 `owner` 并设为 `active`（已有管理员不阻止）；不匹配则跳过。未命中时创建 `owner` 账号。
  6. 引导不创建投递账号、接收人、绑定或通道；重复执行幂等。
- `BootstrapSummary` 字段更名为 `owner_created` / `owner_promoted`，日志文案改为“所有者”。
- 迁移先于引导执行：存量库若有启用超管则已有 owner，引导跳过；若全部停用或无超管则无 owner，由引导按上述规则创建或恢复。

### 6. 告警、设置响应与前端适配

- `services/alerts/mod.rs` 收件人查询改为 `role IN ('owner','admin') AND status='active' AND email <> '' ORDER BY id`；停用管理员自然排除。
- `api/admin/settings.rs` 的只读 `deployment` 字段由 `bootstrap_admin_configured` 改名 `bootstrap_owner_configured`，前端 `DeploymentInfo`、`deploymentRows`（标签改为「引导所有者」）与相关测试同步。
- 前端角色类型与标签：
  - `web/lib/types.ts`：`Role = "owner" | "admin" | "user"`，`ROLE_LABELS` 为「所有者」「管理员」「普通用户」。
  - `web/lib/me.tsx`：新增 `isOwner`、`isAdminOrOwner`，替换/移除 `isSuperAdmin`。
  - `layout.tsx`：`NAV` 普通页面；管理员菜单为插件、用户、审计；「系统设置」仅 owner 显示。
  - `settings/page.tsx`：`isOwner` 才请求设置接口，否则显示「仅所有者可访问」。
  - `security/page.tsx`：`manage = isOwner`，个人通行密钥/OAuth 绑定区保持对所有用户开放。
  - `plugins`、`audit`、`users`、`dashboard`、`logs`、`bots` 等页面的超管判断改为 `isAdminOrOwner`，以保留管理员/owner 的全局数据与视图。
  - `users/page.tsx`：角色选项仅「普通用户」「管理员」；管理员只对普通用户行显示完整编辑、自己所在行仅允许改用户名；owner 可编辑所有账号、自己的行禁用角色/状态；owner 在活跃管理员行显示「转让所有权」，复用 `useConfirm` 与 `useStepUp` 调用转让接口。
- 页面守卫仅用于体验，最终权限仍以后端 403 为准。

### 7. 测试与文档同步

- 后端：更新 `admin_it`、`auth_it`、`bootstrap_it` 及公共夹具中的角色/配置字段；新增或改写管理员/owner 权限矩阵、owner 保护、所有权转让、唯一约束、角色迁移、bootstrap 恢复、告警收件人、`/api/admin/settings` 与 OAuth 提供方访问边界用例；在 MySQL 8.4 与 MariaDB 11.8 两套引擎验证迁移与 DDL。
- 前端：更新 `system-settings.test.js` 与类型/标签断言，并运行 `bun run test`、`bun run typecheck`、`bun run build`。
- 文档：README、`.env.example`、AGENTS.md 中的角色、引导变量、权限表与启动步骤同步为 owner/admin/user。

## Risks / Trade-offs

- [引导环境变量改名破坏旧部署配置] → 不读取 `BOOTSTRAP_ADMIN_*`；启动日志在检测到旧变量时提示迁移，发布说明与 `.env.example` 明确改名。未配置新变量且无 owner 时系统仍可运行但无 owner，不提供系统设置入口。
- [存量多个超管升级后只有一个 owner，其余立即失去系统设置与 OAuth 权限] → 迁移规则确定且可预期（取启用超管中 `id` 最小者），README 升级说明提示先备份并核对目标 owner；如有需要，owner 可再提升管理员。
- [owner 无法被停用/降级且活跃 owner 存在时引导跳过，可能造成操作者遗忘密码后无法进入系统设置] → owner 仍可通过邮箱验证码重置密码或 Passkey 登录；需要长期交接时使用所有权转让；仅在系统无活跃 owner 时由引导按密码匹配恢复。
- [唯一约束依赖生成列/唯一索引在不同数据库的兼容性] → 使用 MySQL 与 MariaDB 均支持的 `GENERATED ALWAYS AS ... STORED` + 允许 NULL 的唯一索引，并在两种引擎集成测试中覆盖；不修改初始迁移，避免既有校验和漂移。
- [管理员看不到系统设置后无法自行开启注册或调整 OAuth] → 这是职责分离的预期结果；管理员保留邀请码、插件、审计与全站投递运维，涉及系统配置的请求由 owner 处理。
- [前端静态页面权限守卫可能被绕过] → 所有管理接口由后端中间件与服务层强制校验；前端守卫仅避免展示无权限入口。

## Migration Plan

1. 升级前备份数据库与旧配置；把部署环境中的 `BOOTSTRAP_ADMIN_EMAIL` / `BOOTSTRAP_ADMIN_PASSWORD` 改为 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD`。
2. 新版本启动时先执行迁移：转换存量角色并创建唯一 owner 约束；随后执行引导：已有活跃 owner 则跳过，否则按新规则创建/恢复 owner。
3. 验证：使用 owner 登录确认系统设置、OAuth2 提供方与所有权转让可用；用管理员确认无法访问系统设置/OAuth 管理但可使用插件、用户、邀请码、审计、告警与全站投递数据；确认普通用户仍按 `owner_user_id` 隔离。
4. 回滚：不提供自动降级迁移；如需回退旧版本，恢复升级前数据库备份与旧环境变量并部署旧镜像。回滚会丢失升级后产生的数据变更，应在维护窗口执行。