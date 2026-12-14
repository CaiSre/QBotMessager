# account-lifecycle Specification

## Purpose

管理邀请码注册、邮箱验证码、账号资料与密码/邮箱变更，以及首次启动的管理员引导、初始超管创建与账号状态规则。

## Requirements

### Requirement: 邀请码注册
注册 MUST 仅在注册开关开启时开放，且始终要求有效邀请码；新用户角色固定为 `user`、状态为 `active`。邀请码必须未作废、未过期、未用尽且邮箱匹配（如有限定）。名额占用与账号插入 MUST 在同一事务中完成。

证据：`backend/src/services/users.rs:189-369`、`backend/src/api/auth.rs:616-676`、`backend/tests/auth_it.rs:778-1085`。

#### Scenario: 注册关闭
- **WHEN** 注册开关关闭
- **THEN** 返回 403「注册入口已关闭」且不消耗邀请码

#### Scenario: 注册成功
- **WHEN** 邀请码有效且邮箱匹配
- **THEN** 建号、邀请码使用次数加一、下发会话

#### Scenario: 并发占用
- **WHEN** 多个请求并发使用 `max_uses=1` 的邀请码
- **THEN** 仅一个注册成功，其余返回 400

### Requirement: 用户名与邮箱唯一性
用户名 MUST 忽略大小写唯一；邮箱 MUST 规范化后唯一。注册未填用户名时 SHALL 由邮箱前缀生成，冲突时 MUST 追加 `-2`、`-3` 等后缀直到唯一。

证据：`backend/src/services/users.rs:189-266`、`backend/src/db/queries.rs:343-399`。

#### Scenario: 唯一性冲突
- **WHEN** 用户名或邮箱已存在
- **THEN** 返回对应的 409 或 400 错误

#### Scenario: 自动生成用户名
- **WHEN** 注册未填用户名
- **THEN** 由邮箱前缀生成唯一用户名

### Requirement: 邮箱验证码签发
验证码 MUST 为 6 位数字并只存 PBKDF2 哈希；同一邮箱与用途 MUST 只保留最新一条未消费记录。默认有效期 10 分钟、重发间隔 60 秒、每邮箱每用途每小时 5 次、每来源每小时 30 次，且并发签发 MUST 串行化。

证据：`backend/src/services/email_codes.rs:31-236`、`backend/src/api/auth.rs:1677-1723`。

#### Scenario: 冷却或配额
- **WHEN** 处于重发冷却期或小时配额耗尽
- **THEN** 返回 429 并携带 `Retry-After`

#### Scenario: 邮件发送失败
- **WHEN** SMTP 发送失败
- **THEN** 作废刚签发的验证码并允许立即重试

### Requirement: 验证码消费与用途
验证码 MUST 单次消费，过期或连续失败 5 次后 MUST 作废；失败计数 MUST 原子递增。公开发码接口 MUST 只接受注册与重置密码用途；设置首个密码与更换邮箱 MUST 只能由登录后的专用接口触发。

证据：`backend/src/services/email_codes.rs:238-310`、`backend/src/api/auth.rs:445-512,1742-1767`。

#### Scenario: 单次消费
- **WHEN** 验证码成功校验
- **THEN** 再次使用同一验证码失败

#### Scenario: 失败上限
- **WHEN** 连续错误达到 5 次
- **THEN** 验证码作废

#### Scenario: 用途限制
- **WHEN** 公开接口请求 `set_password` 或 `change_email` 用途
- **THEN** 请求被拒绝

### Requirement: 修改密码
已有密码的账号改密 MUST 校验当前密码，且新密码不得与当前密码相同；成功后 MUST 撤销除当前会话外的其他会话。无密码账号设置首个密码时，必须完成 step-up 并通过邮箱验证码；邮件未配置时必须拒绝。

证据：`backend/src/services/users.rs:626-766`、`backend/src/api/auth.rs:289-443`。

#### Scenario: 正常改密
- **WHEN** 当前密码正确且新密码合规
- **THEN** 更新密码哈希并撤销其他会话

#### Scenario: 首次设置密码
- **WHEN** 无密码账号设置首个密码且邮件未配置
- **THEN** 返回 503

### Requirement: 重置密码
重置密码 MUST 使用 `reset_password` 验证码，成功后 MUST 撤销该用户全部会话。邮箱不存在或账号停用时必须静默返回成功且不发送邮件。

证据：`backend/src/services/users.rs:626-766`、`backend/src/api/auth.rs:375-443`。

#### Scenario: 重置成功
- **WHEN** 验证码有效且新密码合规
- **THEN** 更新密码并撤销全部会话

#### Scenario: 不存在账号
- **WHEN** 邮箱不存在或账号停用
- **THEN** 静默返回成功且不发信

### Requirement: 更换邮箱
更换邮箱 MUST 验证当前密码；新邮箱与当前不同时 MUST 要求新邮箱验证码。成功后旧邮箱 MUST 不能继续登录，其他会话 MUST 被撤销。

证据：`backend/src/services/users.rs:645-724`、`backend/src/api/auth.rs:445-512`。

#### Scenario: 更换成功
- **WHEN** 当前密码与新邮箱验证码均有效
- **THEN** 更新邮箱并撤销其他会话

#### Scenario: 相同邮箱
- **WHEN** 新邮箱与当前邮箱相同
- **THEN** 验证当前密码后直接成功

### Requirement: 初始管理员引导
启动引导 MUST 仅在 `BOOTSTRAP_ADMIN_EMAIL` 与 `BOOTSTRAP_ADMIN_PASSWORD` 同时非空时执行；密码长度必须满足 8 到 256 字符策略。既有邮箱 MUST NOT 被覆盖密码；仅当系统没有其他启用超管且现有密码匹配时才提升角色。引导 MUST 幂等。

证据：`backend/src/bootstrap.rs:38-125`、`backend/tests/bootstrap_it.rs:192-490`。

#### Scenario: 创建初始超管
- **WHEN** 凭据齐全且邮箱不存在
- **THEN** 创建 `super_admin` 账号

#### Scenario: 提升既有账号
- **WHEN** 既有普通账号密码匹配且没有其他启用超管
- **THEN** 仅提升角色，不覆盖原密码

#### Scenario: 跳过引导
- **WHEN** 管理员凭据缺失
- **THEN** 记录警告并继续启动
