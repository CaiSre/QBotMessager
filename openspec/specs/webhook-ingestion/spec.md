# webhook-ingestion Specification

<!-- 基线证据：backend/src/api/webhook.rs、backend/src/plugins/mod.rs、backend/src/error.rs、backend/tests/webhook_it.rs（HEAD 7930841） -->

## Purpose

接收外部平台投递到 `/webhook/*` 的请求，完成凭据校验、请求体限制、插件验签、负载解析、目标解析与消息渲染，并决定入队、同步降级或拒绝。

## Requirements

### Requirement: 仅暴露插件声明的 Webhook POST 端点

系统 SHALL 只注册 `POST /webhook/{plugin_id}` 与 `POST /webhook/{plugin_id}/{token}` 两个端点；是否要求路径凭据由 `meta.token_in_path` 决定，是否接受路径凭据由 `meta.accepts_path_token` 决定。未知插件、停用插件与不匹配的凭据形态 SHALL 返回插件响应形状的 404。

#### Scenario: 路径凭据插件缺少 token

- **WHEN** `token_in_path=true` 的插件收到 `/webhook/{plugin_id}` 且路径中没有非空 token
- **THEN** 系统返回 404，文案使用该插件的 `path_hint`

#### Scenario: 头部凭据插件收到路径 token

- **WHEN** `token_in_path=false` 且 `accepts_path_token=false` 的插件收到 `/webhook/{plugin_id}/{token}`
- **THEN** 系统返回 404「该插件不接受路径凭据」

#### Scenario: 接受路径凭据但非必需

- **WHEN** `token_in_path=false` 且 `accepts_path_token=true` 的插件（RustFS、自定义插件）收到路径 token
- **THEN** 系统允许按主流程提取路径 token，不返回路径形态错误

#### Scenario: 未知或停用插件

- **WHEN** 请求的 `plugin_id` 不在注册表中，或插件在 `plugins` 表中未启用
- **THEN** 系统分别返回 404「未知插件」或「插件未启用」

### Requirement: Webhook token 按固定优先级提取

系统 SHALL 按「路径 token > `X-Webhook-Token` > `Authorization: Bearer` > `?token=`」的顺序提取凭据；路径 token、`X-Webhook-Token` 与 Bearer token 均去除首尾空白后再判空与使用；查询参数只在 `webhook_allow_query_token=true` 时参与。Bearer 的 scheme 比较 SHALL 大小写不敏感。

#### Scenario: 多个来源同时存在

- **WHEN** 请求同时带有路径 token、`X-Webhook-Token` 与 Bearer token
- **THEN** 系统只使用路径 token

#### Scenario: 缺少凭据

- **WHEN** 所有允许的来源都没有非空 token
- **THEN** 系统返回 401「缺少 webhook token」

#### Scenario: 查询参数凭据默认关闭

- **WHEN** 请求只带 `?token=` 且 `webhook_allow_query_token=false`
- **THEN** 系统不读取该参数并返回 401

#### Scenario: 空白凭据

- **WHEN** 头部 token 只包含首尾空白或内部空白填充
- **THEN** 系统 trim 后判空，空值按缺少凭据处理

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

插件解析结果 SHALL 区分「合法但不订阅」与「负载非法」。前者按 200 确认并记录投递，后者返回 400。对于 `{errcode, errmsg}` 响应形状的插件（钉钉、企业微信），Ignored 的 200 响应 `errmsg` 为原因文案；飞书、GitHub、RustFS 与自定义插件保持各自平台成功响应形状，不回传原因文案。

#### Scenario: 合法但不订阅

- **WHEN** 插件 `parse` 返回 `Ignored` 并附带原因
- **THEN** 系统返回 200；钉钉/企业微信响应携带该原因文案，其他插件返回平台成功形状

#### Scenario: 负载非法

- **WHEN** 插件 `parse` 返回 `Payload` 错误
- **THEN** 系统返回 400 与该错误文案（按插件响应形状）

#### Scenario: 非错误码插件忽略

- **WHEN** GitHub、RustFS、飞书或自定义插件返回 `Ignored`
- **THEN** 系统返回 200 平台成功响应，不携带忽略原因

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

### Requirement: 解析机器人上下文与推送目标

