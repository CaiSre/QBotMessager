# wechat-ilink-delivery Specification

## Purpose

定义微信 iLink 机器人登录、接收人绑定、入站消息轮询、主动发送及 `context_token` 生命周期管理，使微信投递在无法冷启动主动推送时仍具有可解释、可恢复的行为。

## Requirements

### Requirement: 微信机器人二维码登录

系统 SHALL 允许投递账号所有者、`admin` 或 `owner` 角色创建微信 iLink 登录会话，返回可扫描二维码并轮询登录状态。登录成功后 SHALL 保存机器人标识、加密凭据和登录态；扫码登录本身 SHALL NOT 自动创建接收人或绑定关系。

#### Scenario: 扫码登录成功

- **WHEN** 用户创建登录会话并扫描二维码完成授权
- **THEN** 系统保存该微信机器人账号并展示为可管理状态，不自动新增接收人

#### Scenario: 登录二维码过期

- **WHEN** 登录会话超过有效期仍未完成授权
- **THEN** 系统把会话标记为过期，拒绝继续使用该二维码

#### Scenario: 非所有者访问

- **WHEN** 普通用户尝试操作他人的微信登录会话
- **THEN** 系统返回 404 或 403，且不泄露会话详情

#### Scenario: 管理员或所有者管理会话

- **WHEN** 管理员或所有者创建或轮询任意投递账号的微信登录会话
- **THEN** 系统允许操作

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

系统 SHALL 为每个启用的微信机器人运行独立长轮询任务，保存服务端返回的游标，并在进程内按微信消息 ID 去重（LRU）；重复消息 ID SHALL 不重复进入业务处理或刷新绑定。网络错误与 5xx SHALL 指数退避后继续；登录失效 SHALL 停止轮询并把账号标记为 `login_expired`。系统 SHALL 先处理消息再持久化新游标，重启后从已持久化游标继续。

#### Scenario: 轮询游标推进

- **WHEN** 长轮询返回一批新消息和更新后的游标
- **THEN** 系统先处理消息，再持久化新游标，重启后从该游标继续

#### Scenario: 成功轮询省略业务码

- **WHEN** `getupdates` 成功响应没有 `ret`、`code` 或 `errcode`
- **THEN** 系统按 `msgs` 与 `get_updates_buf` 正常解析，不视为协议错误或登录失效

#### Scenario: 重复消息

- **WHEN** 同一微信消息 ID 因重试被再次返回
- **THEN** 系统不重复处理该消息，也不刷新绑定的 `context_token` 或捕获时间

#### Scenario: 登录失效

- **WHEN** 轮询接口返回 `ret=-14`
- **THEN** 系统停止该账号轮询并标记为登录失效

#### Scenario: 网络短暂失败

- **WHEN** 轮询遇到网络错误或 5xx
- **THEN** 系统指数退避后继续轮询，不把账号直接标记为失效

### Requirement: 微信私聊消息处理

系统 SHALL 只处理微信私聊消息；带 `group_id` 的消息 SHALL 被忽略并记录 `unsupported_group`。合法私聊文本 SHALL 捕获发送者、消息 ID、`original_created_at` 与 `context_token`，绑定创建与刷新时把原始创建时间写入 `context_token_captured_at`；会话过期、绑定完成时间与更新时间仍使用当前时间。忽略原因、日志字段与脱敏要求见场景。

#### Scenario: 私聊消息刷新上下文

- **WHEN** 已绑定微信用户向机器人发送合法私聊消息
- **THEN** 系统用入站消息原始创建时间更新该绑定的最新 `context_token`、来源用户和 `context_token_captured_at`

#### Scenario: 首次绑定使用原始时间

- **WHEN** 未绑定用户发送有效绑定码且消息带 `original_created_at`
- **THEN** 新绑定的 `context_token_captured_at` 等于消息原始创建时间，而不是处理时刻

#### Scenario: 群消息

