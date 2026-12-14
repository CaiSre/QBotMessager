# webhook-ingress Specification

## Purpose

定义统一 Webhook 入站流程、内置平台插件、通道凭据生命周期、投递去重策略、队列降级与错误响应契约。

## Requirements

### Requirement: 插件契约与注册表
每个入站插件 MUST 声明元数据、请求体上限、验签、负载解析、投递 ID、重放策略、响应体、Webhook URL、路径凭据兼容与通道钩子。注册表 MUST 先内置后自定义，按 ID 查找，自定义整体热替换，并 MUST 拒绝与内置同 ID 的自定义项。

证据：`backend/src/plugins/mod.rs:113-375`。

#### Scenario: 内置注册顺序
- **WHEN** 注册表初始化
- **THEN** 内置顺序为 dingtalk、wecom、feishu、github、rustfs

#### Scenario: ID 冲突
- **WHEN** 自定义插件 ID 与内置冲突
- **THEN** 保留内置并忽略该自定义项

### Requirement: 统一入站流程
Webhook MUST 按以下顺序执行：查插件、校验路径凭据形态、检查插件启用、提取 token 查通道、限制读体、验签、解析 JSON、投递去重、查机器人、适配消息、解析目标、入队或同步降级。鉴权 MUST 先于读体；GitHub 因需原始请求体，验签 MUST 在读体之后。

证据：`backend/src/api/webhook.rs:91-265`。

#### Scenario: 未知插件
- **WHEN** plugin_id 不在注册表
- **THEN** 返回 404「未知插件」

#### Scenario: 插件停用
- **WHEN** 插件已停用
- **THEN** 返回插件形状的 404「插件未启用」

#### Scenario: 通道凭据无效
- **WHEN** token 缺失，或 token 对应通道已停用
- **THEN** 返回 401

### Requirement: 凭据提取与存储
通道 token MUST 在创建或轮换时生成并只返回一次，库内 MUST 只存 SHA-256 小写十六进制。提取优先级 MUST 为路径 token、`X-Webhook-Token`、`Authorization: Bearer`、开启时的 `?token=`。不接受路径凭据的插件收到路径 token MUST 返回 404。

证据：`backend/src/api/webhook.rs:457-493`、`backend/src/api/admin.rs:1166-1364`。

#### Scenario: 多位置凭据
- **WHEN** 多个位置同时提供 token
- **THEN** 按优先级取第一个

#### Scenario: 轮换
- **WHEN** 轮换通道 token
- **THEN** 旧 token 立即失效，新 token 只展示一次

### Requirement: 钉钉、企业微信与飞书插件
三者 MUST 仅校验通道 token，使用全局请求体上限（默认 65536），队列满策略 MUST 为拒绝 503。钉钉 MUST 支持 text、markdown、link、actionCard、feedCard；企业微信 MUST 支持 text、markdown、markdown_v2、news、image、file、voice、template_card；飞书 MUST 支持 text、post、image、file、share_chat、interactive。

证据：`backend/src/plugins/dingtalk.rs:14-45`、`backend/src/plugins/wecom.rs:14-45`、`backend/src/plugins/feishu.rs:12-53`。

#### Scenario: 成功响应
- **WHEN** 消息被接受
- **THEN** 钉钉与企业微信返回 errcode/errmsg，飞书返回 code/msg

#### Scenario: 未知消息类型
- **WHEN** 缺少消息类型或类型不受支持
- **THEN** 返回 400 且不请求 QQ

### Requirement: GitHub 插件
GitHub MUST 使用 `POST /webhook/github/{token}`，校验 `X-Hub-Signature-256` 对原始请求体做 HMAC-SHA256，密钥从通道密文解密。请求体默认上限 MUST 为 2 MiB，队列满策略 MUST 为同步回退。缺少投递头 MUST 返回 400。

证据：`backend/src/plugins/github.rs:30-150`、`backend/src/adapters/github.rs:233-527`。

#### Scenario: 验签失败
- **WHEN** 签名缺失或不匹配
- **THEN** 返回 401

#### Scenario: 事件过滤
- **WHEN** `workflow_run` 不是 completed
- **THEN** 返回 200 并忽略

#### Scenario: 成功响应
- **WHEN** GitHub 事件处理成功
- **THEN** 返回 `{"ok":true}`

### Requirement: RustFS 插件
RustFS MUST 使用 `POST /webhook/rustfs`，token 通过通用提取顺序获得，实际使用 `Authorization: Bearer`，且不做签名校验。投递 ID MUST 为请求体 SHA-256 十六进制前 32 位；缺少 Records MUST 返回 400。目标 MUST 只使用机器人默认值。

证据：`backend/src/plugins/rustfs.rs:21-69`、`backend/src/adapters/rustfs.rs:64-100`。

#### Scenario: 事件转换
- **WHEN** Records 非空
- **THEN** 取首条记录转换为 Markdown

#### Scenario: 同字节重投
- **WHEN** 相同请求体再次到达
- **THEN** 按相同投递 ID 去重

### Requirement: 投递去重
重放保护 MUST 以 `(channel_id, delivery_id)` 为键、窗口 3600 秒、进程内最多 4096 条；MUST 只在处理成功、事件忽略或重复确认后记录，处理失败 MUST NOT 占位。窗口内重复投递 MUST 返回 200「重复投递，已忽略」。

证据：`backend/src/api/webhook.rs:202-224,300-417`。

#### Scenario: 窗口内重复
- **WHEN** 同一通道与投递 ID 在窗口内再次到达
- **THEN** 返回 200 且不再发送

#### Scenario: 失败后重投
- **WHEN** 首次处理失败
- **THEN** 不记录投递 ID，提供方重投可再次处理

### Requirement: 队列满与不可用语义
`Reject503` 插件在队列满或按用户满时 MUST 返回 503。`SyncFallback` 插件仅在 `APP_MODE=all` 下 MUST 同步发送；拆分模式 MUST 返回 503。同步发送全部失败 MUST 返回 502，部分失败 MUST 返回 502「部分目标推送失败」。

证据：`backend/src/api/webhook.rs:302-417`、`backend/src/plugins/github.rs:47`。

#### Scenario: 拒绝入队
- **WHEN** 队列已满且插件策略为 Reject503
- **THEN** 返回 503

#### Scenario: 同步回退
- **WHEN** all 模式队列满或不可用且插件策略为 SyncFallback
- **THEN** 改为同步发送

#### Scenario: 拆分模式
- **WHEN** `web` 或 `worker` 模式队列不可用
- **THEN** 返回 503，不做同步回退

### Requirement: 错误响应矩阵
所有错误 MUST 使用当前插件声明的响应形状，内部错误 MUST 使用固定文案且不泄露数据库细节。未知插件因无法确定形状 MAY 使用通用 `{errcode,errmsg}`。

证据：`backend/src/api/webhook.rs:81-177,226-265`。

#### Scenario: 读体错误
- **WHEN** 请求体超过上限
- **THEN** 返回 413；非法 JSON 返回 400

#### Scenario: 目标缺失
- **WHEN** 请求体无目标且机器人没有默认目标
- **THEN** 返回 400

#### Scenario: 机器人不可用
- **WHEN** 机器人不存在、停用或归属不匹配
- **THEN** 返回 502