系统 SHALL 通过通道快照加载启用的投递账号、逻辑接收人与平台目标，并把目标解析为 QQ 与微信接收人列表。账号、通道或目标上下文不存在、停用或归属不一致时 SHALL 返回 502「投递配置不可用」；部分目标在运行时缺少或失去可用绑定时 SHALL 仍为其余可用目标创建 delivery，缺失绑定的目标保留空 `binding_id` 并在执行阶段记录 `binding_missing` 或跳过，不得阻止其他可用目标投递；仅当全部目标不可用时 SHALL 返回 400「通道没有可用的投递目标」。请求体 SHALL NOT 参与目标解析；通道没有运行时可用目标时 SHALL 返回 400。数据库查询失败 SHALL 返回 503「数据库繁忙，请稍后重试」。

#### Scenario: 使用默认目标

- **WHEN** 请求体没有平台目标字段且通道配置了可用接收人
- **THEN** 系统使用通道快照中的目标

#### Scenario: 请求体目标优先

- **WHEN** 请求体顶层提供 `group_openid`、`openid` 或 `wechat_user_id`
- **THEN** 系统返回 400，不再让请求体目标覆盖通道配置

#### Scenario: 没有可用目标

- **WHEN** 通道快照没有任何可用目标
- **THEN** 系统返回 400「通道没有可用的投递目标」

#### Scenario: 机器人密钥无法解密

- **WHEN** 投递账号凭据无法解密
- **THEN** 系统返回 502「投递配置不可用」

#### Scenario: 使用通道配置目标

- **WHEN** 请求体没有平台目标字段且通道配置了可用接收人
- **THEN** 系统按通道快照生成对应 QQ/微信 targets

#### Scenario: 部分目标失效

- **WHEN** 通道配置多个目标，其中部分接收人缺少对应平台绑定或绑定在执行前失效
- **THEN** 系统为其余可用目标创建并投递，失效目标在执行阶段记录阻断状态，不导致整条请求失败

#### Scenario: 通道目标全部失效

- **WHEN** 运行时解析发现通道的接收人或绑定全部失效
- **THEN** 系统返回 400「通道没有可用的投递目标」

#### Scenario: 投递账号不可用

- **WHEN** 通道引用的投递账号已删除、停用或不属于通道所有者
- **THEN** 系统返回 502「投递配置不可用」

#### Scenario: 数据库查询失败

- **WHEN** 加载通道、账号或接收人时数据库异常
- **THEN** 系统返回 503「数据库繁忙，请稍后重试」，不把异常伪装成无目标

### Requirement: 目标标识必须符合平台格式

系统 SHALL 按平台分别校验目标标识：QQ 用户 `openid` 与群 `group_openid` 在 `trim` 后必须非空、字符数不超过 128，且仅包含 ASCII 字母、数字、下划线与连字符；微信目标 SHALL 使用 iLink `UserId` 规则，在 `trim` 后必须非空、不超过 256 个字符且不包含控制字符。校验 SHALL 在通道目标保存、绑定写入、快照加载、提交与发送前执行；非法目标 SHALL 按非法目标或配置不可用处理，不尝试发送。

#### Scenario: 非法目标

- **WHEN** QQ 目标包含空格、斜杠、中文或其他非允许字符或超过 128 字符，或微信目标为空、超过 256 字符或包含控制字符
- **THEN** 系统按非法目标处理，不尝试发送

#### Scenario: 非法 QQ 目标

- **WHEN** QQ 目标包含空格、斜杠、中文或其他非允许字符，或超过 128 字符
- **THEN** 系统按非法目标处理（保存时报错或执行阶段记录 `platform_target_invalid`），不尝试发送

#### Scenario: 非法微信目标

- **WHEN** 微信目标为空、超过 256 字符或包含控制字符
- **THEN** 系统拒绝写入绑定或按非法目标处理，不尝试发送

#### Scenario: 合法目标

- **WHEN** QQ 目标仅包含允许字符且不超过 128 字符，微信目标满足 UserId 规则
- **THEN** 系统正常解析并投递

### Requirement: 标注消息来源并生成请求标识

系统 SHALL 为每次 Webhook 请求生成 UUID simple 格式的 `request_id`。请求带 `X-QBot-Debug` 时来源固定为「推送调试」，否则使用通道的 `push_source`；渲染后的消息头部 SHALL 标注该来源。

#### Scenario: 调试请求

