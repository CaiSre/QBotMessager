# Spec Delta

## MODIFIED Requirements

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
