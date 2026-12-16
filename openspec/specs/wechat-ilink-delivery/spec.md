# wechat-ilink-delivery Specification

## Purpose

定义微信 iLink 机器人登录、接收人绑定、入站消息轮询、主动发送及 `context_token` 生命周期管理，使微信投递在无法冷启动主动推送时仍具有可解释、可恢复的行为。

## Requirements

### Requirement: 微信机器人二维码登录

系统 SHALL 允许投递账号所有者或超管创建微信 iLink 登录会话，返回可扫描二维码并轮询登录状态。登录成功后 SHALL 保存机器人标识、加密凭据和登录态；扫码登录本身 SHALL NOT 自动创建接收人或绑定关系。

#### Scenario: 扫码登录成功

- **WHEN** 用户创建登录会话并扫描二维码完成授权
- **THEN** 系统保存该微信机器人账号并展示为可管理状态，不自动新增接收人

#### Scenario: 登录二维码过期

- **WHEN** 登录会话超过有效期仍未完成授权
- **THEN** 系统把会话标记为过期，拒绝继续使用该二维码

#### Scenario: 非所有者访问

- **WHEN** 普通用户尝试操作他人的微信登录会话
- **THEN** 系统返回 404 或 403，且不泄露会话详情

### Requirement: 微信接收人绑定会话

系统 SHALL 为已登录机器人生成 8 位一次性绑定码，有效期 600 秒，数据库只保存哈希；同一机器人最多保留 5 个未使用绑定码。绑定码连续错误 5 次后 SHALL 失效。扫码者必须用目标微信私聊机器人并发送绑定码，系统 SHALL 从该入站消息取得 `from_user_id` 与 `context_token` 后完成绑定。

#### Scenario: 使用绑定码完成绑定

- **WHEN** 目标微信用户在 600 秒内向机器人发送有效绑定码
- **THEN** 系统把该 `from_user_id` 绑定到指定逻辑接收人并保存本次入站消息的 `context_token`

#### Scenario: 绑定码重复使用

- **WHEN** 已成功使用的绑定码再次被发送
- **THEN** 系统不创建重复绑定，并返回幂等的已完成状态

#### Scenario: 单机器人绑定多个接收人

- **WHEN** 同一个微信机器人分别收到多个不同微信用户的有效绑定码
- **THEN** 系统允许这些微信用户分别绑定到不同逻辑接收人

#### Scenario: 微信用户重复绑定

- **WHEN** 同一微信 `user_id` 在同一机器人下已经绑定到一个逻辑接收人，又尝试绑定另一个接收人
- **THEN** 系统拒绝该绑定并返回冲突

#### Scenario: 未使用的绑定码过多

- **WHEN** 某机器人已有 5 个未使用且未过期的绑定码
- **THEN** 系统拒绝生成新绑定码，直到旧绑定码使用或过期

### Requirement: 微信绑定码失败限制

系统 SHALL 记录每个未完成绑定码的失败尝试次数，达到 5 次后立即失效。错误次数、绑定码是否存在及绑定码是否属于当前机器人 SHALL NOT 在未鉴权响应中泄露。

#### Scenario: 绑定码错误次数达到上限

- **WHEN** 同一绑定码连续收到 5 次不匹配的入站消息
- **THEN** 系统使该绑定码失效，后续正确绑定码也不再匹配

#### Scenario: 查询他人绑定会话

- **WHEN** 用户查询不属于自己机器人的绑定会话
- **THEN** 系统返回不可用，不泄露该会话是否存在

### Requirement: 微信入站消息轮询

系统 SHALL 为每个启用的微信机器人运行独立长轮询任务，保存服务端返回的游标，并按微信消息 ID 去重。网络错误与 5xx SHALL 指数退避后继续；登录失效 SHALL 停止轮询并把账号标记为 `login_expired`。

#### Scenario: 轮询游标推进

- **WHEN** 长轮询返回一批新消息和更新后的游标
- **THEN** 系统先处理消息，再持久化新游标，重启后从该游标继续

#### Scenario: 成功轮询省略业务码

- **WHEN** `getupdates` 成功响应没有 `ret`、`code` 或 `errcode`
- **THEN** 系统按 `msgs` 与 `get_updates_buf` 正常解析，不视为协议错误或登录失效