- **WHEN** 请求带有 `X-QBot-Debug`
- **THEN** 消息来源显示为「推送调试」

#### Scenario: 普通请求

- **WHEN** 请求没有 `X-QBot-Debug`
- **THEN** 消息来源使用通道配置的 `push_source`

### Requirement: 以稳定幂等键入队

系统 SHALL 使用 `leg_dedupe_key(delivery_id, leg_id) = SHA-256("push:delivery:{delivery_id}:leg:{leg_id}")` 的前 36 位十六进制作为 leg 任务的队列 `idempotency_key`。同一 delivery 的多个 leg 拥有互不相同的键；同一 leg 重复派发 SHALL 命中已存在任务并返回 `Ok(false)`，不新增任务。Webhook 重复投递 SHALL 由 deliveries 的 `request_id` 唯一约束、`provider_delivery_hash` 与进程内防重放识别，重复时返回 200「重复投递，已忽略」且不新增 delivery、leg 或任务。首次入队成功返回 200「ok」。

#### Scenario: 首次入队

- **WHEN** leg 幂等键尚不存在且队列未满
- **THEN** 系统写入该 leg 的推送任务并返回 200「ok」

#### Scenario: 同一 leg 重复派发

- **WHEN** 同一 delivery 的同一 leg 被再次派发
- **THEN** 幂等键命中已存在任务，系统返回已存在且不新增任务

#### Scenario: 重复入队

- **WHEN** 同一通道的同一提供方投递（同一请求在防重放与唯一约束范围内）再次入队
- **THEN** 系统返回 200「重复投递，已忽略」且不新增任务

#### Scenario: 同一 delivery 多个 leg

- **WHEN** 同一 delivery 的主 leg 与备用 leg 分别入队
- **THEN** 两个 leg 使用不同的 leg 粒度幂等键，不会互相覆盖或判定重复

#### Scenario: Webhook 重复投递

- **WHEN** 同一提供方投递 ID 或同一请求在防重放/唯一约束范围内再次到达
- **THEN** 系统返回 200「重复投递，已忽略」且不新增 delivery、leg 或队列任务

#### Scenario: 同一投递落到不同通道

- **WHEN** 相同投递 ID 被投递到两个不同通道
- **THEN** 两个通道各自创建 delivery/leg 并各自生成 leg 粒度幂等键入队

### Requirement: 队列繁忙或不可用时按插件与运行模式降级

队列已满时，`Reject503` 插件 SHALL 返回 503；`SyncFallback` 插件仅在 `single` 模式且 `all` 运行模式下同步发送。`failover` 在队列已满、未配置或后端错误时 SHALL 一律返回 503，不得绕过队列执行同步发送。系统 SHALL NOT 接受新的 `parallel` 通道。

#### Scenario: Reject503 插件遇到队列满

- **WHEN** 队列达到全局或单用户上限且插件策略为 `Reject503`
- **THEN** 系统返回 503「推送队列繁忙，请稍后重试」

#### Scenario: GitHub 遇到队列满

- **WHEN** `single` 模式的 GitHub 通道在 `all` 模式下遇到队列满或队列不可用
- **THEN** 系统尝试同步发送

#### Scenario: 拆分模式队列不可用

- **WHEN** `APP_MODE` 为 `web` 或 `worker` 且队列不可用
- **THEN** 系统返回 503，不执行同步发送

#### Scenario: 双通道模式遇到队列不可用

- **WHEN** 通道为 `failover` 且队列不可用
- **THEN** 系统返回 503，不执行同步发送

### Requirement: 同步回退保证单次投递

同步回退 SHALL 只用于 `all` 模式下的 `single` 通道，并先以 `delivery:{sha256(channel_id:delivery_id)}` 在数据库抢占投递权（TTL 300 秒）。重复投递 SHALL 返回 200「重复投递，已忽略」；抢占查询失败只记日志并继续发送。发送全部成功返回 200「ok」，全部失败返回 502「推送失败，请稍后重试」，部分失败返回 502「部分目标推送失败」，失败时释放投递占位以允许重投。同步执行过程返回基础设施/数据库错误（未产生有效 target 结果）时 SHALL 返回 503「数据库繁忙，请稍后重试」并释放投递占位与平台投递哈希，而非 502。

#### Scenario: 同步发送成功

