# Spec Delta

## MODIFIED Requirements

### Requirement: 角色与账号状态

系统 SHALL 只支持 `owner`（所有者）、`admin`（管理员）与 `user`（普通用户）三种角色，以及 `active` 与 `disabled` 两种状态；全系统最多存在一个 `owner`。鉴权 SHALL 先要求账号 `active`，再按接口要求校验角色；不满足时分别返回 403「账号已停用」、「仅管理员可操作」或「仅所有者可操作」。

#### Scenario: 普通用户访问管理接口

- **WHEN** `user` 角色访问 `/api/admin/*` 接口
- **THEN** 系统返回 403「仅管理员可操作」

#### Scenario: 管理员访问所有者专属接口

- **WHEN** `admin` 角色访问仅所有者可用的接口
- **THEN** 系统返回 403「仅所有者可操作」

#### Scenario: 管理员访问共用管理接口

- **WHEN** `admin` 角色读取 `/api/admin/plugins` 或 `/api/admin/users`
- **THEN** 系统允许访问

#### Scenario: 停用账号访问受保护接口

- **WHEN** 账号状态为 `disabled`
- **THEN** 系统返回 403「账号已停用」

### Requirement: 用户列表与修改

`GET /api/admin/users` SHALL 允许管理员与所有者访问，按 id 升序返回 `id`、`email`、`name`、`role`、`status` 与 `last_login_at`。`PATCH /api/admin/users/{id}` SHALL 允许所有者修改管理员或普通用户的角色、状态与名称，管理员只能修改普通用户的名称与状态；非法角色或状态返回 400；任何账号在请求体包含自身 `role` 或 `status` 时返回 400；目标不存在返回 404；用户名忽略大小写冲突返回 409。成功 SHALL 审计 `user.update`。

#### Scenario: 所有者修改管理员

- **WHEN** 所有者修改某管理员的角色、状态或名称
- **THEN** 系统保存修改并返回成功

#### Scenario: 管理员修改普通用户

- **WHEN** 管理员修改普通用户的名称或状态
- **THEN** 系统保存修改并返回成功

#### Scenario: 管理员提交角色字段

- **WHEN** 管理员对任意用户提交 `role` 字段，即使值与该用户当前角色相同
- **THEN** 系统返回 403「仅所有者可任免管理员」

#### Scenario: 管理员修改管理员或所有者

- **WHEN** 管理员尝试修改管理员或所有者账号的状态或名称
- **THEN** 系统返回 403「仅所有者可修改管理员账号」

#### Scenario: 通过编辑接口授予所有者

- **WHEN** 所有者或管理员在 `PATCH /api/admin/users/{id}` 中提交 `role: "owner"`
- **THEN** 系统返回 400「所有者只能通过转让产生」

#### Scenario: 修改自己的角色

- **WHEN** 所有者或管理员尝试修改自己的角色或状态，包括提交与当前相同的值
- **THEN** 系统返回 400

#### Scenario: 只修改自己的名称

- **WHEN** 所有者或管理员只提交自己的 `name`
- **THEN** 系统允许修改名称，不视为修改角色或状态

#### Scenario: 用户名冲突

- **WHEN** 新用户名与其他用户忽略大小写后相同
- **THEN** 系统返回 409

### Requirement: 邀请码管理

`GET/POST /api/admin/invites` 与 `DELETE /api/admin/invites/{id}` SHALL 允许管理员与所有者访问，写操作还要求 step-up；邀请码注册的账号固定为普通用户。新建邀请码 SHALL 限制 `max_uses` 为 1..100、`expires_in_days` 为 1..365，生成 16 随机字节的 URL-safe token（22 字符），可选邮箱需规范化并校验，成功返回 201 `{id, code, expires_at}`。列表 SHALL 按 `created_at DESC, id DESC` 稳定倒序返回 `code`、`email`、`max_uses`、`used_count`、`expires_at`、`revoked`、`created_at`。撤销不存在返回 404；已撤销返回 `{ok:true, already_revoked:true}` 且不重复审计。

#### Scenario: 创建邀请码

- **WHEN** 管理员或所有者提交有效参数
- **THEN** 系统返回 201 与一次性展示的邀请码

#### Scenario: 同秒创建的排序

- **WHEN** 两个邀请码在同一秒创建
- **THEN** 列表按 `created_at DESC, id DESC` 稳定返回，后创建的在前