#### Scenario: 重复消息

- **WHEN** 同一微信消息 ID 因重试被再次返回
- **THEN** 系统不重复处理该消息

#### Scenario: 登录失效

- **WHEN** 轮询接口返回 `ret=-14`
- **THEN** 系统停止该账号轮询并标记为登录失效

#### Scenario: 网络短暂失败

- **WHEN** 轮询遇到网络错误或 5xx
- **THEN** 系统指数退避后继续轮询，不把账号直接标记为失效

### Requirement: 微信私聊消息处理

系统 SHALL 只处理微信私聊消息；带 `group_id` 的消息 SHALL 被忽略并记录 `unsupported_group`。收到合法私聊文本时，系统 SHALL 捕获 `from_user_id`、消息 ID、原始时间与 `context_token`，用于绑定或刷新该绑定关系的最新上下文。

#### Scenario: 私聊消息刷新上下文

- **WHEN** 已绑定微信用户向机器人发送任意合法私聊消息
- **THEN** 系统更新该绑定的最新 `context_token`、来源用户和捕获时间

#### Scenario: 群消息

- **WHEN** 入站消息带有非空 `group_id`
- **THEN** 系统不处理其正文、不刷新上下文，并记录 `unsupported_group`

#### Scenario: 无效或空消息

- **WHEN** 入站消息没有可用的发送者、消息 ID 或文本上下文
- **THEN** 系统忽略该消息并记录原因，不更新 `context_token`

### Requirement: 微信主动发送

系统 SHALL 使用绑定关系中最新的非过期 `context_token` 主动发送消息。请求 SHALL 使用 iLink bot token 鉴权并携带协议要求的客户端标识；服务端返回 `ret=0` SHALL 视为成功。响应省略业务码但包含消息 ID 时 SHALL 视为成功。响应有成功业务码但没有消息 ID 时 SHALL 记录为 `delivered_unconfirmed`，计入送达且不自动重试。

#### Scenario: 发送成功并确认

- **WHEN** 微信接口返回 `ret=0` 且包含消息 ID
- **THEN** 系统把该目标记为 `delivered`

#### Scenario: 发送成功但无消息 ID

- **WHEN** 微信接口返回 `ret=0` 但没有消息 ID
- **THEN** 系统把该目标记为 `delivered_unconfirmed`，不自动重试

#### Scenario: 发送成功省略业务码

- **WHEN** 微信接口成功响应没有 `ret`、`code` 或 `errcode`，但包含消息 ID
- **THEN** 系统把该目标记为 `delivered`

#### Scenario: 发送响应缺少送达证据

- **WHEN** 微信接口成功响应既没有业务码也没有消息 ID
- **THEN** 系统按协议错误记录，不把该目标记为送达

#### Scenario: 绑定没有上下文

- **WHEN** 目标绑定从未收到入站消息或 `context_token` 已被清空
- **THEN** 系统不发送主动消息，并把结果标记为需要等待上下文

### Requirement: 微信错误分类

系统 SHALL 把 `ret=-2` 分类为 `context_expired`，把 `ret=-14` 分类为 `login_expired`，网络错误与 5xx 分类为可重试错误。其他非零 `ret` SHALL 默认不可重试。系统 SHALL NOT 在没有 `context_token` 时重试发送。

#### Scenario: 上下文失效

- **WHEN** 主动发送返回 `ret=-2`
- **THEN** 系统把该目标标记为 `context_expired`，并按待补发策略处理

#### Scenario: 登录失效

- **WHEN** 主动发送返回 `ret=-14`
- **THEN** 系统把账号标记为 `login_expired`，停止该账号轮询并阻止后续主动发送

#### Scenario: 网络错误

- **WHEN** 发送遇到超时、连接错误或 5xx
- **THEN** 系统按可重试错误处理

#### Scenario: 未知业务错误

- **WHEN** 发送返回既不是 0 也不是 -2/-14 的业务错误码
- **THEN** 系统按不可重试失败记录，等待后续按实测补充映射

### Requirement: context_token 待补发

