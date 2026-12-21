# Spec Delta

## ADDED Requirements

### Requirement: 用户删除接口与权限

`DELETE /api/admin/users/{user_id}` SHALL 允许管理员与所有者访问，写操作要求在 10 分钟内完成 step-up。管理员 SHALL 仅可删除普通用户（启用或停用），尝试删除管理员或所有者返回 403「仅所有者可删除管理员账号」；所有者 SHALL 可删除管理员与普通用户。任何人尝试删除自己 SHALL 返回 400「不能删除自己的账号」；目标不存在返回 404「用户不存在」。成功 SHALL 硬删除用户并返回 200 `{"ok": true}`，审计 `user.delete`，detail 记录被删账号的 `email`、`name`、`role`、`status` 快照，审计写入失败不阻断删除。

#### Scenario: 管理员删除普通用户

- **WHEN** 管理员调用 `DELETE /api/admin/users/{user_id}` 删除启用或停用的普通用户且 step-up 有效
- **THEN** 系统返回 200 `{"ok": true}`，该账号从 `users` 表与用户列表中消失

#### Scenario: 管理员删除管理员或所有者

- **WHEN** 管理员尝试删除管理员或所有者账号
- **THEN** 系统返回 403「仅所有者可删除管理员账号」，目标账号保持不变

#### Scenario: 所有者删除管理员

- **WHEN** 所有者删除某管理员账号
- **THEN** 系统返回 200 `{"ok": true}` 并移除该管理员

#### Scenario: 删除自己

- **WHEN** 所有者或管理员调用删除接口并指定自己的用户 ID
- **THEN** 系统返回 400「不能删除自己的账号」，账号保持不变

#### Scenario: 目标不存在

- **WHEN** 调用删除接口且目标用户 ID 不存在
- **THEN** 系统返回 404「用户不存在」

#### Scenario: 缺少或过期 step-up

- **WHEN** 管理员或所有者的 step-up 已过期并调用删除接口
- **THEN** 系统返回 403「请重新验证身份后再操作」，不删除任何数据

#### Scenario: 写入删除审计

- **WHEN** 删除成功
- **THEN** 写入 `action="user.delete"`、`target_type="user"`、`target_id=被删用户 ID` 的审计记录，detail 包含被删时的 `email`、`name`、`role`、`status` 快照

#### Scenario: 审计写入失败

- **WHEN** 删除已提交但审计表写入失败
- **THEN** 删除仍返回 200 `{"ok": true}` 并记录告警

### Requirement: 所有者账号不可直接删除

`owner` 账号 SHALL 不可被 `DELETE /api/admin/users/{user_id}` 直接删除。需要移除所有者时 SHALL 先由当前所有者调用 `POST /api/admin/owner/transfer` 将所有权转让给活跃管理员，原所有者降为管理员后由新所有者按管理员账号删除或保留。直接请求删除 `owner` 账号 SHALL 被拒绝且不修改任何数据。

#### Scenario: 所有者账号删除被拒绝

- **WHEN** 所有者尝试删除自己的账号
- **THEN** 系统返回 400「不能删除自己的账号」，该账号仍为唯一所有者

#### Scenario: 转让所有权后删除原所有者

- **WHEN** 所有者先将所有权转让给活跃管理员，随后由新所有者删除已降为管理员的原所有者
- **THEN** 系统返回 200 `{"ok": true}` 并移除原所有者账号

### Requirement: 删除用户的活跃资源阻塞

目标名下仍拥有任一通道、投递账号或接收人时，`DELETE /api/admin/users/{user_id}` SHALL 返回 409，并在错误信息中列出阻塞项与数量，不修改用户、资源或历史数据。管理员与所有者 SHALL 先通过现有资源接口清理这些资源或改用停用。登录凭据、会话与临时绑定/微信登录会话不属于阻塞项，随删除自动清理。

#### Scenario: 存在名下活跃资源

- **WHEN** 目标用户仍拥有通道、投递账号或接收人，任一角色对其发起删除
- **THEN** 系统返回 409，错误信息包含阻塞资源类型与数量，用户及其资源均保持不变

#### Scenario: 清理资源后删除成功

- **WHEN** 管理员或所有者先清理目标名下全部通道、投递账号与接收人后再删除该用户
- **THEN** 系统返回 200 `{"ok": true}` 并完成删除

