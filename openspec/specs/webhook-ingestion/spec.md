# webhook-ingestion Specification

<!-- 基线证据：backend/src/api/webhook.rs、backend/src/plugins/mod.rs、backend/src/error.rs、backend/tests/webhook_it.rs（HEAD 7930841） -->

## Purpose

接收外部平台投递到 `/webhook/*` 的请求，完成凭据校验、请求体限制、插件验签、负载解析、目标解析与消息渲染，并决定入队、同步降级或拒绝。

## Requirements

### Requirement: 仅暴露插件声明的 Webhook POST 端点

系统 SHALL 只注册 `POST /webhook/{plugin_id}` 与 `POST /webhook/{plugin_id}/{token}` 两个端点，并由插件元数据决定是否接受路径凭据。未知插件、停用插件与不匹配的凭据形态 SHALL 返回插件响应形状的 404。

#### Scenario: 路径凭据插件缺少 token

- **WHEN** `token_in_path=true` 的插件收到 `/webhook/{plugin_id}` 且路径中没有非空 token
- **THEN** 系统返回 404，文案使用该插件的 `path_hint`

#### Scenario: 头部凭据插件收到路径 token

- **WHEN** `token_in_path=false` 的插件收到 `/webhook/{plugin_id}/{token}`
- **THEN** 系统返回 404「该插件不接受路径凭据」

#### Scenario: 未知或停用插件

- **WHEN** 请求的 `plugin_id` 不在注册表中，或插件在 `plugins` 表中未启用
- **THEN** 系统分别返回 404「未知插件」或「插件未启用」

### Requirement: Webhook token 按固定优先级提取

系统 SHALL 按「路径 token > `X-Webhook-Token` > `Authorization: Bearer` > `?token=`」的顺序提取凭据；查询参数只在 `webhook_allow_query_token=true` 时参与。Bearer 的 scheme 比较 SHALL 大小写不敏感。

#### Scenario: 多个来源同时存在

- **WHEN** 请求同时带有路径 token、`X-Webhook-Token` 与 Bearer token
- **THEN** 系统只使用路径 token

#### Scenario: 缺少凭据

- **WHEN** 所有允许的来源都没有非空 token
- **THEN** 系统返回 401「缺少 webhook token」

#### Scenario: 查询参数凭据默认关闭

- **WHEN** 请求只带 `?token=` 且 `webhook_allow_query_token=false`
- **THEN** 系统不读取该参数并返回 401

### Requirement: 按插件与通道校验 Webhook 凭据

系统 SHALL 使用 `hook_type + SHA-256(token)` 查找启用通道，并只接受属于该插件类型的通道。未命中时 SHALL 返回 401「token 无效或通道已停用」。

#### Scenario: 有效 token

- **WHEN** token 的哈希命中该插件的启用通道
- **THEN** 系统继续处理请求，并使用该通道的机器人、推送来源与配置

#### Scenario: token 属于其他插件

- **WHEN** token 有效但通道的 `hook_type` 与路径中的 `plugin_id` 不一致
- **THEN** 系统返回 401「token 无效或通道已停用」

### Requirement: 请求体按插件上限限制

系统 SHALL 在读取请求体前检查纯数字 `Content-Length`，并在流式读取时再次限制大小。普通插件默认上限为 `max_body_bytes`（65536 字节，范围 1024..10485760）；GitHub 使用 `github_max_body_bytes`（默认 2097152，范围 1024..26214400）；自定义插件可覆盖为自身 `body_limit`。

#### Scenario: 声明长度超限

- **WHEN** `Content-Length` 是纯数字且大于插件上限
- **THEN** 系统立即返回 413「请求体过大」

#### Scenario: 流式读取超限

- **WHEN** 实际读取的字节数超过插件上限
- **THEN** 系统返回 413「请求体过大」

#### Scenario: 读取失败

- **WHEN** 请求体读取过程中发生错误
- **THEN** 系统返回 400「请求体读取失败」

### Requirement: 插件验签先于负载解析