- **WHEN** 入站消息带有非空 `group_id`
- **THEN** 系统不处理其正文、不刷新上下文，并记录 `unsupported_group`

#### Scenario: 无效或空消息

- **WHEN** 入站消息缺少 `context_token`、`message_id`、文本、有效发送者等必要上下文
- **THEN** 系统忽略该消息、不更新 `context_token`，并记录对应的原因日志

#### Scenario: 忽略日志不泄露敏感值

- **WHEN** 入站消息因缺少字段或绑定不可用被忽略
- **THEN** 原因日志包含原因码与脱敏标识，不包含发送者、正文或 `context_token` 明文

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

- **WHEN** 目标绑定从未收到入站消息、`context_token` 已被清空或无法使用
- **THEN** 系统不发起微信发送，把该微信 target 记为 `context_missing` 终态失败，不进入待补发，也不追加“上下文已过期”提醒

### Requirement: 微信错误分类

系统 SHALL 把 `ret=-2` 分类为 `context_expired`，把 `ret=-14` 分类为 `login_expired`，把没有可用 `context_token` 的本地发送前检查分类为 `context_missing`，网络错误与 5xx 分类为可重试错误。其他非零 `ret` SHALL 默认不可重试。系统 SHALL NOT 在没有 `context_token` 时发起请求或重试发送。

#### Scenario: 上下文失效

- **WHEN** 主动发送返回 `ret=-2`
- **THEN** 系统把该目标标记为 `context_expired`，并按待补发策略处理

#### Scenario: 没有可用上下文

- **WHEN** 发送前绑定没有可用的 `context_token`
- **THEN** 系统把该微信 target 标记为 `context_missing` 终态失败，不进入待补发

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

微信 `context_expired` 且消息仍在待补发窗口内时，系统 SHALL 仅在没有 QQ 备用 target 成功送达同一逻辑接收人的情况下保留 `wechat_pending_outbox`。QQ 备用成功后 SHALL 取消 pending 且不补发。待补发窗口默认 3600 秒，可按通道配置；到期后 SHALL 把 target 与 outbox 标记为 `expired`，保留 target 原始错误码 `-2`，并将错误信息更新为窗口结束说明，delivery 状态由 `push-queue` 聚合规则决定。补发正文 SHALL 添加“延迟送达（原始时间：...）”前缀。

#### Scenario: 上下文过期但仍在窗口内

- **WHEN** 微信发送返回 `context_expired`、没有 QQ 备用送达结果且待补发窗口尚未结束
- **THEN** 系统保存待补发消息，delivery 保持 `waiting_token`

#### Scenario: 微信补发与 QQ 备用发送竞争

- **WHEN** 同一逻辑目标已被微信补发领取且租约有效，或 QQ 备用 target 已处于 `running`
- **THEN** 另一侧暂缓发送；微信补发先成功时，在同一事务内更新待补发记录、微信 target 并取消对应待发送的 QQ 备用 target

#### Scenario: 其他 provider 已送达

- **WHEN** 微信发送返回 `context_expired`，且同一逻辑接收人的 QQ 备用 target 已为 `delivered` 或 `delivered_unconfirmed`
- **THEN** 系统取消微信待补发，不补发该旧消息

#### Scenario: 其他 provider 稍后送达

- **WHEN** 微信消息已进入待补发，随后同一逻辑接收人的 QQ 备用 target 变为 `delivered` 或 `delivered_unconfirmed`
- **THEN** 系统立即取消微信待补发，用户恢复 token 后不补发该旧消息

#### Scenario: 待补发窗口到期

- **WHEN** 待补发消息超过窗口仍没有可用上下文
- **THEN** 系统把微信 target 与 outbox 标记为 `expired`，保留 target 的原始错误码 `-2`，不再等待该消息

#### Scenario: 恢复后补发

