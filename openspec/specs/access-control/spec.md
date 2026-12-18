# access-control Specification

<!-- 基线证据：backend/src/api/mod.rs、backend/src/api/admin.rs、backend/src/services/users.rs、audit.rs、backend/src/db/models.rs、backend/src/db/queries.rs、backend/tests/admin_it.rs、auth_it.rs（HEAD 7930841） -->

## Purpose

定义角色与路由鉴权、普通用户的 owner 数据隔离、用户与邀请码管理、审计日志查询，以及全站分页上限。

## Requirements

### Requirement: 角色与账号状态

系统 SHALL 只支持 `super_admin` 与 `user` 两种角色，以及 `active` 与 `disabled` 两种状态。`require_super_admin` SHALL 先要求账号 `active`，再要求角色为 `super_admin`；否则分别返回 403「账号已停用」或「仅超级管理员可操作」。

#### Scenario: 普通用户访问管理接口

- **WHEN** `user` 角色访问 `/api/admin/*`
- **THEN** 系统返回 403「仅超级管理员可操作」

#### Scenario: 停用账号访问受保护接口

- **WHEN** 账号状态为 `disabled`
- **THEN** 系统返回 403「账号已停用」

### Requirement: 路由鉴权分层

`/api/channels`、`/api/stats` 与 `GET /api/plugins` SHALL 只要求登录。`/api/admin/*` SHALL 统一要求超管；GET/HEAD 只校验角色，非 GET/HEAD 还要求 10 分钟内的 step-up。未登录或无效会话 SHALL 返回 401「未登录」。`/api/bot-profiles`、旧 `/api/bot-profiles/{id}/bind-codes` 与 `/api/logs`（含 `/api/logs/{log_id}`）SHALL NOT 再注册，请求 SHALL 按未匹配 `/api/*` 返回 404「接口不存在」。

#### Scenario: 未登录访问用户级接口

- **WHEN** 请求没有有效会话
- **THEN** 系统返回 401「未登录」

#### Scenario: 超管读取管理接口

- **WHEN** 超管发起 GET 请求
- **THEN** 只校验角色，不要求 step-up

#### Scenario: 超管写入管理接口

- **WHEN** 超管发起非 GET/HEAD 请求且 step-up 已过期
- **THEN** 系统返回 403「请重新验证身份后再操作」

#### Scenario: 已移除的旧机器人入口

- **WHEN** 客户端请求 `/api/bot-profiles` 或旧绑定码入口
- **THEN** 系统返回 404「接口不存在」

#### Scenario: 已移除的日志接口

- **WHEN** 客户端请求 `/api/logs` 或 `/api/logs/{log_id}`
- **THEN** 系统返回 404「接口不存在」

### Requirement: 用户列表与修改

`GET /api/admin/users` SHALL 按 id 升序返回 `id`、`email`、`name`、`role`、`status` 与 `last_login_at`。`PATCH /api/admin/users/{id}` SHALL 支持修改角色、状态与名称；非法角色或状态返回 400；不得修改自己的角色或状态：请求体只要包含 `role` 或 `status` 字段即返回 400，即使提交值与自己当前值相同；目标不存在返回 404；用户名忽略大小写冲突返回 409。成功 SHALL 审计 `user.update`。

#### Scenario: 修改自己的角色

- **WHEN** 超管尝试修改自己的角色或状态，包括提交与当前相同的值
- **THEN** 系统返回 400

#### Scenario: 只修改自己的名称

- **WHEN** 超管只提交自己的 `name`
- **THEN** 系统允许修改名称，不视为修改角色或状态

#### Scenario: 用户名冲突

- **WHEN** 新用户名与其他用户忽略大小写后相同
- **THEN** 系统返回 409

### Requirement: 保护最后一个启用的超管

系统 SHALL 禁止降级或停用最后一个 `active` 的 `super_admin`，返回 400「系统至少需要一个启用的超级管理员」。检查与更新 SHALL 在同一事务内锁定所有启用超管行，并发请求最多一个成功。

#### Scenario: 停用最后一个超管

- **WHEN** 目标是系统中唯一启用的超管
- **THEN** 系统返回 400，变更不生效

#### Scenario: 并发降级

- **WHEN** 两个请求同时尝试降级仅有的两个启用超管
- **THEN** 最多一个成功，另一个被拒绝

### Requirement: 停用账号立即失效

