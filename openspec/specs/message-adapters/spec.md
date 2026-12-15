# message-adapters Specification

<!-- 基线证据：backend/src/adapters/*.rs、backend/src/adapters/base.rs、backend/tests/webhook_it.rs（HEAD 7930841） -->

## Purpose

把各平台 Webhook 负载解析为统一的 `UnifiedMessage`，并区分「负载非法」与「合法但不订阅」两种解析结果，供渲染与推送链路复用。

## Requirements

### Requirement: 统一消息模型与错误分类

所有适配器 SHALL 输出包含 `fmt`、`title`、`body`、`mentions`、`attachments`、`source_msgtype` 的统一消息。解析错误 SHALL 分为 `Payload`（负载非法，Webhook 返回 400）与 `Ignored`（合法但不订阅，Webhook 返回 200 确认）。

#### Scenario: 负载非法

- **WHEN** 适配器无法识别负载结构或必填字段缺失
- **THEN** 返回 `Payload` 错误，Webhook 端点响应 400

#### Scenario: 合法但不订阅

- **WHEN** 负载合法但事件类型不在推送范围
- **THEN** 返回 `Ignored` 与原因，Webhook 端点按 200 确认

### Requirement: 通用字段转换规则

适配器 SHALL 把字符串字段原样保留、`null` 转为空串、其他 JSON 值转为 JSON 字面量；布尔判断 SHALL 把 `null`、`false`、`0`、空串、空数组与空对象视为假。

#### Scenario: 数字字段转文本

- **WHEN** 负载字段是数字或布尔值
- **THEN** 适配器使用其 JSON 字面量作为文本

#### Scenario: 空值判断

- **WHEN** 字段为 `null`、`false`、`0`、空串、空数组或空对象
- **THEN** 适配器按假值处理

### Requirement: 钉钉消息解析

钉钉适配器 SHALL 要求负载为对象，消息类型取 `msgtype`，缺失时回退 `type`。SHALL 支持 `text`、`markdown`、`link`、`actionCard`、`feedCard`；`at.isAtAll` 转为「所有人」，`atUserIds` 与 `atMobiles` 按顺序追加，并在正文末尾以空格分隔追加 `@名字`。

#### Scenario: 文本消息提及

- **WHEN** 钉钉文本消息带 `at.isAtAll` 与 `atUserIds`
- **THEN** 输出正文包含原文与末尾的 `@所有人 @用户`，提及列表保持配置顺序

#### Scenario: 链接消息

- **WHEN** 钉钉消息类型为 `link`
- **THEN** 正文包含链接文本与 `[查看详情](messageUrl)`，`picUrl` 生成图片附件

#### Scenario: 未知类型

- **WHEN** 钉钉消息类型不受支持
- **THEN** 返回包含该类型的中文 `Payload` 错误

### Requirement: 企业微信消息解析

企业微信适配器 SHALL 要求负载为对象，消息类型取 `msgtype`，缺失时回退 `type`。文本消息 SHALL 移除 `<@all>`/`<@userid>` 并收集去重后的提及，同时读取 `mentioned_list` 与 `mentioned_mobile_list`；`markdown` SHALL 先剥离 `<font>` 标签；`markdown_v2` SHALL 把表格降级为列表；`news`、`image`、`file`、`voice`、`template_card` SHALL 生成对应正文或附件。

#### Scenario: 文本提及去重

- **WHEN** 正文与 `mentioned_list` 同时包含同一用户
- **THEN** 输出提及列表只保留一次

#### Scenario: Markdown 表格

- **WHEN** 企业微信 `markdown_v2` 消息包含表格
- **THEN** 表格被降级为列表文本

#### Scenario: 媒体消息

- **WHEN** 企业微信消息为 `image`、`file` 或 `voice`
- **THEN** 正文使用 `[图片]`、`[文件]` 或 `[语音]` 占位，并生成带 `media_id` 的附件

### Requirement: 飞书消息解析

飞书适配器 SHALL 要求负载为对象，消息类型取 `msg_type`，缺失时回退 `msgtype`。文本消息 SHALL 把 `<at user_id="x">名字</at>` 替换为 `@名字` 并收集提及；`post` SHALL 按 `zh_cn`、`en_us`、第一个非空 locale 的顺序选择内容；SHALL 支持 `image`、`file`、`share_chat` 与 `interactive` 卡片。

#### Scenario: 飞书文本提及

- **WHEN** 文本包含 `<at user_id="u1">张三</at>`
- **THEN** 正文替换为 `@张三`，提及列表包含「张三」

#### Scenario: 飞书富文本多语言

- **WHEN** `post` 同时包含 `zh_cn` 与 `en_us`
- **THEN** 适配器优先使用 `zh_cn`

#### Scenario: 交互卡片

- **WHEN** 飞书 `interactive` 消息同时包含顶层 `card` 与 `content.card`
- **THEN** 适配器优先解析顶层 `card`，未知元素标签忽略

### Requirement: RustFS 事件解析

RustFS 适配器 SHALL 要求 S3 兼容信封中包含非空 `Records` 数组，并解析第一条记录。事件名 SHALL 优先取记录内 `eventName`，回退外层 `EventName`；对象键 SHALL 优先取外层 `Key` 并去掉 `{bucket}/` 前缀，否则读取 `s3.object.key`，只解码 `%XX` 而保留裸 `+` 字面量。

#### Scenario: 外层对象键

- **WHEN** 记录同时包含外层 `Key` 与 `s3.object.key`
- **THEN** 适配器使用外层 `Key` 并去掉桶名前缀

#### Scenario: 百分号编码

- **WHEN** 对象键包含 `%20` 与 `+`
- **THEN** `%20` 解码为空格，`+` 保持字面量

#### Scenario: 多记录

- **WHEN** `Records` 包含多条记录
- **THEN** 适配器只解析第一条，并在正文追加「另有 N 条事件」

### Requirement: RustFS 输出格式

RustFS 消息 SHALL 按字段存在性输出事件、对象、大小、ETag、版本、内容类型、操作方与时间；有 bucket 时标题为 `{bucket} · {action}`，否则为 `RustFS · {action}`。事件动作 SHALL 先查精确映射，再查前缀映射，未收录时保留原始事件名。

#### Scenario: 上传事件

- **WHEN** 事件名为 `s3:ObjectCreated:Put`
- **THEN** 标题使用映射后的上传动作与 bucket 名称

#### Scenario: 未知事件

- **WHEN** 事件名未被映射表覆盖
- **THEN** 标题保留原始事件名

### Requirement: GitHub 事件来源与专用解析

GitHub 适配器 SHALL 从 `X-GitHub-Event` 读取事件名并去空白、转小写；缺失时返回「缺少 X-GitHub-Event 请求头」。SHALL 为 `ping`、`push`、`pull_request`、`issues`、`release`、`workflow_job`、`workflow_run` 提供专用格式，其余事件走通用格式，且所有输出均为 Markdown。

#### Scenario: 缺少事件头

- **WHEN** 请求没有 `X-GitHub-Event`
- **THEN** 适配器返回 `Payload` 错误

#### Scenario: 未知事件类型

- **WHEN** 事件名不在专用列表中
- **THEN** 适配器使用通用格式生成消息，而不是忽略

### Requirement: GitHub 专用事件格式

`ping` SHALL 输出接入成功文案；`push` SHALL 最多列出 5 条提交（短 SHA 7 位、提交信息首行、作者），超出追加剩余数量，并在有 `compare` 时附对比链接；`pull_request` SHALL 在 `closed + merged` 时显示「合并」并优先使用 `merged_by.login`；`issues` 与 `release` SHALL 使用动作映射表；`release` notes SHALL 截断到 500 字符；`workflow_run` SHALL 只推送 `completed`，其他动作返回 `Ignored`。

#### Scenario: Push 提交过多

- **WHEN** `push` 事件包含超过 5 条提交
- **THEN** 正文只列前 5 条，并追加剩余数量与对比链接

#### Scenario: PR 合并

- **WHEN** `pull_request` 事件动作是 `closed` 且 `merged=true`
- **THEN** 消息显示「合并」，操作者优先取 `merged_by.login`

#### Scenario: 未完成的 Workflow Run

- **WHEN** `workflow_run` 事件动作不是 `completed`
- **THEN** 适配器返回 `Ignored`，Webhook 按 200 确认

### Requirement: GitHub 通用事件格式

通用格式 SHALL 把已知事件名与动作映射为中文，未知值保留原值或按「更新」处理；SHALL 按候选字段抽取主体，仅接受 `http`/`https` 链接，无链接时回退仓库链接。

#### Scenario: 未知动作

- **WHEN** 通用事件的动作不在映射表中
- **THEN** 消息保留原动作或使用「更新」

#### Scenario: 非 HTTP 链接

- **WHEN** 主体字段中的 URL 不是 `http` 或 `https`
- **THEN** 适配器不使用该链接