- **WHEN** 用户在待补发窗口内回复机器人并刷新了 `context_token`
- **THEN** 系统按原始顺序补发消息，并添加原始时间前缀

### Requirement: 临近失效提醒

系统 SHALL 按入站后的 24 小时窗口和单个 `context_token` 的成功出站额度共同判断临近失效。每个微信绑定关系、每个 token 版本 SHALL 共享一次 `pre_expiry` 提醒资格，由先达到的条件触发；同条真实消息同时命中时 SHALL 只附带一条。保活提醒与真实消息并发竞争同一个 `pre_expiry` 资格时 SHALL 由先领取资格者消费，最多提醒一次，不保证真实消息优先。提醒 SHALL 附在下一条真实微信消息末尾；系统 SHALL NOT 因临近失效单独通过 QQ 发送提醒。

#### Scenario: 进入提醒窗口后发生新消息

- **WHEN** 绑定进入临近失效窗口，且该 token 尚未使用 `pre_expiry` 资格
- **THEN** 下一条成功发出的真实微信消息末尾附带提醒用户回复机器人

#### Scenario: QQ 可用时提醒

- **WHEN** 主备模式下的微信上下文临近失效且该接收人有 QQ 目标
- **THEN** 系统不因临近失效单独通过 QQ 发送提醒，只在真实微信消息中附带提前提醒

#### Scenario: 单微信且无消息

- **WHEN** 通道仅配置微信且没有新的真实消息
- **THEN** 系统仅在对应微信绑定的保活提醒已开启时发送独立提醒，否则不额外发送

#### Scenario: 接近出站额度上限

- **WHEN** 当前 token 达到配置的出站提醒阈值，且尚未使用 `pre_expiry` 资格
- **THEN** 达到阈值的真实微信消息末尾附带一次提醒

#### Scenario: 同一消息同时命中

- **WHEN** 同一条真实微信消息同时达到时间窗口和出站额度阈值
- **THEN** 系统只附带一条合并的提前提醒，不重复叠加

#### Scenario: 同一 token 已提醒

- **WHEN** 当前 token 版本的 `pre_expiry` 资格已被真实消息或保活提醒消耗
- **THEN** 后续消息或调度不再附加或发送第二类提前提醒

#### Scenario: 保活与真实消息并发

- **WHEN** 保活调度与真实消息几乎同时命中同一 token 的 `pre_expiry` 资格
- **THEN** 先领取资格的一方消费，最多发送或附带一次提前提醒，另一方不再附加

#### Scenario: 服务端判定已过期

- **WHEN** 当前 token 已触发 `ret=-2`
- **THEN** 系统不再尝试通过微信发送提前提醒

### Requirement: 提醒去重与恢复确认

Token 级提醒 SHALL 按微信绑定关系、提醒类型和 `token_hash` 去重；时间、额度和保活共用同一个 `pre_expiry` 资格。主备 QQ 转投提醒按消息生成，不受该去重限制。恢复确认 SHALL 只在绑定曾进入上下文不可用状态并由新入站 token 恢复时发送；普通健康刷新、新绑定和 `context_missing` SHALL NOT 触发确认。

#### Scenario: 同一 token 重复触发提醒

- **WHEN** 同一微信绑定和同一 token 版本已经使用过 `pre_expiry` 资格
- **THEN** 时间或额度条件再次命中时不重复提醒

#### Scenario: 转投提醒不受 token 版本去重限制

- **WHEN** 同一接收人在同一过期 `context_token` 版本下连续产生多条经 QQ 备用送达的消息
- **THEN** 每条 QQ 转投消息均附带上下文过期转投提醒

#### Scenario: 健康上下文刷新

- **WHEN** 上下文一直可用，用户普通私聊产生新的 `context_token`
- **THEN** 系统不发送恢复确认

#### Scenario: 新绑定或上下文缺失

- **WHEN** 绑定此前没有上下文版本或处于 `context_missing`
- **THEN** 用户首次私聊建立上下文时不发送恢复确认

