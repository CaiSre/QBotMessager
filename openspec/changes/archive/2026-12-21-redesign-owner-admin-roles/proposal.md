# Proposal

## Why

当前系统只有 `super_admin` 与 `user` 两级角色：首个引导账号与后续提升的超级管理员权限完全相同，无法保护初始账号，也无法区分“所有者”与可多名并存的日常管理员；同时系统设置、OAuth2 提供方与用户管理都集中在一个不受约束的超管角色上。需要改为唯一的 `owner`（所有者）、可多名的 `admin`（管理员）与普通 `user` 三层权限架构，把高影响配置与角色任免收拢到单例所有者，同时让管理员承担日常运维。

## What Changes

- **BREAKING** 将 `users.role` 改为三值枚举 `owner` / `admin` / `user`，移除 `super_admin` 且不保留兼容别名；通过事务校验与数据库唯一约束保证全系统最多一个 `owner`。
- **BREAKING** 引导环境变量改名为 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD`，不再读取旧 `BOOTSTRAP_ADMIN_*`。空库仅由引导创建首位 owner；已存在活跃 owner 时引导一律跳过；无活跃 owner 时按“邮箱不存在则创建、已存在且密码匹配则提升/恢复”产生 owner，不受其他管理员数量影响。
- **BREAKING** 存量迁移：取启用的 `super_admin` 中 `id` 最小者为 `owner`，其余 `super_admin`（含停用）转为 `admin`；没有启用 `super_admin` 时迁移后无 owner，等待引导恢复。
- 新增所有者保护与转让：`owner` 不可被停用、降级或通过普通用户编辑接口修改；仅 owner 可将所有权在线转让给活跃 `admin`，转让接口为 `POST /api/admin/owner/transfer`（请求体 `{ "user_id": <目标管理员 ID> }`），要求 step-up、目标无需确认、立即生效，原 owner 降为 `admin`。
- 权限分层：系统设置（含注册开关）、OAuth2 提供方管理、管理员任免与所有权转让仅 owner 可操作；管理员与 owner 共用全站投递数据、插件管理、邀请码管理、审计日志、告警查看与完整用户列表只读；管理员只能对普通用户执行启停与改名，不能提交 `role` 字段或修改管理员/owner；管理员与 owner 均可修改自己的用户名但不能修改自己的角色或状态。
- 告警邮件收件人从启用 `super_admin` 改为所有启用的 owner 与管理员；管理写操作的 step-up 要求同时覆盖 owner 与管理员，读取仅校验角色。
- 统一权限错误契约与中文文案：普通用户访问管理接口返回 403「仅管理员可操作」；访问 owner 专属接口返回 403「仅所有者可操作」；管理员提交角色字段返回 403「仅所有者可任免管理员」；修改管理员或 owner 返回 403「仅所有者可修改管理员账号」；PATCH 直接设置 `role=owner` 返回 400「所有者只能通过转让产生」。
- 前端控制台：角色标签改为「所有者」「管理员」「普通用户」；管理员导航隐藏「系统设置」，直接访问显示「仅所有者可访问」；安全设置页拆分个人区与 owner 管理区；用户管理页按角色限制编辑与角色选项，owner 在活跃管理员行提供「转让所有权」操作；系统设置页仅 owner 可访问。
- 系统设置的只读启动信息字段 `bootstrap_admin_configured` 同步更名为 `bootstrap_owner_configured`，页面文案改为表示引导所有者配置状态。
- 同步更新受影响的 OpenSpec 主规格、README、`.env.example`、日志文案与测试；不引入新依赖，不新增表，仅通过新迁移转换角色并添加唯一约束。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `access-control`: 角色模型改为 `owner` / `admin` / `user`，重写路由鉴权分层、用户与角色管理边界、owner 唯一性与转让、邀请码/审计/告警权限、全站数据范围与错误文案。
- `service-runtime`: 首次引导改读 `BOOTSTRAP_OWNER_*` 并改为 owner 唯一语义；新增存量角色迁移与唯一约束；环境变量边界与只读部署信息字段更名。
- `runtime-settings`: `GET/PATCH /api/admin/settings` 改为仅 owner 可访问，管理员读写均 403；只读启动信息字段更名为 `bootstrap_owner_configured`；设置操作场景主体改为所有者。
- `oauth-identity`: OAuth2 提供方 CRUD 从超管专属改为 owner 专属。
- `frontend-console`: 导航、安全设置页、用户管理页、系统设置页与角色文案按三层角色调整，新增所有权转让交互。
- `bot-channel-admin`: 插件与自定义插件管理改由管理员与 owner 共用，全站计数对管理员与 owner 生效；投递账号管理主体表述更新。
- `wechat-ilink-delivery`: 微信登录会话管理改由投递账号所有者或管理员/owner 角色执行；系统设置说明场景主体改为 owner。
- `account-auth`: 使用系统设置修改会话与 Cookie 参数的操作主体由管理员改为 owner。
- `data-retention`: 修改保留窗口与清理间隔的操作主体由管理员改为 owner。
- `push-queue`: 修改队列上限的操作主体由管理员改为 owner。
- `qq-delivery`: 修改 QQ 推送设置（`qq_host`、QPS/QPM 等）的操作主体由管理员改为 owner。

## Impact

- 后端：`backend/src/config.rs`、`bootstrap.rs`、`db/models.rs`、新增角色迁移 SQL、`db/queries/users.rs`、`services/users.rs`、`api/mod.rs`、`api/admin/`（`mod.rs`、`users.rs`、`settings.rs`、`oauth.rs`、`plugins.rs`、`stats.rs`、`channels.rs`、`audit.rs`、`alerts.rs`）、`api/delivery.rs`、`services/delivery/identity.rs`、`services/alerts/mod.rs` 及全部集成测试夹具与用例。
- 前端：`web/lib/types.ts`、`me.tsx`、`system-settings.ts`、`web/app/(console)/layout.tsx`、`users/page.tsx`、`security/page.tsx`、`settings/page.tsx`、`plugins/page.tsx`、`audit/page.tsx`、`dashboard/page.tsx`、`logs/page.tsx`、`bots/page.tsx`、`account/page.tsx` 及相关测试。
- 接口：用户角色字段取值变更；新增 `POST /api/admin/owner/transfer`；部分 `/api/admin/*` 由仅超管改为 owner 专属或管理员/owner 共用；`/api/admin/settings` 的 `deployment.bootstrap_admin_configured` 更名为 `bootstrap_owner_configured`；错误响应保持 `{"detail":"中文信息"}`。
- 数据与运维：既有部署升级必须改用 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD`；迁移将现有超管转换为 owner/admin 并添加唯一 owner 约束；旧 `super_admin` API 调用与旧引导变量不再兼容。
- 文档：`README.md`、`.env.example`、`AGENTS.md`（若涉及角色描述）及 `openspec/specs/` 相关主规格。