#### Scenario: 重复撤销

- **WHEN** 邀请码已经撤销
- **THEN** 系统幂等返回 `already_revoked=true`

### Requirement: 审计日志查询

`GET /api/admin/audit` SHALL 允许管理员与所有者访问，支持按 `action`、`actor_user_id`、`target_type`、`target_id`、`keyword`、`since`、`until` 过滤。`since` 与 `until` 使用 RFC3339，`since >= until` 返回 422。默认页码 1、页大小 50，统一上限 200；响应 SHALL 返回 `total`、`page`、`page_size` 与 `items`，条目包含操作者名称、目标标签、详情、IP 与创建时间。

#### Scenario: 时间范围非法

- **WHEN** `since` 不早于 `until`
- **THEN** 系统返回 422

#### Scenario: 按动作过滤

- **WHEN** 请求指定 `action=auth.login`
- **THEN** 只返回该动作的审计记录

## ADDED Requirements

### Requirement: 管理接口鉴权与权限分层

`/api/channels`、`/api/stats` 与 `GET /api/plugins` SHALL 只要求登录。`/api/admin/*` SHALL 仅允许 `admin` 与 `owner` 访问；其中系统设置（`/api/admin/settings`）、OAuth2 提供方（`/api/admin/oauth-providers`）与所有者转让（`/api/admin/owner/transfer`）仅允许 `owner`。所有管理接口的 GET/HEAD 只校验角色，非 GET/HEAD 还要求 10 分钟内的 step-up。未登录或无效会话 SHALL 返回 401「未登录」。`/api/bot-profiles`、旧 `/api/bot-profiles/{id}/bind-codes` 与 `/api/logs`（含 `/api/logs/{log_id}`）SHALL NOT 再注册，请求 SHALL 按未匹配 `/api/*` 返回 404「接口不存在」。

#### Scenario: 未登录访问用户级接口

- **WHEN** 请求没有有效会话
- **THEN** 系统返回 401「未登录」

#### Scenario: 管理员读取共用管理接口

- **WHEN** 管理员发起 GET 请求读取共用管理接口
- **THEN** 只校验角色，不要求 step-up

#### Scenario: 所有者读取管理接口

- **WHEN** 所有者发起 GET 请求读取管理接口
- **THEN** 只校验角色，不要求 step-up

#### Scenario: 管理写操作缺少 step-up

- **WHEN** 管理员或所有者发起非 GET/HEAD 请求且 step-up 已过期
- **THEN** 系统返回 403「请重新验证身份后再操作」

#### Scenario: 管理员访问所有者专属接口

- **WHEN** 管理员请求 `/api/admin/settings` 或 `/api/admin/oauth-providers`
- **THEN** 系统返回 403「仅所有者可操作」

#### Scenario: 已移除的旧机器人入口

- **WHEN** 客户端请求 `/api/bot-profiles` 或旧绑定码入口
- **THEN** 系统返回 404「接口不存在」

#### Scenario: 已移除的日志接口

- **WHEN** 客户端请求 `/api/logs` 或 `/api/logs/{log_id}`
- **THEN** 系统返回 404「接口不存在」

### Requirement: 投递数据可见范围与角色隔离

普通用户 SHALL 只能列出和操作 `owner_user_id` 等于自己的投递账号、逻辑接收人、通道与投递记录；`admin` 与 `owner` 角色可以查看和操作全部用户的数据。统计接口对普通用户 SHALL 使用 `mine` 范围，对管理员与所有者使用全站范围。越权访问资源 SHALL 返回 404 而不是 403，避免泄露资源存在性。

#### Scenario: 普通用户列出机器人

- **WHEN** 普通用户请求投递账号或接收人列表
- **THEN** 响应只包含自己名下的资源

#### Scenario: 普通用户读取他人的投递记录

- **WHEN** 普通用户请求不属于自己的投递记录
- **THEN** 系统返回 404「投递记录不存在」

#### Scenario: 管理员查看全站

- **WHEN** 管理员请求投递账号、接收人、通道或投递记录
- **THEN** 可以访问全部用户的数据

#### Scenario: 所有者查看全站

- **WHEN** 所有者请求投递账号、接收人、通道或投递记录
- **THEN** 可以访问全部用户的数据

#### Scenario: 统计范围按角色区分