#### Scenario: 存在待补发消息

- **WHEN** 绑定曾进入上下文不可用状态，用户回复产生新 token，且存在待补发消息
- **THEN** 系统先补发待处理消息，成功后不再额外发送独立恢复确认

#### Scenario: 用户恢复上下文

- **WHEN** 绑定曾进入上下文不可用状态，用户回复产生新 token，且没有待补发消息
- **THEN** 系统发送一次恢复确认，并把确认成功计入当前 token 的额度

#### Scenario: 恢复确认可重试失败

- **WHEN** 恢复确认遇到网络错误等可重试失败
- **THEN** 系统不永久消耗该 token 的确认资格，并按重试策略再次尝试

#### Scenario: 恢复确认遇到上下文过期

- **WHEN** 恢复确认发送返回 `ret=-2`
- **THEN** 系统把新 token 视为再次过期并转入过期处理，不循环重试旧确认

### Requirement: 微信上下文出站额度

系统 SHALL 为每个绑定关系记录当前 `context_token` 的成功出站次数，并在收到新的入站 token 后重置为 0。成功发送的真实消息、待补发消息、保活提醒和恢复确认均 SHALL 计入额度；失败尝试 SHALL NOT 计入。系统 SHALL 在系统设置的 `微信 iLink` 组提供额度与提醒时机，默认分别为 10 条和第 9 条。

#### Scenario: 成功发送后递增计数

- **WHEN** 微信主动发送成功
- **THEN** 系统按当前绑定关系的 token 版本递增成功出站计数

#### Scenario: 入站 token 刷新后重置

- **WHEN** 用户向机器人发送新的微信私聊消息并携带新的 `context_token`
- **THEN** 系统把该绑定关系的出站计数重置为 0

#### Scenario: 达到额度提醒

- **WHEN** 当前 token 的成功出站次数达到配置的第 9 条提醒阈值
- **THEN** 该消息参与统一的 `pre_expiry` 提醒判定，不单独生成第二种提醒

#### Scenario: 保活提醒计入额度

- **WHEN** 系统成功发送一条保活提醒
- **THEN** 系统把该次发送计入当前 token 的出站次数

#### Scenario: 恢复确认计入额度

- **WHEN** 系统成功发送恢复确认
- **THEN** 系统把这次发送计入当前 token 的额度计数

#### Scenario: 失败后不再提醒

- **WHEN** 当前 token 已触发 `ret=-2`
- **THEN** 系统不再向微信发送保活或提前提醒

#### Scenario: 有待补发时不发送恢复确认

- **WHEN** 当前存在待补发消息，用户回复机器人并刷新了 `context_token`
- **THEN** 系统只补发待处理消息，不发送独立恢复确认

#### Scenario: 无待补发时发送恢复确认

- **WHEN** 绑定曾进入上下文不可用状态，用户回复机器人产生新 token 且当前没有待补发消息
- **THEN** 系统发送一次恢复确认并把它计入当前 token 的额度

#### Scenario: 系统设置说明额度来源

- **WHEN** 所有者打开系统设置的 `微信 iLink` 组
- **THEN** 系统展示 `context_token` 推送额度与提醒时机，并说明额度来自公开生态与生产观测、非官方承诺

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

### Requirement: 微信上下文保活提醒

每个微信绑定 SHALL 提供默认关闭的保活提醒开关。开启且临近窗口到达、没有真实业务消息时，系统 SHALL 通过微信单独发送一条提前提醒；成功发送 SHALL 计入一条出站额度并消耗该 token 的 `pre_expiry` 资格。有真实消息时 SHALL 按临近失效提醒附带，不额外发送保活消息。保活调度与真实消息竞争同一 `pre_expiry` 资格时，由先领取者消费，最多一次，不保证真实消息优先。

#### Scenario: 默认关闭

