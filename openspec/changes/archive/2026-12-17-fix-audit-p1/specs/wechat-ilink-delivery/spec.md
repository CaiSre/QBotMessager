# Spec Delta

## MODIFIED Requirements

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

### Requirement: context_token 待补发

微信 `context_expired` 且消息仍在待补发窗口内时，系统 SHALL 仅在没有 QQ 备用 target 成功送达同一逻辑接收人的情况下保留 `wechat_pending_outbox`。QQ 备用成功后 SHALL 取消 pending 且不补发。待补发窗口默认 3600 秒，可按通道配置；到期后 SHALL 把 target 与 outbox 标记为 `expired`，保留 target 原始错误码 `-2`，并将错误信息更新为窗口结束说明，delivery 状态由 `push-queue` 聚合规则决定。补发正文 SHALL 添加“延迟送达（原始时间：...）”前缀。

#### Scenario: 上下文过期但仍在窗口内

- **WHEN** 微信发送返回 `context_expired`、没有 QQ 备用送达结果且待补发窗口尚未结束
- **THEN** 系统保存待补发消息，delivery 保持 `waiting_token`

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