- **WHEN** `single` 通道同步回退中所有目标发送成功
- **THEN** 系统返回 200「ok」

#### Scenario: 同步回退重复投递

- **WHEN** 同一通道的同一投递 ID 在已成功发送后的 300 秒内再次进入同步回退
- **THEN** 系统返回 200「重复投递，已忽略」，且只发送一次

#### Scenario: 双通道尝试同步回退

- **WHEN** `failover` 通道试图使用同步回退
- **THEN** 系统拒绝同步回退并返回 503

#### Scenario: 部分目标失败

- **WHEN** 同步回退中至少一个目标失败且没有全部失败
- **THEN** 系统返回 502「部分目标推送失败」，释放投递占位但保留平台投递哈希；同 ID 重投复用原投递，只补发未送达目标

#### Scenario: 同步部分失败后并发重投

- **WHEN** 上游重投同一部分失败的投递 ID，但另一请求正在补发
- **THEN** 未获得占位的请求返回 502，不发送消息，也不将其记为成功确认

#### Scenario: 同步执行内部错误

- **WHEN** 首次同步执行返回执行器或数据库错误，未得到目标级结果
- **THEN** 系统返回 503「数据库繁忙，请稍后重试」，释放投递占位并清除平台投递哈希

#### Scenario: 部分成功后重投时原正文已清理

- **WHEN** 同步回退已部分成功，但保留策略已清理原投递正文
- **THEN** 同一投递 ID 重投返回 502，不重建投递，也不再次发送已成功目标

### Requirement: Webhook 响应遵循插件契约

Webhook 端点 SHALL 使用插件定义的响应体，不使用通用 `{"detail": ...}` 错误结构。插件未启用、未知插件、凭据错误与请求体错误 SHALL 仍返回对应插件形状的错误响应。Ignored 与重复投递的原因文案仅在 `{errcode, errmsg}` 响应形状中输出（钉钉、企业微信）；飞书保持 `{"code":0,"msg":"success","data":{}}`，GitHub、RustFS 与自定义插件保持 `{"ok":true}` 成功形状且不携带原因文案。非 Webhook 接口发生应用错误时 SHALL 返回 `{"detail":"中文信息"}`，按 400/401/403/404/409/422/429/502/503/500 映射状态码；429 SHALL 带 `Retry-After`。

#### Scenario: 插件定义错误响应

- **WHEN** 飞书插件处理失败
- **THEN** 系统返回飞书形状的 `{"code":..., "msg":..., "data":{"error":...}}`

#### Scenario: 平台成功响应不携带原因

- **WHEN** 飞书、GitHub、RustFS 或自定义插件返回成功确认（含 Ignored 与重复投递）
- **THEN** 响应保持该平台成功形状，不写入原因文案

#### Scenario: 通用 API 错误

- **WHEN** 非 Webhook 接口发生应用错误
- **THEN** 系统返回 `{"detail":"中文信息"}`，并按 400/401/403/404/409/422/429/502/503/500 映射状态码

#### Scenario: 限流错误

- **WHEN** 请求被限流
- **THEN** 系统返回 429，并携带 `Retry-After`

### Requirement: 拒绝请求体平台目标字段

Webhook JSON 请求体顶层出现 `openid`、`group_openid` 或 `wechat_user_id` 时，系统 SHALL 对所有插件统一返回 400，并提示投递目标必须由通道配置；`meta.body_targets` 只作为插件能力声明，不改变该拒绝策略。系统 SHALL NOT 静默忽略、覆盖或回退到通道目标。

#### Scenario: 请求体包含 openid

- **WHEN** Webhook 请求体顶层包含 `openid`
- **THEN** 系统返回 400，不创建 delivery

#### Scenario: 请求体包含 QQ 群目标

- **WHEN** Webhook 请求体顶层包含 `group_openid`
- **THEN** 系统返回 400，不创建 delivery

#### Scenario: 请求体包含微信目标

- **WHEN** Webhook 请求体顶层包含 `wechat_user_id`
- **THEN** 系统返回 400，不创建 delivery

#### Scenario: 内置插件声明 body_targets 仍拒绝请求体目标

- **WHEN** 钉钉、企业微信、飞书或 GitHub（`body_targets=true`）请求体顶层包含目标字段
- **THEN** 系统仍按统一规则返回 400，不使用请求体目标