- **WHEN** 微信绑定未开启保活提醒且进入临近失效窗口
- **THEN** 系统不因保活主动发送独立消息

#### Scenario: 开启且没有真实消息

- **WHEN** 绑定已开启保活提醒、当前 token 尚未使用 `pre_expiry` 资格，且进入临近窗口时没有真实业务消息
- **THEN** 系统发送一条独立微信提醒，成功后计入额度并消耗该 token 的 `pre_expiry` 资格

#### Scenario: 开启但存在真实消息

- **WHEN** 绑定已开启保活提醒，且进入临近窗口时存在下一条真实微信消息
- **THEN** 系统把提醒附在该消息末尾，不额外发送保活消息

#### Scenario: 并发领取竞争

- **WHEN** 保活发送与真实消息发送并发尝试领取同一 token 的 `pre_expiry` 资格
- **THEN** 先领取者消费资格，另一方不重复提醒

#### Scenario: 额度先触发

- **WHEN** 当前 token 的额度提醒资格已经被真实消息消耗
- **THEN** 后续到时间窗口时不再发送保活提醒

#### Scenario: 保活发送失败

- **WHEN** 保活提醒遇到可重试网络错误
- **THEN** 系统按普通发送重试策略处理且不重复叠加提醒；返回 `ret=-2` 时停止保活并按上下文过期处理

### Requirement: 微信上下文过期转投提醒

主备模式下，微信主 target 因 `context_expired`（`ret=-2`）失败并由 QQ 备用 target 以 `delivered` 或 `delivered_unconfirmed` 送达时，系统 SHALL 为该接收人的每一条 QQ 转投消息追加提醒。判据 SHALL 基于持久化 target 终态与 `error_code='-2'`（包括仍为 `pending`、已 `expired`，或 `cancelled` 且 `cancel_reason='superseded_by_provider'`），不得依赖执行期待补发记录是否仍存在；即使待补发窗口已过期后重试也 SHALL 追加。该提醒 SHALL 按 target 判定，不受 token 级去重限制，并在重试时保持幂等；`context_missing` 和非 `-2` 失败 SHALL NOT 触发本项提醒。

#### Scenario: 主备过期转投

- **WHEN** 微信主 target 返回 `ret=-2`，且同一逻辑接收人的 QQ 备用 target 已送达或未确认送达
- **THEN** 系统在该 QQ 消息末尾追加上下文过期提醒

#### Scenario: 待补发过期后重试仍提醒

- **WHEN** 微信 target 因 `-2` 已进入 `expired`，随后 QQ 备用 target 重试送达
- **THEN** 系统仍在该 QQ 消息末尾追加上下文过期提醒

#### Scenario: 已由 QQ 接管的终态

- **WHEN** 微信主 target 已收敛为 `cancelled` 且 `cancel_reason='superseded_by_provider'`、原始错误码为 `-2`，QQ 备用重试发送
- **THEN** 系统按同一规则追加转投提醒且不重复叠加

#### Scenario: 上下文缺失

- **WHEN** 微信目标因 `context_missing` 失败并由 QQ 备用送达
- **THEN** 系统不追加“上下文已过期”提醒

#### Scenario: 非过期失败

- **WHEN** 微信目标因网络错误、登录失效或其他非 `-2` 错误失败
- **THEN** 系统不追加“上下文已过期”提醒

#### Scenario: 多条转投消息

- **WHEN** 同一接收人在同一过期 token 版本下连续收到多条 QQ 转投消息
- **THEN** 每条消息都附带一次提醒

#### Scenario: 重试不重复叠加

- **WHEN** QQ 备用 target 因可重试错误重发
- **THEN** 最终消息中提醒只在末尾出现一次

#### Scenario: 混合接收人

- **WHEN** 同一备用 leg 中只有部分接收人的微信主 target 因 `-2` 失败
- **THEN** 只有这些接收人的 QQ 消息附带提醒，其他接收人保持原正文
