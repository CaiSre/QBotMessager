# qq-push-delivery Specification

## Purpose

定义 QQ access token、账号级频控、退避重试、逐目标推送审计与扫码绑定 openid 的行为。

## Requirements

### Requirement: Token 缓存
账号键 MUST 为 `app:<host>:<appid>`，host 去尾斜杠并转小写；token 缓存键 MUST 再追加 AppSecret SHA-256 前 16 位。有效期 MUST 取 `expires_in`，缺失或非法按 7200 秒、封顶 86400 秒，并提前 60 秒失效。并发冷启动 MUST 使用双检锁。

证据：`backend/src/services/qq.rs:205-350,413-529`。

#### Scenario: 缓存命中
- **WHEN** 缓存未过期
- **THEN** 不调用 token 接口

#### Scenario: 401 刷新
- **WHEN** 发消息返回 401
- **THEN** 清除当前 token、重新获取并重试一次

### Requirement: 账号级频控
QQ 发送 MUST 按账号键执行滑动窗口 QPS、QPM 与最小发送间隔频控，默认 MUST 为 5 QPS、30 QPM、0.21 秒；许可获取 MUST 阻塞直到三个维度同时满足。token 获取 MUST 在频控许可之前完成。

证据：`backend/src/services/throttle.rs:34-63`、`backend/src/services/runtime_settings.rs:542`。

#### Scenario: 超过 QPS
- **WHEN** 同一账号超过 QPS
- **THEN** 下一次发送等待窗口滑出，而不是失败

#### Scenario: 账号隔离
- **WHEN** 不同账号发送
- **THEN** 各自维护独立的频控窗口

### Requirement: 重试与退避
QQ 发送默认 MUST 最多 3 次尝试（含首次）。网络错误、HTTP 5xx 与错误码 `40034100` MUST 可重试；`40054005` MUST 按成功处理。退避 MUST 从 0.5 秒开始翻倍、最大 8 秒；`Retry-After` MUST 限制在 0 到 30 秒；超频退避 MUST 不少于 2 秒。

证据：`backend/src/services/qq.rs:32-436,559-564`、`backend/src/services/http.rs:11`。

#### Scenario: 5xx 重试
- **WHEN** QQ 返回 5xx
- **THEN** 按退避重试，最多 3 次尝试

#### Scenario: 成功码
- **WHEN** QQ 返回 40054005
- **THEN** 直接按成功处理

#### Scenario: 超频
- **WHEN** QQ 返回超频错误
- **THEN** 至少等待 2 秒后重试

### Requirement: 多目标与部分失败
推送 MUST 按目标顺序串行发送，每个目标 MUST 独立记录成功或失败并写一条 `push_logs`。部分失败 MUST NOT 回滚已成功目标。同步路径全部失败 MUST 返回 502，部分失败 MUST 返回 502「部分目标推送失败」。

证据：`backend/src/services/push.rs:232-458`、`backend/src/api/webhook.rs:399`。

#### Scenario: 部分失败
- **WHEN** 目标 A 成功、目标 B 失败
- **THEN** 产生两条日志，整体返回 502

#### Scenario: 全部成功
- **WHEN** 所有目标发送成功
- **THEN** 返回插件正常响应

### Requirement: Worker 重试与目标守卫
Worker 路径 MUST 在任一目标存在可重试失败时整体重排；重试 MUST 沿用同一 request_id，并 MUST 通过 `sent_guards` 跳过已成功目标。任务入队超过 900 秒 MUST 直接丢弃并写 `failed/expired` 日志。

证据：`backend/src/services/push.rs:223-251,376-430`、`backend/src/worker.rs:352`。

#### Scenario: 只重试失败目标
- **WHEN** 目标 A 成功、目标 B 可重试失败
- **THEN** 重排任务并跳过 A，只重试 B

#### Scenario: 任务过期
- **WHEN** 任务入队超过 900 秒
- **THEN** 不发送并记录 `failed/expired`

### Requirement: push_logs 字段
每条目标日志 MUST 包含 owner、通道、机器人、钩子类型、推送来源、来源消息类型、目标、QQ 消息类型、内容预览、内容长度、状态、错误码、错误信息、耗时、请求 ID 与时间。目标格式 MUST 为 `group:<id>` 或 `user:<id>`；状态 MUST 仅为 success 或 failed。

证据：`backend/src/services/push.rs:245-450`、`backend/src/db/queries.rs:1821`。

#### Scenario: 成功日志
- **WHEN** 发送成功
- **THEN** 状态为 success，错误码为空

#### Scenario: 失败日志
- **WHEN** QQ 返回业务错误
- **THEN** 状态为 failed 并记录平台错误码

### Requirement: 扫码绑定码
管理台 MUST 生成 8 位一次性绑定码，有效期 MUST 为 600 秒，字符集 MUST 排除 0、O、1、I 等易混淆字符；绑定码 MUST 唯一且只对生成它的机器人有效。

证据：`backend/src/services/qq_bind.rs:20-25,122`。

#### Scenario: 生成绑定码
- **WHEN** 请求绑定
- **THEN** 返回 8 位码与过期时间

#### Scenario: 绑定码过期
- **WHEN** 超过 600 秒
- **THEN** 绑定码失效

### Requirement: 绑定回调
绑定回调 MUST 使用 Ed25519 验签，签名体 MUST 为 `timestamp + body`。MUST 支持 `FRIEND_ADD` 的 scene_param 与 `C2C_MESSAGE_CREATE` 单聊正文中的绑定码。绑定成功 MUST 将 openid 追加到默认用户列表，保持顺序、去重、最多 50 个，且 MUST NOT 修改默认群。

证据：`backend/src/services/qq_bind.rs:122-250`、`backend/src/api/qqbot.rs:52-95`。

#### Scenario: 扫码绑定
- **WHEN** FRIEND_ADD 携带有效 scene_param
- **THEN** 追加 openid 并将会话标记为 bound

#### Scenario: 单聊绑定
- **WHEN** 用户发送「绑定 ABCDEFGH」
- **THEN** 完成绑定

#### Scenario: 重复事件
- **WHEN** 同一绑定事件重复投递
- **THEN** 默认列表不重复写入

#### Scenario: 达到上限
- **WHEN** 默认用户列表已有 50 个
- **THEN** 不写入新 openid 并记录上限告警