系统 SHALL 在请求体读取完成后、JSON 解析之前调用插件 `verify`，拒绝状态码与文案由插件决定。空请求体 SHALL 视为 `{}`；非法 JSON SHALL 返回 400「请求体不是合法 JSON」。

#### Scenario: 验签失败

- **WHEN** 插件 `verify` 返回拒绝
- **THEN** 系统直接返回插件给出的状态码与响应体，不解析负载

#### Scenario: 空请求体

- **WHEN** 请求体为空且插件验签通过
- **THEN** 系统按 `{}` 继续解析

#### Scenario: 非法 JSON

- **WHEN** 请求体非空且不是合法 JSON
- **THEN** 系统返回 400「请求体不是合法 JSON」

### Requirement: 解析结果区分忽略与负载错误

插件解析结果 SHALL 区分「合法但不订阅」与「负载非法」。前者按 200 确认并记录投递，后者返回 400。

#### Scenario: 合法但不订阅

- **WHEN** 插件 `parse` 返回 `Ignored` 并附带原因
- **THEN** 系统返回 200，响应文案为该原因

#### Scenario: 负载非法

- **WHEN** 插件 `parse` 返回 `Payload` 错误
- **THEN** 系统返回 400 与该错误文案

### Requirement: 对可重放插件执行投递防重放

系统 SHALL 对声明 `replay_guard=true` 的插件要求非空投递 ID。进程内防重放键 SHALL 为 `(channel_id, delivery_id)`，窗口 3600 秒、容量 4096；超限时先清理过期记录，再淘汰最早记录。重复投递 SHALL 按成功确认。

#### Scenario: 缺少投递 ID

- **WHEN** 插件声明 `replay_guard=true` 但未能给出投递 ID
- **THEN** 系统返回 400「缺少投递 ID，无法防重放」

#### Scenario: 重复投递

- **WHEN** 同一通道在 3600 秒内再次收到相同投递 ID
- **THEN** 系统返回成功确认「重复投递，已忽略」，且不再次推送

#### Scenario: GitHub 签名正确但缺少投递头

- **WHEN** GitHub 请求签名校验通过但缺少 `X-GitHub-Delivery`
- **THEN** 系统返回 400，且不触发推送

### Requirement: 解析机器人上下文与推送目标

系统 SHALL 通过通道的 `bot_profile_id` 加载启用机器人；机器人不存在或未启用时返回 502「机器人配置不可用」。目标解析 SHALL 优先使用请求体的 `group_openid`，其次 `openid`；请求体提供非空但非法的目标时 SHALL 得到空目标且不回退默认值。缺省目标依次取机器人的 `default_group_openid`、`default_openids`（最多 50 个）。

#### Scenario: 使用默认目标

- **WHEN** 请求体没有目标字段且机器人配置了默认群或默认用户
- **THEN** 系统使用默认目标逐条推送

#### Scenario: 请求体目标优先

- **WHEN** 请求体同时提供 `group_openid` 与 `openid`
- **THEN** 系统只使用 `group_openid`

#### Scenario: 没有可用目标

- **WHEN** 解析结果为空且机器人没有默认目标
- **THEN** 系统返回 400「未指定推送目标且机器人未配置默认目标」

#### Scenario: 机器人密钥无法解密

- **WHEN** 机器人 AppSecret 解密失败
- **THEN** 系统返回 502「机器人密钥无法解密，请检查 APP_SECRET_KEY」

### Requirement: 目标标识必须符合平台格式

系统 SHALL 对每个推送目标执行 `trim`，要求非空、字符数不超过 128，且仅包含 ASCII 字母、数字、下划线与连字符。

#### Scenario: 非法目标

- **WHEN** 目标包含空格、斜杠、中文或其他非允许字符
- **THEN** 系统按非法目标处理，不尝试发送

### Requirement: 标注消息来源并生成请求标识

系统 SHALL 为每次 Webhook 请求生成 UUID simple 格式的 `request_id`。请求带 `X-QBot-Debug` 时来源固定为「推送调试」，否则使用通道的 `push_source`；渲染后的消息头部 SHALL 标注该来源。