微信 `context_expired` 且消息仍在待补发窗口内时，系统 SHALL 仅在没有其他 provider 成功送达同一逻辑接收人的情况下保留 `wechat_pending_outbox`。其他 provider 尚在执行时可先暂存 pending，但任一其他 provider 成功后 SHALL 立即取消 pending 且不补发。待补发窗口默认 3600 秒，可按通道配置；过期后 SHALL 标记为 `expired`。补发正文 SHALL 添加“延迟送达（原始时间：...）”前缀。

#### Scenario: 上下文过期但仍在窗口内

- **WHEN** 微信发送返回 `context_expired` 且通道待补发窗口尚未结束
- **THEN** 系统保存待补发消息；仅当没有其他 provider 成功送达该接收人时，delivery 保持 `waiting_token`

#### Scenario: 其他 provider 已送达

- **WHEN** 微信发送返回 `context_expired`，且同一 delivery 中 QQ 已成功送达该接收人
- **THEN** 系统取消微信 pending，不补发该旧消息

#### Scenario: 其他 provider 稍后送达

- **WHEN** 微信 pending 暂存后，并行或备用 QQ leg 成功送达该接收人
- **THEN** 系统立即取消微信 pending，用户恢复 token 后不补发该旧消息

#### Scenario: 待补发窗口到期

- **WHEN** 待补发消息超过窗口仍没有可用上下文
- **THEN** 系统把目标与 delivery 标记为 `expired`，不再等待

#### Scenario: 恢复后补发

- **WHEN** 用户在待补发窗口内回复机器人并刷新了 `context_token`
- **THEN** 系统按原始顺序补发消息，并添加原始时间前缀

### Requirement: 临近失效提醒

系统 SHALL 同时按入站后的 24 小时窗口和单个 `context_token` 的出站额度判断上下文临近失效；默认估算 TTL 为 24 小时、提前 4 小时，即捕获后 20 小时进入提醒窗口。提醒 SHALL 优先附在真实消息正文中，不单独产生一条仅含提醒的微信消息。

#### Scenario: 进入提醒窗口后发生新消息

- **WHEN** 某微信绑定的上下文已进入临近失效窗口，且该接收人产生新的可投递消息
- **THEN** 系统在微信消息正文中附带提醒用户尽快回复机器人

#### Scenario: QQ 可用时提醒

- **WHEN** 主备或并行模式下的微信上下文临近失效，且该接收人有 QQ 目标
- **THEN** 系统可在 QQ 消息正文中附带“回复微信机器人以恢复推送”的提醒

#### Scenario: 单微信且无消息

- **WHEN** 通道仅配置微信且没有新的真实消息
- **THEN** 系统不额外发送独立提醒消息

#### Scenario: 接近出站额度上限

- **WHEN** 某微信绑定的当前 `context_token` 已接近出站额度上限
- **THEN** 系统在下一条真实消息正文中提醒用户回复机器人以刷新 token

### Requirement: 提醒去重与恢复确认

提醒 SHALL 按 `recipient_id + notice_type + token_hash` 去重，每个 token 版本最多提醒一次。用户回复并刷新 token 后，系统 SHALL 发送恢复确认；已经被其他 provider 送达的旧消息 SHALL NOT 再向微信补发。若存在仍活跃且未被其他 provider 送达取消的微信待补发消息，则应优先补发消息，而不是先发单独恢复确认。

#### Scenario: 同一 token 重复触发提醒

- **WHEN** 同一接收人和同一 token 版本已经产生过临近失效提醒
- **THEN** 后续消息不重复附加同一提醒

#### Scenario: 用户恢复上下文

- **WHEN** 用户回复机器人使 `context_token` 更新
- **THEN** 系统发送一次恢复确认，且不重发已由 QQ 送达的旧消息

#### Scenario: 存在待补发消息

- **WHEN** 用户恢复上下文且该接收人有待补发消息
- **THEN** 系统优先补发待处理消息，不再额外发送独立恢复确认

### Requirement: 微信上下文出站额度

系统 SHALL 为每个绑定关系记录当前 `context_token` 的成功出站次数，并在收到新的入站 token 后重置计数；当成功出站次数接近服务端额度上限时，系统 SHALL 提示用户回复机器人刷新 token。恢复确认也 SHALL 计入一次成功出站。系统 SHALL 在系统设置的 `微信 iLink` 组提供额度与提醒时机，默认分别为 10 条和第 9 条；系统 SHALL 在配置时机的成功出站消息末尾以 Markdown 引用格式附加加粗提醒，`ret=-2` 后 SHALL NOT 再用微信发送该提醒。

