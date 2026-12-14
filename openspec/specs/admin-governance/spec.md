# admin-governance Specification

## Purpose

定义超级管理员角色、资源隔离、用户与邀请码管理、OAuth 提供方配置，以及管理审计与查询的行为边界。

## Requirements

### Requirement: 角色与资源隔离
系统 MUST 仅识别 `super_admin` 与 `user` 两种角色；受保护接口 MUST 要求启用账号的有效会话。普通用户只能访问 `owner_user_id` 等于自己的机器人、通道、推送日志与统计；越权读取 MUST 返回 404 以避免暴露存在性。超管 MUST 可查看并管理全部资源。

证据：`backend/src/api/mod.rs:52-131`、`backend/src/api/admin.rs:130-704`、`backend/tests/admin_it.rs:505`。

#### Scenario: 普通用户访问管理接口
- **WHEN** 普通用户请求 `/api/admin/*`
- **THEN** 返回 403「仅超级管理员可操作」

#### Scenario: 越权读取
- **WHEN** 普通用户读取他人的机器人、通道或日志
- **THEN** 返回 404，不暴露资源存在性

#### Scenario: 停用账号
- **WHEN** 已停用账号携带仍有效的会话请求业务接口
- **THEN** 返回 403「账号已停用」

### Requirement: 管理接口 step-up
`/api/admin` 的非 GET/HEAD 请求 MUST 在超管角色校验后要求当前会话在 10 分钟内完成身份验证；GET/HEAD 只要求超管角色。step-up 失败 MUST 返回 403「请重新验证身份后再操作」。

证据：`backend/src/api/mod.rs:106`、`backend/src/auth/sessions.rs:201-235`。

#### Scenario: 过期写操作
- **WHEN** 超管会话的 `verified_at` 超过 10 分钟并发送 POST
- **THEN** 返回 403「请重新验证身份后再操作」

#### Scenario: 读取接口
- **WHEN** 同一过期会话发送 GET
- **THEN** 仍返回 200

### Requirement: 用户管理
超管 MUST 可列出用户并修改用户名、角色与状态；MUST NOT 修改自己的角色或状态，且 MUST 始终保留至少一个启用的超管。用户名冲突 MUST 返回 409。系统不提供管理员创建、删除用户或重置用户密码的接口。

证据：`backend/src/api/admin.rs:146-279`、`backend/src/services/users.rs:462-526`、`backend/tests/admin_it.rs:1999-2994`。

#### Scenario: 修改自己
- **WHEN** 超管修改自己的角色或状态
- **THEN** 返回 400

#### Scenario: 最后一个超管
- **WHEN** 降级或停用当前唯一启用的超管
- **THEN** 返回 400「系统至少需要一个启用的超级管理员」

#### Scenario: 用户名冲突
- **WHEN** 新用户名与他人仅大小写不同
- **THEN** 返回 409「该用户名已被使用」

### Requirement: 邀请码管理
超管 MUST 可创建、查看与作废邀请码；`max_uses` 范围 MUST 为 1 到 100，有效期 MUST 为 1 到 365 天，可限定邮箱并统一规范化；明文邀请码 MUST 只在创建响应中出现。重复作废 MUST 幂等并返回 `already_revoked=true`，且不重复写审计。

证据：`backend/src/api/admin.rs:2108-2175`、`backend/tests/auth_it.rs:815-1022`。

#### Scenario: 创建邀请码
- **WHEN** 参数有效
- **THEN** 返回明文邀请码一次并保存规范化后的限定邮箱

#### Scenario: 重复作废
- **WHEN** 对已作废邀请码再次执行 DELETE
- **THEN** 返回 200 与 `already_revoked=true`，保留原作废时间

### Requirement: OAuth 提供方管理
超管 MUST 可增删改查 OAuth2 提供方；key 仅允许小写字母、数字、`-`、`_` 且唯一。端点 URL MUST 为 https（本地或回环地址可用 http），且不得含用户信息、查询参数或锚点。`client_secret` MUST 加密入库，列表只返回掩码。邮箱信任默认关闭，只有显式开启且授权响应声明已验证时才可信。

证据：`backend/src/api/admin.rs:2216-2582`、`backend/src/api/auth.rs:208,692`、`backend/src/db/queries.rs:1411`。

#### Scenario: 创建提供方
- **WHEN** 参数有效
- **THEN** 返回 id 与 key，不返回明文 secret

#### Scenario: 非法 URL
- **WHEN** 端点使用非本地 http 地址或包含查询参数
- **THEN** 返回 400 或 422

#### Scenario: 禁用提供方
- **WHEN** 提供方被禁用
- **THEN** 不出现在公开列表，prepare 与 start 返回 404

### Requirement: 审计记录
管理审计 MUST 记录操作者、动作、目标类型与 ID、detail JSON、IP 与时间；系统操作的操作者 MUST 为空。事件 MUST 覆盖机器人、通道、插件、自定义插件、用户、邀请码、OAuth 提供方、系统设置，以及登录、登录失败、登出、注册、改邮箱、改密码、OAuth 绑定与解绑、通行密钥增删与登录。敏感值 MUST 以 `******` 掩码。

证据：`backend/src/services/audit.rs:23-170`、`backend/src/api/admin.rs:1915-2670`。

#### Scenario: 修改敏感设置
- **WHEN** 超管修改敏感设置
- **THEN** 审计 detail 中以 `******` 代替明文

#### Scenario: 更新 OAuth 密钥
- **WHEN** 超管更新 OAuth 提供方密钥
- **THEN** 审计只记录变更字段名，不记录密钥值

### Requirement: 审计查询
审计查询 MUST 仅超管可用，按 id 倒序，支持动作、操作者、目标类型与 ID、关键词及时间区间筛选；关键词 MUST 只匹配动作、目标与 IP，不搜索 detail。分页 MUST 默认 50、最大 200、页码上限 10000，并返回操作者名与可读目标标签。

证据：`backend/src/api/admin.rs:1946-2036`、`backend/src/db/queries.rs:1535`。

#### Scenario: 精确筛选
- **WHEN** 按 action、actor、target 筛选
- **THEN** 执行精确匹配

#### Scenario: 时间参数非法
- **WHEN** since 或 until 不是 RFC3339，或 since 不早于 until
- **THEN** 返回 422
