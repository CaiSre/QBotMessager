# Spec Delta

## MODIFIED Requirements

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

微信 `context_expired` 且消息仍在待补发窗口内时，系统 SHALL 仅在没有 QQ 备用 target 成功送达同一逻辑接收人的情况下保留 `wechat_pending_outbox`。QQ 备用成功后 SHALL 取消 pending 且不补发。待补发窗口默认 3600 秒，可按通道配置；到期后 SHALL 把 target 与 outbox 标记为 `expired`，delivery 状态由 `push-queue` 聚合规则决定。补发正文 SHALL 添加“延迟送达（原始时间：...）”前缀。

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
- **THEN** 系统把微信 target 与 outbox 标记为 `expired`，不再等待该消息

#### Scenario: 恢复后补发

- **WHEN** 用户在待补发窗口内回复机器人并刷新了 `context_token`
- **THEN** 系统按原始顺序补发消息，并添加原始时间前缀

### Requirement: 临近失效提醒

系统 SHALL 按入站后的 24 小时窗口和单个 `context_token` 的成功出站额度共同判断临近失效。每个微信绑定关系、每个 token 版本 SHALL 共享一次 `pre_expiry` 提醒资格，由先达到的条件触发；同条真实消息同时命中时 SHALL 只附带一条。提醒 SHALL 附在下一条真实微信消息末尾；系统 SHALL NOT 因临近失效单独通过 QQ 发送提醒。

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

- **WHEN** 超级管理员打开系统设置的 `微信 iLink` 组
- **THEN** 系统展示 `context_token` 推送额度与提醒时机，并说明额度来自公开生态与生产观测、非官方承诺

## ADDED Requirements

### Requirement: 微信上下文保活提醒

每个微信绑定 SHALL 提供默认关闭的保活提醒开关。开启且临近窗口到达、没有真实业务消息时，系统 SHALL 通过微信单独发送一条提前提醒；成功发送 SHALL 计入一条出站额度并消耗该 token 的 `pre_expiry` 资格。有真实消息时 SHALL 按临近失效提醒附带，不额外发送保活消息。

#### Scenario: 默认关闭

- **WHEN** 微信绑定未开启保活提醒且进入临近失效窗口
- **THEN** 系统不因保活主动发送独立消息

#### Scenario: 开启且没有真实消息

- **WHEN** 绑定已开启保活提醒、当前 token 尚未使用 `pre_expiry` 资格，且进入临近窗口时没有真实业务消息
- **THEN** 系统发送一条独立微信提醒，成功后计入额度并消耗该 token 的 `pre_expiry` 资格

#### Scenario: 开启但存在真实消息

- **WHEN** 绑定已开启保活提醒，且进入临近窗口时存在下一条真实微信消息
- **THEN** 系统把提醒附在该消息末尾，不额外发送保活消息

#### Scenario: 额度先触发

- **WHEN** 当前 token 的额度提醒资格已经被真实消息消耗
- **THEN** 后续到时间窗口时不再发送保活提醒

#### Scenario: 保活发送失败

- **WHEN** 保活提醒遇到可重试网络错误
- **THEN** 系统按普通发送重试策略处理且不重复叠加提醒；返回 `ret=-2` 时停止保活并按上下文过期处理

### Requirement: 微信上下文过期转投提醒

主备模式下，微信主 target 因 `context_expired`（`ret=-2`）失败并由 QQ 备用 target 以 `delivered` 或 `delivered_unconfirmed` 送达时，系统 SHALL 为该接收人的每一条 QQ 转投消息追加提醒。该提醒 SHALL 按 target 判定，不受 token 级去重限制，并在重试时保持幂等；`context_missing` 和非 `-2` 失败 SHALL NOT 触发本项提醒。

#### Scenario: 主备过期转投

- **WHEN** 微信主 target 返回 `ret=-2`，且同一逻辑接收人的 QQ 备用 target 已送达或未确认送达
- **THEN** 系统在该 QQ 消息末尾追加上下文过期提醒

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
