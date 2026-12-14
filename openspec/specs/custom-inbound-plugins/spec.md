# custom-inbound-plugins Specification

## Purpose

让超级管理员定义自定义入站 Webhook，支持签名或 token-only 鉴权与请求体字段映射。

## Requirements

### Requirement: 插件定义与标识
自定义插件 ID MUST 为 `custom-{slug}`；slug MUST 匹配 `^[a-z0-9][a-z0-9-]{0,63}$`。名称 MUST 为 1 到 128 字符，说明 MUST 不超过 512 字符；投递头 MUST 最多 16 个、单个不超过 128 且符合 RFC 7230 token；消息规则 MUST 为对象，值 MUST 是 `$.a.b` 形式的字符串路径。

证据：`backend/src/plugins/custom.rs:29-54,331-421`。

#### Scenario: 非法 slug
- **WHEN** slug 含大写字母、下划线或超长
- **THEN** 返回 400

#### Scenario: 投递头非法
- **WHEN** 投递头超过 16 个或含非法字符
- **THEN** 返回 400

### Requirement: 插件管理与热加载
超管 MUST 可通过 `/api/admin/custom-plugins` 创建、编辑、启停与删除自定义插件；编辑 MUST NOT 修改 slug。创建、编辑或删除后 MUST 热加载注册表；热加载失败 MUST 只记录日志且不回滚数据。启动时 MUST 只注册 enabled 的定义。

证据：`backend/src/api/admin.rs:1515-1785`、`backend/src/plugins/mod.rs:389-417`。

#### Scenario: 热加载成功
- **WHEN** 保存定义
- **THEN** 后续请求立即使用新配置

#### Scenario: 热加载失败
- **WHEN** 注册表重载失败
- **THEN** 数据保留，下一次重启或改动时再生效

### Requirement: 自定义插件入口
自定义插件 MUST 接受 `/webhook/custom-{slug}`；未轮换通道 MUST 兼容 `/webhook/custom-{slug}/{token}`。凭据 MUST 可通过 `X-Webhook-Token`、`Authorization: Bearer` 或开启时的查询参数传递。

证据：`backend/src/plugins/custom.rs:131-204`、`backend/src/api/webhook.rs:457-493`。

#### Scenario: 新路径
- **WHEN** 请求 `custom-{slug}` 并提供 token 头
- **THEN** 正常处理

#### Scenario: 旧路径兼容
- **WHEN** 通道未轮换且使用路径 token
- **THEN** 请求仍被接受

### Requirement: 签名鉴权
默认 `auth_mode=signature` 时 MUST 校验 `X-QBot-Timestamp`（正负 300 秒）、`X-QBot-Nonce`（16 到 128 位 URL-safe 字符）与 `X-QBot-Signature: sha256=<hex>`。HMAC MUST 覆盖方法、路径、时间戳、nonce、请求体 SHA-256，以及按配置顺序的投递头名和值。

证据：`backend/src/plugins/custom.rs:253-329`。

#### Scenario: 签名有效
- **WHEN** 签名匹配且时间戳在窗口内
- **THEN** 接受请求

#### Scenario: 时间或 nonce 非法
- **WHEN** 时间戳超出正负 300 秒或 nonce 格式非法
- **THEN** 返回 401

#### Scenario: 签名不匹配
- **WHEN** HMAC 校验失败
- **THEN** 返回 401

### Requirement: Token-only 鉴权
`auth_mode=token_only` 时 MUST 只校验通道 token，MUST NOT 要求或生成签名密钥。该模式未配置投递头时 MUST 关闭重放保护。

证据：`backend/src/plugins/custom.rs:196-204`、`backend/src/api/admin.rs:1166-1364`。

#### Scenario: 无签名请求
- **WHEN** token-only 通道收到不带签名的请求
- **THEN** 只要 token 有效即接受

#### Scenario: 签名密钥
- **WHEN** token-only 模式提交签名密钥
- **THEN** 不生成也不使用该密钥

### Requirement: 投递 ID 与重放
投递 ID MUST 优先取配置的请求头首个非空值，否则 MUST 取 `X-QBot-Nonce`。未轮换且无投递头、无签名密钥的旧通道 MAY 保持可重放；签名轮换后无投递头 MUST 使用 nonce 兜底。

证据：`backend/src/plugins/custom.rs:131-251,472-546`。

#### Scenario: 投递头优先
- **WHEN** `delivery_headers` 中某个头有值
- **THEN** 使用该头作为投递 ID

#### Scenario: nonce 兜底
- **WHEN** 没有可用的投递头
- **THEN** 使用 nonce 作为投递 ID

### Requirement: 字段映射
`message_rules` MUST 将请求体 JSON Pointer 映射到 `title`、`content`、`source`、`url`；无规则时 MUST 将整段 JSON 作为文本；缺失字段 MUST 按空值处理而不报错。自定义插件 MUST 只使用机器人默认目标，不读取请求体目标字段。

证据：`backend/src/plugins/custom.rs:472-546`。

#### Scenario: 规则命中
- **WHEN** 请求体字段匹配规则
- **THEN** 生成对应标题、正文、来源与链接

#### Scenario: 无规则
- **WHEN** 未配置消息规则
- **THEN** 整段 JSON 作为正文

#### Scenario: 忽略请求体目标
- **WHEN** 请求体包含 openid 或 group_openid
- **THEN** 忽略该字段并使用机器人默认目标