#### Scenario: 调试请求

- **WHEN** 请求带有 `X-QBot-Debug`
- **THEN** 消息来源显示为「推送调试」

#### Scenario: 普通请求

- **WHEN** 请求没有 `X-QBot-Debug`
- **THEN** 消息来源使用通道配置的 `push_source`

### Requirement: 以稳定幂等键入队

系统 SHALL 使用 `SHA-256("push:{hook_type}:{channel_id}:{delivery_id 或 request_id}")` 的前 36 位十六进制作为入队幂等键。首次入队成功返回 200「ok」；同一幂等键重复入队返回 200「重复投递，已忽略」且不新增任务。

#### Scenario: 首次入队

- **WHEN** 幂等键尚不存在且队列未满
- **THEN** 系统写入推送任务并返回 200「ok」

#### Scenario: 重复入队

- **WHEN** 同一幂等键已存在
- **THEN** 系统返回 200「重复投递，已忽略」

#### Scenario: 同一投递落到不同通道

- **WHEN** 相同投递 ID 被投递到两个不同通道
- **THEN** 两个通道各自生成幂等键并各自入队

### Requirement: 队列繁忙或不可用时按插件与运行模式降级

队列已满时，`Reject503` 插件 SHALL 返回 503「推送队列繁忙，请稍后重试」；`SyncFallback` 插件 SHALL 转入同步回退。队列未配置或后端错误时，`all` 模式 SHALL 同步回退；`web`/`worker` 拆分模式 SHALL 一律返回 503。

#### Scenario: Reject503 插件遇到队列满

- **WHEN** 队列达到全局或单用户上限且插件策略为 `Reject503`
- **THEN** 系统返回 503「推送队列繁忙，请稍后重试」

#### Scenario: GitHub 遇到队列满

- **WHEN** GitHub 通道遇到队列满或队列不可用
- **THEN** 系统尝试同步发送

#### Scenario: 拆分模式队列不可用

- **WHEN** `APP_MODE` 为 `web` 或 `worker` 且队列不可用
- **THEN** 系统返回 503，不执行同步发送

### Requirement: 同步回退保证单次投递

同步回退 SHALL 只在 `all` 模式执行，并先以 `delivery:{sha256(channel_id:delivery_id)}` 在数据库抢占投递权（TTL 300 秒）。重复投递 SHALL 返回 200「重复投递，已忽略」；抢占查询失败只记日志并继续发送。发送全部成功返回 200「ok」，全部失败返回 502「推送失败，请稍后重试」，部分失败返回 502「部分目标推送失败」，失败时释放投递占位以允许重投。

#### Scenario: 同步发送成功

- **WHEN** 同步回退中所有目标发送成功
- **THEN** 系统返回 200「ok」

#### Scenario: 同步回退重复投递

- **WHEN** 同一通道的同一投递 ID 在 300 秒内再次进入同步回退
- **THEN** 系统返回 200「重复投递，已忽略」，且只发送一次

#### Scenario: 部分目标失败

- **WHEN** 同步回退中至少一个目标失败且没有全部失败
- **THEN** 系统返回 502「部分目标推送失败」，并释放投递占位

### Requirement: Webhook 响应遵循插件契约

Webhook 端点 SHALL 使用插件定义的响应体，不使用通用 `{"detail": ...}` 错误结构。插件未启用、未知插件、凭据错误与请求体错误 SHALL 仍返回对应插件形状的错误响应。

#### Scenario: 插件定义错误响应

- **WHEN** 飞书插件处理失败
- **THEN** 系统返回飞书形状的 `{"code":..., "msg":..., "data":{"error":...}}`

#### Scenario: 通用 API 错误

- **WHEN** 非 Webhook 接口发生应用错误
- **THEN** 系统返回 `{"detail":"中文信息"}`，并按 400/401/403/404/409/422/429/502/503/500 映射状态码

#### Scenario: 限流错误

- **WHEN** 请求被限流
- **THEN** 系统返回 429，并携带 `Retry-After`
