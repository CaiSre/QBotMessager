# qq-delivery Specification

<!-- 基线证据：backend/src/services/qq.rs、backend/src/services/throttle.rs、backend/src/renderer.rs、backend/src/markdown.rs、backend/src/services/push.rs、backend/src/api/webhook.rs、backend/tests/qqbot_it.rs（HEAD 7930841） -->

## Purpose

把统一消息转换为 QQ 群或用户消息，获取并缓存访问令牌，按机器人账号级频控发送，处理平台错误与重试，并记录每个目标的推送结果。

## Requirements

### Requirement: 目标模型与发送路径

系统 SHALL 支持群与用户两类 QQ 目标；两者同时存在于同一 QQ leg 时群优先。群消息 SHALL 发往 `/v2/groups/{group_openid}/messages`，用户消息 SHALL 发往 `/v2/users/{openid}/messages`。目标 SHALL 在 `trim` 后非空、字符数不超过 128，且仅包含 ASCII 字母、数字、下划线与连字符；非法目标 SHALL 在通道目标保存、绑定写入、快照/提交校验及发送前被拒绝。

#### Scenario: 群与用户同时存在

- **WHEN** 同一 QQ leg 的目标同时包含群与用户
- **THEN** 系统只发送到群路径

#### Scenario: 非法目标

- **WHEN** 通道保存快照中的目标或绑定身份包含空格、斜杠或其他非允许字符
- **THEN** 系统拒绝该 target 或拒绝绑定写入，并记录配置错误

#### Scenario: 快照只有用户目标

- **WHEN** QQ leg 只包含用户 `openid`
- **THEN** 系统逐个发送到用户消息路径

### Requirement: QQ Host 必须安全且规范

QQ API 默认地址 SHALL 为 `https://api.bot.qq.com`。自定义地址 SHALL 只允许 `https`、主机存在、默认端口 443、路径为空或 `/`、无用户信息、无查询分隔符（即使空 `?`）与无锚点（即使空 `#`）。管理端 SHALL 把通过校验的主机规范化为小写 `https://{host}`（去除 `:443` 与尾斜杠）并写回运行期设置与投递账号，且校验主机在 `QQ_ALLOWED_HOSTS` 白名单中；`account_key`、token 缓存、频控器与分片身份 SHALL 共用同一规范化主机结果。

#### Scenario: 非 HTTPS 地址

- **WHEN** 机器人或运行期设置提交 `http://api.bot.qq.com`
- **THEN** 系统拒绝该地址

#### Scenario: 非白名单主机

- **WHEN** 提交的主机不在 `QQ_ALLOWED_HOSTS`
- **THEN** 系统拒绝保存

#### Scenario: 主机规范化写回

- **WHEN** 所有者提交 `https://API.BOT.QQ.COM:443/`
- **THEN** 系统保存 `https://api.bot.qq.com`，并使同一机器人在 token 缓存、频控与分片中共享身份

#### Scenario: 空查询或锚点

- **WHEN** 提交 `https://api.bot.qq.com?` 或 `https://api.bot.qq.com#`
- **THEN** 系统拒绝保存

### Requirement: 访问令牌获取与缓存

系统 SHALL 使用 `POST {host}/app/getAppAccessToken` 与 `{appId, clientSecret}` 获取令牌。缓存键 SHALL 为 `app:{小写 host}:{trim 后 appid}#{SHA-256(app_secret) 前 16 位}`；TTL 缺失或为 0 时回退 7200 秒，最大 86400 秒，缓存时长 SHALL 为 `max(ttl-60, 1)` 秒。每个缓存键 SHALL 独立加锁并双检，避免并发重复刷新。

#### Scenario: 并发首次获取

- **WHEN** 多个任务同时需要同一账号的令牌且缓存为空
- **THEN** 只有一个任务请求 QQ，其余复用结果

#### Scenario: 平台返回 401

- **WHEN** 发送请求返回 401
- **THEN** 系统只失效本次使用的令牌并重试一次

#### Scenario: 管理员轮换密钥

- **WHEN** 机器人 AppID、域名或 AppSecret 被修改
- **THEN** 系统清空该账号相关的令牌缓存

### Requirement: 发送与可重试错误

系统 SHALL 以 `Authorization: QQBot {token}` 发送 JSON 消息。HTTP 200 SHALL 视为成功；平台去重码 `40054005` SHALL 视为成功。5xx 与超频码 `40034100` SHALL 可重试，总尝试次数默认 3；其他 4xx SHALL 不可重试；网络错误 SHALL 按指数退避重试。

#### Scenario: 平台去重

- **WHEN** QQ 返回 `40054005`
- **THEN** 系统按成功处理

#### Scenario: 超频

- **WHEN** QQ 返回 `40034100`
- **THEN** 系统按可重试错误处理

#### Scenario: 参数错误

