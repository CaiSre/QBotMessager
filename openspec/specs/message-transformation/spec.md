# message-transformation Specification

## Purpose

将各平台入站消息归一为统一模型，并渲染为 QQ 文本或 Markdown，包含清洗、长度限制与目标解析。

## Requirements

### Requirement: 统一消息模型
适配器 MUST 输出 `UnifiedMessage`，包含格式、标题、正文、提及、附件、来源消息类型与元数据；格式 MUST 仅为 text 或 markdown。平台适配器 MUST 对未知消息类型返回负载错误，GitHub 与 RustFS 的未知事件除外。

证据：`backend/src/renderer.rs:45-55`、`backend/src/adapters/mod.rs`。

#### Scenario: 格式约束
- **WHEN** 任一平台消息完成转换
- **THEN** 输出格式只能是 text 或 markdown

#### Scenario: 未知类型
- **WHEN** 钉钉、企业微信或飞书收到未知消息类型
- **THEN** 返回 400 且不请求 QQ

### Requirement: 钉钉与企业微信适配
钉钉 MUST 将 text 转为文本，将 markdown、link、actionCard、feedCard 转为 Markdown。企业微信 MUST 将 text 转为文本，将 image、file、voice 转为文本占位符，将 markdown、markdown_v2、news、template_card 转为 Markdown。

证据：`backend/src/adapters/dingtalk.rs:25-49`、`backend/src/adapters/wecom.rs:28-56`。

#### Scenario: 钉钉 Markdown
- **WHEN** 钉钉收到 markdown 消息
- **THEN** 生成 markdown 格式并保留标题与正文

#### Scenario: 企业微信媒体
- **WHEN** 企业微信收到 image 消息
- **THEN** 正文为图片占位符

### Requirement: 飞书与 RustFS 适配
飞书 MUST 将 text、image、file、share_chat 转为文本，将 post、interactive 转为 Markdown。RustFS MUST 取 Records 首条记录并统一转为 Markdown，未知事件 MUST NOT 报错且保留原始事件名。

证据：`backend/src/adapters/feishu.rs:28-54`、`backend/src/adapters/rustfs.rs:64-153`。

#### Scenario: 飞书富文本
- **WHEN** 飞书收到 post 消息
- **THEN** 生成 Markdown

#### Scenario: RustFS 未知事件
- **WHEN** 收到未专门处理的桶事件
- **THEN** 仍生成 Markdown 并保留事件名

### Requirement: GitHub 适配
GitHub MUST 为 ping、push、pull_request、issues、release、workflow_job 使用专门格式，`workflow_run` MUST 仅在 completed 时推送，其余事件 MUST 使用通用 Markdown。缺少 `X-GitHub-Event` MUST 返回错误。

证据：`backend/src/adapters/github.rs:233-527`。

#### Scenario: 专用格式
- **WHEN** 收到 release 事件
- **THEN** 生成 release 专用 Markdown

#### Scenario: 忽略未完成
- **WHEN** workflow_run 不是 completed
- **THEN** 返回 200 并忽略

### Requirement: 目标解析优先级
目标 MUST 按请求体 `group_openid`、请求体 `openid`、机器人默认群、机器人默认用户列表的顺序解析；请求体目标有效时 MUST NOT 使用默认目标。目标 MUST 仅允许 ASCII 字母、数字、下划线与连字符，长度 MUST 不超过 128；非法目标 MUST 返回空目标且不回退。

证据：`backend/src/api/webhook.rs:499-535`、`backend/src/services/qq.rs:40`。

#### Scenario: 群目标优先
- **WHEN** 请求体同时带 openid 与 group_openid
- **THEN** 只推送到群目标

#### Scenario: 默认群
- **WHEN** 请求体无目标且机器人已配置默认群
- **THEN** 使用默认群并忽略默认用户列表

#### Scenario: 非法目标
- **WHEN** 目标包含 `/`、`?` 或 `..`
- **THEN** 返回 400 且不请求 QQ

#### Scenario: 目标全部缺失
- **WHEN** 无请求体目标、无默认群且默认用户列表为空
- **THEN** 返回 400

### Requirement: QQ 消息渲染
渲染器 MUST 输出互斥的两种请求体：Markdown 为 `msg_type=2`、`markdown.content` 为正文且 `content` 为空串；文本为 `msg_type=0` 且只带 `content`。两者 MUST 都带 `msg_id=""` 与 `msg_seq=1`。Markdown 标题 MUST 压成单行并转义。

证据：`backend/src/renderer.rs:19-124`。

#### Scenario: Markdown 请求体
- **WHEN** 格式为 markdown
- **THEN** 输出 `msg_type=2` 且 `content` 为空串

#### Scenario: 文本请求体
- **WHEN** 格式为 text
- **THEN** 输出 `msg_type=0` 且不包含 markdown 字段

### Requirement: 消息清洗
清洗 MUST 统一换行、剥离 HTML 标签与 QQ 提及标记、移除控制字符、压缩三行以上空行并去除首尾空白。Markdown 额外 MUST 将图片降级为文本占位、仅保留 http 与 https 链接、将表格降级为列表。

证据：`backend/src/markdown.rs:16-347`。

#### Scenario: 危险链接
- **WHEN** Markdown 链接为 `javascript:` 或 `data:`
- **THEN** 只保留链接标签文本

#### Scenario: 表格
- **WHEN** 正文包含表格
- **THEN** 转为「- **列**：值」列表

### Requirement: 长度限制与截断
Markdown 默认上限 MUST 为 4000 字符，文本默认上限 MUST 为 2000 字符，运行设置范围 MUST 为 1 到 100000；标题与正文 MUST 共享预算。清洗扫描 MUST 先限制在 20000 字符。超长内容 MUST 截断并尽量追加「…（内容过长已截断）」。

证据：`backend/src/renderer.rs:24-28,164-218`、`backend/src/services/runtime_settings.rs:581-594`。

#### Scenario: 超长截断
- **WHEN** 正文超过目标上限
- **THEN** 输出不超过上限并带截断后缀

#### Scenario: 扫描硬上限
- **WHEN** 运行期上限配置大于 20000
- **THEN** 正文仍先按 20000 字符扫描和限制

#### Scenario: 空消息
- **WHEN** 清洗后正文仍为空
- **THEN** 输出「（消息内容为空）」
