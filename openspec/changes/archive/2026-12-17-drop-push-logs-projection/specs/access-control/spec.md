# Spec Delta

## MODIFIED Requirements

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

## REMOVED Requirements

### Requirement: 普通用户按 owner 隔离数据

**Reason**: 日志接口移除，隔离范围收敛为投递账号、逻辑接收人、通道与投递记录。

**Migration**: 由 ADDED 要求「普通用户按 owner 隔离投递数据」替代，越权统一返回 404。

## ADDED Requirements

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