### Requirement: 删除用户的历史投递与队列任务

删除用户 SHALL 在事务中删除其 `owner_user_id` 的全部 `deliveries`、`delivery_legs`、`delivery_notices`（含无关联 delivery 的纯提醒）并级联删除 `delivery_leg_targets`、`wechat_pending_outbox`；并清理 `jobs` 表中推送队列任务负载 `delivery_id` 属于这些投递的 `Pending`、`Queued`、`Done`、`Failed`、`Killed` 行，保留 `Running` 行由 runner 对缺失 leg/delivery 跳过处理。

#### Scenario: 级联删除历史投递

- **WHEN** 目标用户有历史 deliveries、legs、targets 或 notices 且已无活跃资源，删除该用户
- **THEN** 这些历史记录及微信待补发 outbox 记录全部删除，其他用户的投递历史保持不变

#### Scenario: 清理对应队列任务

- **WHEN** `jobs` 表中存在负载 `delivery_id` 属于被删用户投递的推送任务
- **THEN** `Pending`、`Queued`、`Done`、`Failed`、`Killed` 任务行被删除，`Running` 行保留且其他用户的任务不受影响

### Requirement: 删除用户的登录凭据与会话

删除用户 SHALL 删除其 `sessions`、`auth_identities`、`webauthn_credentials`、`wechat_login_sessions` 与 `created_by` 为该用户的 `recipient_bind_sessions` 记录；被删用户既有会话 token SHALL 立即失效，不能再访问任何需要登录的接口。

#### Scenario: 删除后旧会话失效

- **WHEN** 被删用户在删除前持有有效会话 token，删除后用该 token 请求受保护接口
- **THEN** 系统返回 401「未登录」

#### Scenario: 登录凭据与临时会话清理

- **WHEN** 用户绑定了 OAuth 身份、通行密钥或存在微信登录/接收人绑定会话并被删除
- **THEN** 对应 `auth_identities`、`webauthn_credentials`、`wechat_login_sessions` 与 `recipient_bind_sessions` 记录全部删除

### Requirement: 删除用户的审计记录

删除用户 SHALL 删除 `admin_audit_logs` 中 `actor_user_id` 为目标用户的全部记录；SHALL 保留其他操作者针对该用户的记录（包括本次 `user.delete`）。被删用户作为操作者的历史认证与管理操作记录不再出现在审计列表中。

#### Scenario: 删除操作者审计记录

- **WHEN** 被删用户曾作为操作者产生登录、改密或管理操作审计记录，删除该用户
- **THEN** 这些 `actor_user_id` 等于被删用户的记录被删除，本次 `user.delete` 记录仍保留

#### Scenario: 保留其他操作者记录

- **WHEN** 其他管理员曾对目标用户执行 `user.update`
- **THEN** 删除目标用户后该 `user.update` 审计记录仍可查询

### Requirement: 删除用户的邀请码与插件创建者引用

删除用户 SHALL 将 `invite_codes.created_by` 为目标用户的记录置为 NULL，保留邀请码继续可用与可管理；SHALL 将 `custom_plugins.created_by` 为目标用户的记录改归执行删除的操作者，保留插件定义不变；两项处置不得阻塞删除。

#### Scenario: 删除创建过邀请码的管理员

- **WHEN** 所有者删除曾创建邀请码的管理员
- **THEN** 相关 `invite_codes.created_by` 变为 NULL，邀请码仍出现在列表中且可继续核销或作废

#### Scenario: 删除创建过自定义插件的用户

- **WHEN** 删除曾创建自定义插件的用户
- **THEN** 插件定义保留且 `custom_plugins.created_by` 等于执行删除的操作者 ID

### Requirement: 硬删除后邮箱与用户名释放

删除成功后目标用户行 SHALL 从 `users` 表移除，`GET /api/admin/users` SHALL 不再返回该账号；其邮箱与用户名 SHALL 可被重新用于邀请注册或创建新账号。

#### Scenario: 用户列表不再包含被删账号

- **WHEN** 删除成功后查询 `GET /api/admin/users`
- **THEN** 响应中不存在被删用户的 ID、邮箱与用户名

#### Scenario: 邮箱与用户名可重新使用

- **WHEN** 使用被删用户的邮箱与用户名完成邀请注册
- **THEN** 注册成功并创建新的普通用户账号