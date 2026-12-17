# Spec Delta

## MODIFIED Requirements

### Requirement: 自定义插件支持签名与 token-only 两种鉴权

自定义插件 SHALL 默认使用 HMAC 签名模式；签名请求必须带 `X-QBot-Timestamp`、`X-QBot-Nonce`、`X-QBot-Signature`，时间戳允许 ±300 秒，nonce 为 16..128 个 `[A-Za-z0-9._~-]` 字符，签名原文为 `METHOD\nPATH\nTIMESTAMP\nNONCE\nSHA256(raw)\n` 后按配置顺序追加小写头名与值，期望值形如 `sha256=<hex>` 并常量时间比较。token-only 模式 SHALL 只校验主流程 token，并拒绝非空签名密钥。没有显式 `auth_mode` 的旧通道 SHALL 按签名模式处理。签名模式的通道没有存储密钥时 SHALL 返回 401「旧版通道请先轮换凭据以启用签名」，不得以路径 token 放行；管理员通过通道轮换生成新的签名密钥后恢复访问。自定义插件在签名与 token-only 两种模式下 SHALL 均启用投递防重放，投递 ID 按「自定义插件映射消息与投递 ID」规则取得，缺少投递 ID 时主流程返回 400「缺少投递 ID，无法防重放」。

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
- **THEN** 系统返回 400「缺少投递 ID，无法防重放」