#### Scenario: 成功发送后递增计数

- **WHEN** 微信主动发送成功
- **THEN** 系统按当前绑定关系的 token 版本递增成功出站计数

#### Scenario: 入站 token 刷新后重置

- **WHEN** 用户向机器人发送新的微信私聊消息并携带新的 `context_token`
- **THEN** 系统把该绑定关系的出站计数重置为 0

#### Scenario: 达到额度提醒

- **WHEN** 当前 token 的第 9 条出站消息成功送达
- **THEN** 系统在该消息正文末尾以 Markdown 引用格式附加加粗提醒，提示用户回复任意消息以保持主动推送能力

#### Scenario: 系统设置说明额度来源

- **WHEN** 超级管理员打开系统设置的 `微信 iLink` 组
- **THEN** 系统展示 `context_token` 推送额度与提醒时机，并说明额度来自公开生态与生产观测、非官方承诺

#### Scenario: 失败后不再提醒

- **WHEN** 当前 token 已触发 `ret=-2`
- **THEN** 系统不再向微信发送独立的上下文提醒消息

#### Scenario: 恢复确认计入额度

- **WHEN** 用户回复机器人并刷新 `context_token`，系统发送恢复确认
- **THEN** 系统把这次恢复确认记为一次成功出站，并更新当前 token 的额度计数

#### Scenario: 有待补发时不发送恢复确认

- **WHEN** 当前存在 3 条待补发消息，用户回复机器人后系统只补发这 3 条，不发送恢复确认
- **THEN** 系统把这 3 条出站计入当前 token 的额度，剩余额度为 7 条

#### Scenario: 无待补发时发送恢复确认

- **WHEN** 用户回复机器人且当前没有待补发消息
- **THEN** 系统发送 1 条恢复确认，并把它计入当前 token 的额度

### Requirement: 微信账号重新登录

系统 SHALL 在重新扫码后比较 `ilink_bot_id`。相同机器人 SHALL 原地更新登录态并保留接收人，但把旧 `context_token` 标记为 stale；不同机器人 SHALL NOT 覆盖旧账号，必须新建或由用户显式替换。扫码所有者发生变化 SHALL 要求二次确认。

#### Scenario: 相同机器人重新登录

- **WHEN** 用户重新扫码且返回相同 `ilink_bot_id`
- **THEN** 系统更新登录态、保留绑定，并使旧上下文失效

#### Scenario: 不同机器人重新登录

- **WHEN** 用户重新扫码且返回不同 `ilink_bot_id`
- **THEN** 系统不覆盖原账号，要求新建账号或显式替换

#### Scenario: 登录重定向但没有新 token

- **WHEN** 扫码结果包含 `binded_redirect` 且没有返回新的可用 token
- **THEN** 系统不把账号标记为 active

### Requirement: 微信凭据与日志保护

系统 SHALL 加密保存机器人 token、`context_token` 与待补发明文，并在接口、审计、错误和日志中掩码或排除这些值。绑定码只保存哈希；日志 SHALL NOT 包含微信 `user_id`、机器人 token、`context_token` 或绑定码明文。

#### Scenario: 管理端读取账号

- **WHEN** 用户读取微信账号列表或详情
- **THEN** 响应只返回掩码或存在性标记，不返回明文凭据

#### Scenario: 发送失败写日志

- **WHEN** 微信主动发送失败
- **THEN** 日志记录错误分类和请求标识，但不记录 token、`context_token`、`user_id` 或绑定码

### Requirement: poller 故障隔离

单个微信 poller 的失败 SHALL NOT 使 `/readyz` 失败或阻塞 QQ 投递。系统 SHALL 在管理台展示 poller 最近成功轮询时间与状态，并在连续 5 分钟无成功轮询时产生 P0 告警。

#### Scenario: 单个 poller 长时间无响应

- **WHEN** 某微信账号连续 5 分钟没有成功轮询
- **THEN** 系统产生 P0 告警，但 HTTP 就绪检查与 QQ worker 保持可用

#### Scenario: poller 恢复

- **WHEN** 长时间失败的 poller 再次成功轮询
- **THEN** 系统更新健康状态并按告警去重规则发送恢复通知
