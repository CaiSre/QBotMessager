# Spec Delta

## MODIFIED Requirements

### Requirement: 自定义插件支持签名与 token-only 两种鉴权

自定义插件 SHALL 默认使用 token-only 模式：只校验主流程 token，不强制任何签名或防重放请求头；也可显式选择 HMAC 签名模式。声明 `token_in_path=false`、`accepts_path_token=true`（兼容旧路径凭据）、`body_targets=false`；`webhook_url` 不含凭据，凭据可通过路径、`X-Webhook-Token`、Bearer 或受开关控制的查询参数提供。签名头与签名原文规则、token-only、旧通道与防重放要求见场景。

#### Scenario: 签名模式缺少头

- **WHEN** 签名模式请求缺少时间戳、nonce 或签名头
- **THEN** 系统返回 401

#### Scenario: 时间戳过期

- **WHEN** 请求时间戳与服务器时间相差超过 300 秒
- **THEN** 系统返回 401

#### Scenario: token-only 模式配置密钥

- **WHEN** 创建 token-only 通道时提交非空 secret
- **THEN** 系统返回 422

#### Scenario: 旧版无密钥通道

- **WHEN** 签名模式的旧通道没有存储密钥，请求带路径 token 或不带路径 token
- **THEN** 系统返回 401「旧版通道请先轮换凭据以启用签名」，不推送消息

#### Scenario: 旧通道轮换后恢复

- **WHEN** 管理员轮换无密钥旧通道的凭据，随后调用方使用新密钥按 HMAC 规则发送请求
- **THEN** 系统校验签名通过并正常处理投递

#### Scenario: token-only 缺少投递 ID

- **WHEN** token-only 模式请求既没有配置的投递请求头，也没有 `X-QBot-Nonce`
- **THEN** 系统不要求投递 ID，放行并正常处理投递，且不做防重放去重，不再返回 400

#### Scenario: token-only 携带投递 ID 时去重

- **WHEN** token-only 模式请求携带配置的投递请求头或 `X-QBot-Nonce`，同一投递 ID 在防重放窗口内重复到达
- **THEN** 系统按该投递 ID 防重放，重复请求返回成功确认且不再次推送

#### Scenario: 新建通道缺省认证方式

- **WHEN** 创建自定义插件通道时未传 `auth_mode` 且未提交非空 `secret`
- **THEN** 系统按 token-only 模式创建通道，不生成签名密钥

#### Scenario: 未传 auth_mode 但提交 secret

- **WHEN** 创建自定义插件通道时未传 `auth_mode` 但提交了非空 `secret`
- **THEN** 系统按签名模式创建通道并返回签名密钥

#### Scenario: 兼容旧路径凭据

- **WHEN** 签名模式请求沿用旧地址 `/webhook/custom-{slug}/{token}` 且签名有效
- **THEN** 系统接受路径凭据并正常校验签名