- **WHEN** QQ 返回其他 4xx
- **THEN** 系统不重试，直接记录失败

### Requirement: 重试延迟

系统 SHALL 优先使用 `Retry-After` 的秒数并限制在 0..30 秒；没有该头时使用从 0.5 秒到 8 秒的指数退避；超频错误 SHALL 至少等待 2 秒。

#### Scenario: 带 Retry-After

- **WHEN** 响应包含 `Retry-After: 10`
- **THEN** 系统等待 10 秒后重试

#### Scenario: 超频无 Retry-After

- **WHEN** 超频错误没有 `Retry-After`
- **THEN** 系统至少等待 2 秒

### Requirement: 平台错误码与错误信息提取

系统 SHALL 按 `code`、`err_code`、`errcode` 的顺序提取非空错误码，均不存在时使用 `http_{status}`；按 `message`、`msg`、`errmsg` 的顺序提取错误信息，均不存在时使用 `HTTP {status}`。响应为 JSON 对象时原样保留，其他 JSON 包到 `data`，非 JSON 保留前 500 字符到 `raw`。

#### Scenario: 使用 errcode

- **WHEN** 响应只有 `errcode` 字段
- **THEN** 系统把该值作为错误码

#### Scenario: 非 JSON 响应

- **WHEN** 平台返回纯文本错误
- **THEN** 系统保留前 500 字符作为 `raw`

### Requirement: 机器人账号级频控

系统 SHALL 按 QQ 投递账号的 `app:{规范化 host}:{appid}` 独立限流，同时执行 1 秒 QPS 滑动窗口、60 秒 QPM 滑动窗口与最小发送间隔。默认 QPS 5、QPM 30、最小间隔 0.21 秒；QPS/QPM 最小 1，最小间隔非负。每次实际请求（含发送、重试与生成绑定分享链接）前 SHALL 在获取令牌之后申请许可；更新参数 SHALL 保留已有窗口，避免瞬时放行双倍配额。

#### Scenario: QPS 达到上限

- **WHEN** 同一 QQ 投递账号在 1 秒内达到 QPS 上限
- **THEN** 下一次发送等待窗口释放

#### Scenario: 更新频控参数

- **WHEN** 所有者修改 QPS/QPM/最小间隔
- **THEN** 新参数立即生效，但已记录的窗口继续参与限制

#### Scenario: 两个账号互不影响

- **WHEN** 两个 QQ 投递账号同时发送
- **THEN** 它们使用各自的限流窗口

#### Scenario: 分享链接请求也受限流

- **WHEN** 同一 QQ 账号在频控窗口内频繁生成绑定分享链接
- **THEN** 生成链接请求与普通发消息共享账号级 limiter 并在许可前等待

### Requirement: 消息体与长度预算

纯文本消息 SHALL 使用 `msg_type=0` 与 `content`；Markdown 消息 SHALL 使用 `msg_type=2` 与 `markdown.content`，且 `content` 必须为空串。请求体 SHALL 固定包含 `msg_id=""` 与 `msg_seq=1`。默认长度上限为 Markdown 4000 字符、纯文本 2000 字符；标题计入整体长度预算。

#### Scenario: Markdown 消息

- **WHEN** 消息格式为 Markdown
- **THEN** 请求体使用 `msg_type=2`，`markdown.content` 为清洗后的正文，`content` 为空串

#### Scenario: Markdown 清洗后为空

- **WHEN** Markdown 清洗后没有内容
- **THEN** 系统回退为纯文本发送

#### Scenario: 纯文本为空

- **WHEN** 纯文本清洗后没有内容
- **THEN** 系统发送「（消息内容为空）」

### Requirement: Markdown 与纯文本清洗

系统 SHALL 归一 CRLF、剥离 HTML 与 QQ 提及、把图片转为「（图片）」或「（图片：alt）」、把不安全链接降级为标签文本、把表格降级为 `- **列**：值`、移除控制字符、把 3 个以上连续换行压成 2 个并 `trim`。超过长度上限时 SHALL 截断并追加 `\n…（内容过长已截断）`，后缀计入上限；上限不大于后缀长度时只硬截断。

#### Scenario: 不安全链接

- **WHEN** Markdown 链接目标不是安全协议
- **THEN** 系统只保留链接文字

#### Scenario: 超长内容

- **WHEN** 清洗后内容超过长度上限
- **THEN** 系统截断并追加固定后缀，后缀计入上限

### Requirement: 生成绑定分享链接

系统 SHALL 使用 `POST /v2/generate_url_link` 与 `{callback_data}` 生成绑定链接；返回的 `data.url` SHALL 为 `https` 且域名为 `qq.com` 或其子域。每次实际请求前 SHALL 在获取有效令牌之后申请该账号级 limiter 许可（含 401 刷新令牌后的重试）；401 SHALL 刷新令牌后重试一次；非 200 SHALL 返回平台错误。