账号被停用后，其既有会话 SHALL 在下一次请求时立即返回 403「账号已停用」，无需等待会话过期；使用停用账号既有会话调用 `POST /api/auth/logout` 或 `GET /api/auth/oauth/{provider_key}/start` 同样 SHALL 返回 403「账号已停用」。

#### Scenario: 停用后访问

- **WHEN** 管理员停用某账号后该账号继续使用旧会话访问受保护接口
- **THEN** 请求被拒绝并返回 403

#### Scenario: 停用后登出或发起 OAuth

- **WHEN** 停用账号持旧会话请求登出或 OAuth 启动入口
- **THEN** 系统返回 403「账号已停用」

### Requirement: 邀请码管理

`GET/POST /api/admin/invites` 与 `DELETE /api/admin/invites/{id}` SHALL 只允许超管，写操作还要求 step-up。新建邀请码 SHALL 限制 `max_uses` 为 1..100、`expires_in_days` 为 1..365，生成 16 随机字节的 URL-safe token（22 字符），可选邮箱需规范化并校验，成功返回 201 `{id, code, expires_at}`。列表 SHALL 按 `created_at DESC, id DESC` 稳定倒序返回 `code`、`email`、`max_uses`、`used_count`、`expires_at`、`revoked`、`created_at`。撤销不存在返回 404；已撤销返回 `{ok:true, already_revoked:true}` 且不重复审计。

#### Scenario: 创建邀请码

- **WHEN** 超管提交有效参数
- **THEN** 系统返回 201 与一次性展示的邀请码

#### Scenario: 同秒创建的排序

- **WHEN** 两个邀请码在同一秒创建
- **THEN** 列表按 `created_at DESC, id DESC` 稳定返回，后创建的在前

#### Scenario: 重复撤销

- **WHEN** 邀请码已经撤销
- **THEN** 系统幂等返回 `already_revoked=true`

### Requirement: 审计日志查询

`GET /api/admin/audit` SHALL 只允许超管，支持按 `action`、`actor_user_id`、`target_type`、`target_id`、`keyword`、`since`、`until` 过滤。`since` 与 `until` 使用 RFC3339，`since >= until` 返回 422。默认页码 1、页大小 50，统一上限 200；响应 SHALL 返回 `total`、`page`、`page_size` 与 `items`，条目包含操作者名称、目标标签、详情、IP 与创建时间。

#### Scenario: 时间范围非法

- **WHEN** `since` 不早于 `until`
- **THEN** 系统返回 422

#### Scenario: 按动作过滤

- **WHEN** 请求指定 `action=auth.login`
- **THEN** 只返回该动作的审计记录

### Requirement: 审计写入不阻断业务

认证与管理操作的审计写入失败 SHALL 只记录告警，不得使原业务请求失败。

#### Scenario: 审计表写入异常

- **WHEN** 登录成功但审计插入失败
- **THEN** 登录仍然成功，系统记录告警

### Requirement: 统一分页上限

列表分页 SHALL 默认页大小 20、上限 200、页码上限 10000；页大小小于等于 0 时取 20，大于 200 时截断。无分页的列表 SHALL 有 1000 行硬上限，达到时记录告警。审计列表默认页大小为 50。

#### Scenario: 请求超大页大小

- **WHEN** 客户端请求 `page_size=1000`
- **THEN** 系统按 200 返回

#### Scenario: 页码越界

- **WHEN** 客户端请求超过 10000 的页码
- **THEN** 系统把页码限制到 10000

#### Scenario: 审计默认分页

- **WHEN** 审计查询未指定页大小
- **THEN** 系统使用 50

### Requirement: 普通用户按 owner 隔离投递数据

普通用户 SHALL 只能列出和操作 `owner_user_id` 等于自己的投递账号、逻辑接收人、通道与投递记录；超管可以操作全部。统计接口对普通用户 SHALL 使用 `mine` 范围。越权访问资源 SHALL 返回 404 而不是 403，避免泄露资源存在性。

#### Scenario: 普通用户列出机器人

- **WHEN** 普通用户请求投递账号或接收人列表
- **THEN** 响应只包含自己名下的资源

#### Scenario: 普通用户读取他人的投递记录

- **WHEN** 普通用户请求不属于自己的投递记录
- **THEN** 系统返回 404「投递记录不存在」

#### Scenario: 超管查看全站

- **WHEN** 超管请求投递账号、接收人、通道或投递记录
- **THEN** 可以访问全部用户的数据
