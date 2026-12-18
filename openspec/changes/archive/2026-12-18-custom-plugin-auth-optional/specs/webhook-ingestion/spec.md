# Spec Delta

## MODIFIED Requirements

### Requirement: 对可重放插件执行投递防重放

系统 SHALL 仅在插件对当前请求启用防重放（`replay_guard` 判定为 true）时要求非空投递 ID。进程内防重放键 SHALL 为 `(channel_id, delivery_id)`，窗口 3600 秒、容量 4096；超限时先清理过期记录，再淘汰最早记录。重复投递 SHALL 按成功确认：钉钉与企业微信在 `{errcode, errmsg}` 的 `errmsg` 中返回「重复投递，已忽略」；飞书、GitHub、RustFS 与自定义插件保持平台成功响应形状，不携带原因文案。自定义插件 token-only 模式仅在请求携带配置的投递请求头或 `X-QBot-Nonce` 时启用防重放。

#### Scenario: 缺少投递 ID

- **WHEN** 插件对当前请求启用防重放但未能给出投递 ID
- **THEN** 系统返回 400「缺少投递 ID，无法防重放」

#### Scenario: 自定义插件 token-only 未携带投递 ID

- **WHEN** 自定义插件 token-only 模式请求既没有配置的投递请求头，也没有 `X-QBot-Nonce`
- **THEN** 系统不要求投递 ID，放行并正常处理投递，且不做防重放去重

#### Scenario: 重复投递

- **WHEN** 同一通道在 3600 秒内再次收到相同投递 ID
- **THEN** 系统返回成功确认且不再次推送；钉钉/企业微信文案为「重复投递，已忽略」，其他插件返回平台成功形状

#### Scenario: GitHub 签名正确但缺少投递头

- **WHEN** GitHub 请求签名校验通过但缺少 `X-GitHub-Delivery`
- **THEN** 系统返回 400，且不触发推送