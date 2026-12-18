# hook-plugins Specification

<!-- 基线证据：backend/src/plugins/*.rs、backend/src/api/admin.rs、backend/tests/webhook_it.rs、backend/tests/admin_it.rs（HEAD 7930841） -->

## Purpose

定义 Webhook 插件的统一契约、五个内置插件的行为、自定义插件的配置与鉴权方式，以及注册表的热加载规则，使新增平台不需要改动接收主链路。

## Requirements

### Requirement: 插件必须实现统一契约

插件 SHALL 提供 `meta()` 与 `respond()`，其余能力通过默认实现或覆盖提供：请求体上限、事件提取、验签、投递 ID、防重放开关、Webhook 地址、token-only 支持以及通道创建与轮换行为。`meta()` SHALL 显式声明 `token_in_path`（路径凭据是否必需）、`accepts_path_token`（是否接受路径凭据）、`body_targets` 与 `replay_guard`。默认能力、内置与自定义插件的能力矩阵、路径凭据拒绝文案及各插件响应形状见场景。

#### Scenario: 使用默认能力

- **WHEN** 插件只实现 `meta()` 与 `respond()`
- **THEN** 系统使用全局请求体上限、默认验签通过、无投递 ID、不防重放，`accepts_path_token=false` 且 `body_targets=true`

#### Scenario: 非路径插件收到路径凭据

- **WHEN** `accepts_path_token=false` 的插件收到 `/webhook/{plugin_id}/{token}`
- **THEN** 系统返回 404「该插件不接受路径凭据」

#### Scenario: token-only 通道

- **WHEN** 插件未声明支持 token-only，却收到 `auth_mode=token` 的通道创建请求
- **THEN** 系统返回 422「该插件不支持 token-only 模式」

#### Scenario: 轮换通道

- **WHEN** 插件未覆盖轮换逻辑
- **THEN** 系统保留通道原有 `extra` 数据且不返回新的签名密钥

#### Scenario: 平台响应形状

- **WHEN** 非 `{errcode, errmsg}` 形状的插件返回 Ignored 或重复投递成功
- **THEN** 响应保持该平台的成功形状，不把原因文案写入响应体

### Requirement: 注册表固定内置插件顺序并隔离自定义插件

内置插件 SHALL 按 `dingtalk`、`wecom`、`feishu`、`github`、`rustfs` 的顺序注册。`all()` SHALL 先返回内置插件，再按 ID 排序返回自定义插件。自定义插件 ID 与内置插件冲突时 SHALL 忽略自定义项，内置插件保持不变。

#### Scenario: 列出插件

- **WHEN** 系统已安装五个内置插件与多个自定义插件
- **THEN** 内置插件保持固定顺序，自定义插件按 ID 排序排在其后

#### Scenario: 自定义插件与内置插件重名

- **WHEN** 自定义插件计算出的 ID 与内置插件相同
- **THEN** 注册表保留内置插件并忽略该自定义插件

### Requirement: 插件安装只补缺失状态

安装内置插件 SHALL 只为缺失的插件补行，不覆盖已有启停状态，且五个内置插件默认启用。安装自定义插件 SHALL 只为已启用的定义补安装行并注册；停用的自定义插件不注册，其 Webhook 端点按未知插件处理。

#### Scenario: 重复安装内置插件

- **WHEN** 管理员已停用某个内置插件后进程再次启动
- **THEN** 系统保留停用状态，不重新启用

#### Scenario: 停用自定义插件

- **WHEN** 自定义插件定义为停用状态
- **THEN** 该插件不进入注册表，访问其 Webhook 端点返回未知插件

### Requirement: 内置钉钉与企业微信插件

钉钉与企业微信插件 SHALL 使用头部或查询参数凭据、不接受路径凭据、不防重放、队列满时返回 503，并使用 `{errcode, errmsg}` 响应。两者的投递 ID SHALL 依次读取 `msgid`、`msg_id`、`msgId`。成功响应为 `{"errcode":0,"errmsg":"ok"}`；Ignored 与重复投递返回 200，`errmsg` 为对应原因文案（重复投递为「重复投递，已忽略」）；错误响应保持 `{errcode, errmsg}` 形状。

#### Scenario: 钉钉或企业微信成功接收

- **WHEN** 凭据有效且负载解析成功
- **THEN** 系统返回 `{"errcode":0,"errmsg":"ok"}`

#### Scenario: 队列繁忙

- **WHEN** 队列达到上限
- **THEN** 钉钉或企业微信插件返回 503，响应体保持 `{errcode, errmsg}` 形状

#### Scenario: 路径凭据被拒绝

- **WHEN** 请求使用 `/webhook/dingtalk/{token}` 或 `/webhook/wecom/{token}`
- **THEN** 系统返回 404「该插件不接受路径凭据」

#### Scenario: 忽略与重复原因

- **WHEN** 钉钉或企业微信请求被解析为 Ignored 或命中防重放重复投递
- **THEN** 系统返回 200 `{errcode, errmsg}`，`errmsg` 包含对应原因文案

### Requirement: 内置飞书插件

飞书插件 SHALL 使用 `header.event_id` 作为投递 ID、不接受路径凭据、不防重放、队列满时返回 503。成功响应 SHALL 固定为 `{"code":0,"msg":"success","data":{}}`；Ignored 与重复投递的 200 响应也保持该成功形状，不回传原因文案；失败响应 SHALL 为 `{"code":errcode,"msg":errmsg,"data":{"error":errmsg}}`。

#### Scenario: 飞书成功接收

- **WHEN** 凭据有效且负载解析成功
- **THEN** 系统返回 `{"code":0,"msg":"success","data":{}}`

#### Scenario: 飞书处理失败

- **WHEN** 凭据无效或负载非法
- **THEN** 系统返回飞书形状的错误响应，不返回 `{"detail":...}`

#### Scenario: 飞书忽略或重复投递

- **WHEN** 飞书请求被忽略或命中重复投递
- **THEN** 系统返回 200 `{"code":0,"msg":"success","data":{}}`，不携带原因文案

### Requirement: 内置 GitHub 插件

GitHub 插件 SHALL 使用路径凭据（`token_in_path=true`、`accepts_path_token=true`）、强制防重放、队列满或不可用时同步降级。通道的 `secret` 可选（最长 512 字符，留空自动生成 32 字节随机值），落库前 SHALL 加密到 `extra.secret_cipher`。投递 ID SHALL 取去除首尾空白后的 `X-GitHub-Delivery`。成功（含 Ignored 与重复投递）响应 SHALL 为 `{"ok":true}`，不携带原因文案；失败响应 SHALL 为 `{"ok":false,"error":"..."}`。

#### Scenario: 创建 GitHub 通道

- **WHEN** 管理员创建 GitHub 通道且未提供 secret
- **THEN** 系统生成 32 字节随机 secret，加密保存，并只在创建响应中返回一次明文凭据

#### Scenario: 轮换 GitHub 通道

- **WHEN** 管理员轮换 GitHub 通道
- **THEN** 系统同时生成新的 webhook token 与新的签名 secret，并加密保存

#### Scenario: GitHub 成功响应形状

- **WHEN** GitHub 请求成功、被忽略或重复投递
- **THEN** 系统返回 200 `{"ok":true}`，不回传原因文案

#### Scenario: GitHub 失败响应形状

- **WHEN** 签名错误、请求体非法或处理失败
- **THEN** 系统返回 `{"ok":false,"error":"..."}`

### Requirement: GitHub 使用 HMAC-SHA256 验签

GitHub 插件 SHALL 对原始请求体计算 HMAC-SHA256，并与 `X-Hub-Signature-256` 的 `sha256=` 值做常量时间比较。未配置密钥 SHALL 返回 401「通道未配置签名密钥」；密钥解密失败 SHALL 返回 502；签名缺失或不匹配 SHALL 返回 401。

#### Scenario: 签名正确

- **WHEN** `X-Hub-Signature-256` 与原始请求体的 HMAC-SHA256 一致
- **THEN** 验签通过并继续解析

#### Scenario: 签名错误

- **WHEN** 签名缺失、格式错误或与请求体不匹配
- **THEN** 系统返回 401，且不触发推送

### Requirement: 内置 RustFS 插件

RustFS 插件 SHALL 不做签名校验，凭据复用主流程全部提取来源：路径凭据（兼容旧地址）、`X-Webhook-Token`、`Authorization: Bearer` 与受全局 `webhook_allow_query_token` 开关控制的 `?token=`；`token_in_path=false`、`accepts_path_token=true`。插件 SHALL 不把请求体字段当作推送目标（`body_targets=false`）；SHALL 使用原始请求体 SHA-256 十六进制的前 32 位作为投递 ID，并强制防重放。成功（含 Ignored 与重复投递）响应 SHALL 为 `{"ok":true}`，不携带原因文案；失败响应 SHALL 为 `{"ok":false,"error":"..."}`。

#### Scenario: RustFS 重复投递

- **WHEN** 相同字节的请求体在防重放窗口内再次到达
- **THEN** 系统按重复投递确认，不再次推送

#### Scenario: RustFS 接收成功

- **WHEN** 凭据有效且负载解析成功
- **THEN** 系统返回 `{"ok":true}`

#### Scenario: 多种凭据来源

- **WHEN** RustFS 请求以路径 token、`X-Webhook-Token` 或 Bearer 提供有效凭据
- **THEN** 系统提取并校验该凭据后正常处理

#### Scenario: 查询凭据受全局开关控制

- **WHEN** RustFS 仅通过 `?token=` 提供凭据且 `webhook_allow_query_token=false`
- **THEN** 系统不读取查询参数并返回 401；开关开启时按凭据处理

### Requirement: 自定义插件定义必须通过校验

自定义插件 SHALL 使用 `custom-{slug}` 作为 ID，slug 必须匹配 `^[a-z0-9][a-z0-9-]{0,63}$`。名称 SHALL 为 1..128 字符，说明不超过 512 字符；投递头不超过 16 个、单名不超过 128 字符、符合 RFC token 且大小写不敏感去重，数量上限按规范化后的有效头计数；`message_rules` 必须是对象、值必须是字符串、路径必须是 `$` 或 `$.a.b` 形式且拒绝空或纯空白路径，序列化不超过 8 KiB；`body_limit` 为 1024..10485760，传 0 表示清除覆盖，省略表示使用全局值。创建与修改时的字段校验失败 SHALL 统一返回 400 与中文 `detail`；重复 slug 返回 409。

#### Scenario: 非法 slug

- **WHEN** 提交的 slug 包含大写字母、下划线、以连字符开头或超过 64 字符
- **THEN** 系统返回 400 并拒绝创建

#### Scenario: 非法 message_rules

- **WHEN** `message_rules` 不是对象、值不是字符串，或路径为空、空白、不是 `$`/`$.a.b`
- **THEN** 系统返回 400 并拒绝创建

#### Scenario: 投递头按规范化计数

- **WHEN** 提交超过 16 项但包含空项或大小写重复头，规范化后不超过 16 个有效头
- **THEN** 校验通过；规范化后仍超过 16 个有效头时返回 400

#### Scenario: 清除请求体上限覆盖

- **WHEN** 创建或修改自定义插件时提交 `body_limit=0`
- **THEN** 系统清除覆盖并回落到全局请求体上限

#### Scenario: 重复 slug

- **WHEN** 创建的自定义插件 slug 已存在
- **THEN** 系统返回 409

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

### Requirement: 自定义插件映射消息与投递 ID

自定义插件 SHALL 把 `message_rules` 为空、非对象或为空对象时的整个负载 JSON 文本作为正文，并设置消息来源类型为 `custom`；否则按 `title`、`content`、`source`、`url` 的 `$.a.b` 路径抽取，并依次拼接正文、「来源：source」与 url，消息来源类型固定为 `custom`。投递 ID SHALL 取 `delivery_headers` 中第一个非空请求头，没有时取 `X-QBot-Nonce`。

#### Scenario: 未配置 message_rules

- **WHEN** 自定义插件没有可用的 `message_rules`
- **THEN** 系统把整个负载的 JSON 文本作为消息正文，且 `source_msgtype=custom`

#### Scenario: 配置了字段映射

- **WHEN** `message_rules` 配置了 title/content/source/url
- **THEN** 系统按路径抽取字段并拼接正文，空字段跳过

#### Scenario: 无配置投递头

- **WHEN** 请求没有配置中的投递头
- **THEN** 系统使用 `X-QBot-Nonce` 作为投递 ID

### Requirement: 自定义插件生命周期

创建自定义插件 SHALL 返回 201，修改返回 200，删除返回 200 与 `{"ok":true}`。删除 SHALL 同时停用该 `hook_type` 下的通道但保留通道数据，避免同 slug 重建后旧 token 复活。创建或修改成功后 SHALL 触发热加载；热加载失败只记日志，不回滚已提交数据。自定义插件 SHALL 不能通过 `PATCH /api/admin/plugins/{id}` 启停。

#### Scenario: 删除自定义插件

- **WHEN** 管理员删除自定义插件
- **THEN** 系统删除定义与安装行，并停用该插件下的全部通道

#### Scenario: 使用内置插件接口启停自定义插件

- **WHEN** 管理员对 `custom-` 前缀插件调用内置插件启停接口
- **THEN** 系统返回 400「自定义插件请通过自定义插件接口启停」

#### Scenario: 热加载失败

- **WHEN** 数据库已提交新定义但注册表重载失败
- **THEN** 系统记录错误日志，不回滚数据库，也不使管理请求失败
