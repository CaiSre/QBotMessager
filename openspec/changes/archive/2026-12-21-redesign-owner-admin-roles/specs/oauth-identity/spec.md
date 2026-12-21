# Spec Delta

## MODIFIED Requirements

### Requirement: OAuth 提供方管理

仅 `owner` SHALL 可通过 `/api/admin/oauth-providers` 管理提供方；管理员与普通用户访问返回 403「仅所有者可操作」。`key` 必须为 1..64 个小写字母、数字、连字符或下划线；`display_name` 1..128；`client_id` 1..255；`client_secret` 1..512；授权、令牌与用户信息 URL 必填、不超过 512 字符且为 `https`（localhost、127.0.0.1、::1 可用 `http`），禁止用户信息、任一查询分隔符 `?` 与锚点 `#`（即使为空）；`scopes` 不超过 255；字段名 1..64。密钥 SHALL 加密保存，列表 SHALL 只返回掩码。

#### Scenario: 非 HTTPS 提供方地址

- **WHEN** 提供方 URL 使用非回环主机的 `http`
- **THEN** 系统拒绝保存

#### Scenario: GitHub 预设

- **WHEN** `key=github` 且 `use_github_preset=true`
- **THEN** 系统为空字段填入 GitHub 预设地址，且 `email_verified` 默认为 false

#### Scenario: 更新密钥

- **WHEN** PATCH 提交非空 `client_secret`
- **THEN** 系统加密替换旧密钥；空字符串表示清空

#### Scenario: 空查询或锚点

- **WHEN** 提供方 URL 以空 `?` 或 `#` 结尾
- **THEN** 系统拒绝保存

#### Scenario: 管理员访问提供方管理

- **WHEN** 管理员或普通用户请求 `/api/admin/oauth-providers`
- **THEN** 系统返回 403「仅所有者可操作」