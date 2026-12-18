# Spec Delta

## MODIFIED Requirements

### Requirement: 创建接入通道

创建通道 SHALL 要求插件存在且已启用；`push_source` 不超过 64 字符；`auth_mode` 只接受 `signature` 或 `token`；缺省时，提交了非空 `secret` 按 `signature` 处理，否则支持 token-only 的插件按 `token` 处理、其余按 `signature` 处理。创建 SHALL 要求合法投递模式、账号归属和至少一个可用目标。成功返回 201，Webhook token 与签名密钥 SHALL 只在该响应中出现一次，数据库只存 token 的 SHA-256。

#### Scenario: 插件未启用

- **WHEN** 为未安装或已停用的插件创建通道
- **THEN** 系统拒绝创建

#### Scenario: 创建成功

- **WHEN** 参数、账号、模式和目标校验通过
- **THEN** 系统返回 201 与一次性明文凭据，数据库只保存 token 摘要

#### Scenario: 缺省认证方式

- **WHEN** 为支持 token-only 的插件创建通道且未传 `auth_mode`、未提交 `secret`
- **THEN** 系统按 `token` 模式创建通道且不生成签名密钥

#### Scenario: 未传 auth_mode 但提交 secret

- **WHEN** 创建自定义插件通道时未传 `auth_mode` 但提交了非空 `secret`
- **THEN** 系统按 `signature` 模式创建通道并返回签名密钥

#### Scenario: 内置插件缺省认证方式

- **WHEN** 为不支持 token-only 的插件创建通道且未传 `auth_mode`
- **THEN** 系统按 `signature` 模式创建通道

#### Scenario: 使用他人投递账号

- **WHEN** 通道引用了不属于当前用户的投递账号或接收人
- **THEN** 系统拒绝创建