- **WHEN** 普通用户、管理员与所有者分别请求 `/api/stats`
- **THEN** 普通用户得到 `mine` 范围统计，管理员与所有者得到全站范围统计

### Requirement: 所有者唯一性与保护

系统 SHALL 通过事务校验与数据库唯一约束保证最多存在一个 `owner`。`owner` 不可被停用或降级，也不能通过 `PATCH /api/admin/users/{id}` 修改角色或状态；目标为 `owner` 的角色或状态修改请求 SHALL 被拒绝。`owner` 可修改自己的用户名，并可通过专用接口转让所有权。

#### Scenario: 管理员尝试停用所有者

- **WHEN** 管理员尝试修改所有者账号的角色或状态
- **THEN** 系统返回 403「仅所有者可修改管理员账号」

#### Scenario: 所有者修改自己的角色或状态

- **WHEN** 所有者尝试修改自己的角色或状态
- **THEN** 系统返回 400，变更不生效

#### Scenario: 写入第二个所有者

- **WHEN** 并发事务或数据库写入尝试创建第二个 `owner`，或把其他账号改为 `owner` 而既有 owner 未被降级
- **THEN** 数据库唯一约束拒绝该写入

### Requirement: 所有权转让

仅 `owner` SHALL 可调用 `POST /api/admin/owner/transfer`，请求体为 `{ "user_id": <目标账号 ID> }`，并要求 10 分钟内 step-up。目标必须为状态 `active` 的 `admin`：目标不存在返回 404，目标不是活跃管理员返回 400。成功后目标成为唯一 `owner`，原 `owner` 降为 `admin`，立即生效并审计 `owner.transfer`；目标无需确认。

#### Scenario: 转让给活跃管理员

- **WHEN** 所有者向活跃管理员发起所有权转让且 step-up 有效
- **THEN** 目标成为 `owner`，原所有者变为 `admin`，后续请求按新角色鉴权并写入 `owner.transfer` 审计

#### Scenario: 目标不是活跃管理员

- **WHEN** 所有者向普通用户、停用管理员或不存在的账号发起转让
- **THEN** 目标不存在时返回 404，其他情况返回 400，角色保持不变

#### Scenario: 非所有者发起转让

- **WHEN** 管理员或普通用户调用 `POST /api/admin/owner/transfer`
- **THEN** 系统返回 403「仅所有者可操作」

#### Scenario: 转让缺少 step-up

- **WHEN** 所有者的 step-up 已过期并调用转让接口
- **THEN** 系统返回 403「请重新验证身份后再操作」

### Requirement: 系统告警邮件收件人

系统告警邮件 SHALL 发送给所有状态为 `active` 的 `owner` 与 `admin` 账号邮箱；停用账号不接收告警。

#### Scenario: 启用账号接收告警

- **WHEN** 系统产生一条告警
- **THEN** 邮件收件人包含启用的 `owner` 与所有启用的 `admin` 邮箱

#### Scenario: 停用管理员不接收告警

- **WHEN** 某管理员账号状态为 `disabled`
- **THEN** 告警邮件收件人不包含该账号邮箱

## REMOVED Requirements

### Requirement: 保护最后一个启用的超管

**Reason**: `super_admin` 角色被移除，系统改用唯一 `owner` 与不可停用/降级保护，不再通过“至少保留一个启用超管”维持管理可达性。

**Migration**: 存量启用的 `super_admin` 中 `id` 最小者迁移为 `owner`，其余 `super_admin` 转为 `admin`；所有权只能通过 `POST /api/admin/owner/transfer` 转让给活跃管理员。

### Requirement: 路由鉴权分层

**Reason**: 管理接口从统一要求超管改为 owner 专属与管理员/owner 共用两类，旧的分层描述与角色集合不再成立。

**Migration**: 使用「管理接口鉴权与权限分层」要求；`/api/admin/*` 共享模块允许管理员与所有者，系统设置、OAuth2 提供方与所有者转让仅允许所有者，所有管理写操作保留 step-up。

### Requirement: 普通用户按 owner 隔离投递数据

**Reason**: 超管角色被移除，全局投递数据权限扩展到管理员与所有者，同时避免与 `owner` 角色名称混淆。

**Migration**: 使用「投递数据可见范围与角色隔离」要求；普通用户仅访问 `owner_user_id` 为自己名下的资源，管理员与所有者可访问全站数据与统计。