#### Scenario: 返回非 QQ 域名

- **WHEN** 平台返回的链接域名不是 `qq.com` 或其子域
- **THEN** 系统拒绝该链接

#### Scenario: 生成链接时令牌过期

- **WHEN** 生成链接返回 401
- **THEN** 系统刷新令牌并重试一次

#### Scenario: 生成链接受账号频控

- **WHEN** 同一 QQ 账号连续生成绑定分享链接
- **THEN** 每次请求前按账号 limiter 等待许可，不绕过 QPS/QPM/最小间隔

### Requirement: QQ 目标来源与模式约束

QQ leg 的目标 SHALL 完全来自 delivery 创建时的通道快照，不得读取请求体目标或机器人默认目标。QQ 群 target SHALL 只允许出现在 `single` 通道；`failover` 通道中的 QQ 群 SHALL 在保存时被拒绝。系统 SHALL NOT 接受新的 `parallel` 配置。

#### Scenario: 单通道 QQ 群

- **WHEN** `single` 通道配置 QQ 群目标
- **THEN** 系统按现有群消息路径发送

#### Scenario: 主备 QQ 群

- **WHEN** 用户尝试把 QQ 群加入 `failover` 通道
- **THEN** 系统拒绝保存

#### Scenario: 并行 QQ 群

- **WHEN** 用户尝试在新通道或通道更新中使用 `parallel` 的 QQ 目标
- **THEN** 系统拒绝保存，不创建并行 QQ leg

### Requirement: QQ leg 结果映射

QQ provider 返回成功或平台去重码时，系统 SHALL 把对应 target 标记为 `delivered`；不可重试错误标记为 `failed`；可重试错误 SHALL 保留在该 leg 中等待重试。不同 target 的结果 SHALL 独立记录，不得因一个 target 成功而掩盖另一个 target 的失败。

#### Scenario: 部分 target 成功

- **WHEN** QQ leg 中一个 target 成功、另一个 target 返回不可重试错误
- **THEN** 系统分别记录 `delivered` 与 `failed`

#### Scenario: 平台去重码

- **WHEN** QQ 返回 `40054005`
- **THEN** 系统把该 target 标记为 `delivered`

#### Scenario: 可重试错误

- **WHEN** QQ 返回 5xx 或 `40034100`
- **THEN** 系统保留未完成 target 并按现有退避策略重试

### Requirement: QQ 上下文过期转投提醒格式

被微信 `context_expired` 主备转投规则命中的 QQ target，系统 SHALL 在每条消息中按 `msg_type` 追加一次提醒，不改变消息类型。纯文本与 Markdown SHALL 使用不同格式，并遵守对应 2000/4000 字符上限；重试 SHALL 从原正文重新构造 payload，避免重复叠加。

#### Scenario: Markdown 追加引用加粗提醒

- **WHEN** 命中的 QQ 转投消息为 Markdown（`msg_type=2`）
- **THEN** 系统在 Markdown 末尾追加 `\n\n> **微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。**`，且 `content` 保持空串

#### Scenario: 纯文本追加星号提醒

- **WHEN** 命中的 QQ 转投消息为纯文本（`msg_type=0`）
- **THEN** 系统在正文末尾追加 `\n\n*微信推送上下文已过期，本条消息已改由 QQ 送达；请回复微信机器人以恢复微信推送。`

#### Scenario: 按 target 追加

- **WHEN** 同一 QQ leg 中只有部分 target 命中微信上下文过期转投规则
- **THEN** 只有命中的 target 追加提醒，其他 target 保持原 payload

#### Scenario: 遵守长度预算

- **WHEN** 原正文与提醒合计超过 QQ 对应消息类型的长度上限
- **THEN** 系统先截断原正文并保留完整提醒，使最终正文不超过 2000 或 4000 字符

#### Scenario: 重试幂等

- **WHEN** 命中的 QQ target 因可重试错误重发
- **THEN** 系统从原始逻辑正文重新构造 payload，最终提醒只出现一次

### Requirement: 投递结果字段

每个 QQ target 完成后 SHALL 更新 `delivery_leg_targets`，记录状态、错误码、错误信息、耗时、provider 请求标识、发送时间、完成时间与尝试次数；所属 owner、投递账号、通道、hook_type、push_source、来源消息类型与去标识化 target 由 delivery、leg 与 target 行关联保留，不另写兼容日志。状态至少 SHALL 区分 `delivered` 与 `failed`；上下文失效时对应外键 SHALL 置空。

#### Scenario: 成功结果

- **WHEN** QQ target 发送成功
- **THEN** target 状态为 `delivered`，错误字段为空

#### Scenario: 上下文失效

- **WHEN** 投递账号或通道已不存在
- **THEN** 对应外键置空，记录阻断错误码并保留 delivery 关联
