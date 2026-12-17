# Spec Delta

## MODIFIED Requirements

### Requirement: 管理端请求体与字段上限

管理端 JSON 请求体 SHALL 限制为 128 KiB；Content-Type 错误或反序列化失败返回 422，超过上限返回 400。字段长度 SHALL 按字符数校验：投递账号与接收人名称不超过 128，QQ AppID 不超过 128，AppSecret 不超过 512，单条通道目标最多 50 个。通道不存在名称字段。

#### Scenario: 请求体超限

- **WHEN** 管理端请求体超过 128 KiB
- **THEN** 系统返回 400

#### Scenario: 字段过长

- **WHEN** 投递账号或接收人名称超过 128 字符
- **THEN** 系统返回 422

#### Scenario: 通道目标过多

- **WHEN** 单条通道提交超过 50 个目标
- **THEN** 系统返回 422

### Requirement: 通道列表、更新、轮换与删除

通道列表 SHALL 不返回明文 token，也不返回 legacy `bot_profile_id`；路径凭据插件 SHALL 以 `{token}` 占位符展示。`webhook_base` SHALL 只使用运行期 `public_base_url`，未配置时返回相对路径，不得信任请求 Host。PATCH SHALL 支持修改 `enabled`、投递模式、主 provider、微信待补发窗口、投递账号和目标：当请求只修改 `enabled` 且不包含任何配置字段时，系统 SHALL 只校验归属并更新启停状态，不重新校验既有配置；当请求包含模式、主 provider、待补发窗口、投递账号或目标任一配置字段时，SHALL 重新校验归属、账号、模式与目标约束。轮换 SHALL 重新生成 token 并按插件逻辑轮换签名密钥。删除 SHALL 写审计。

#### Scenario: 未配置公开地址

- **WHEN** `public_base_url` 为空
- **THEN** Webhook 地址返回相对路径

#### Scenario: 切换到主备模式

- **WHEN** 用户把已有通道切换为 `failover` 但目标没有双边绑定
- **THEN** 系统拒绝更新并保留原配置

#### Scenario: 轮换凭据

- **WHEN** 管理员轮换通道
- **THEN** 系统生成新 token 与新签名密钥，并只在响应中返回一次

#### Scenario: 改绑机器人

- **WHEN** PATCH 把通道改绑到不属于当前用户的投递账号
- **THEN** 系统拒绝该操作

#### Scenario: 仅启停通道

- **WHEN** PATCH 只提交 `enabled` 且不包含任何配置字段
- **THEN** 系统校验归属后只更新启停状态，不因既有配置陈旧而重新校验

#### Scenario: 修改通道配置

- **WHEN** PATCH 提交 mode、primary_provider、wechat_pending_ttl_seconds、destinations 或 targets 任一字段
- **THEN** 系统重新校验归属、账号、模式与目标约束后才写入

### Requirement: 投递账号更新与删除

更新投递账号 SHALL 对缺省字段保持不变；修改 QQ AppID、主机或密钥后 SHALL 清理该账号令牌缓存。删除前 SHALL 检查通道引用；存在引用时返回 409 与引用列表，引用项形如 `#id hook_type（push_source）`（无推送来源时省略括号部分）。解除引用后删除 SHALL 移除账号凭据、绑定和上下文，取消待补发，按“投递历史去标识化”清理历史 target 与通知中的可识别字段，但保留去标识化的历史投递记录与逻辑接收人。

#### Scenario: 更新 QQ 密钥

- **WHEN** 所有者修改 QQ AppSecret
- **THEN** 系统加密替换密钥并清理该账号相关令牌缓存

#### Scenario: 删除被引用的账号

- **WHEN** 投递账号仍被任一通道引用
- **THEN** 系统返回 409 并列出引用通道

#### Scenario: 删除未被引用的账号

- **WHEN** 投递账号不再被通道引用且用户确认删除
- **THEN** 系统删除账号凭据、绑定与上下文字段，取消其待补发消息并去标识化历史记录

### Requirement: 逻辑接收人与平台绑定

系统 SHALL 允许所有者创建逻辑接收人，并在一个或多个投递账号下分别绑定 QQ `openid` 或微信 `user_id`。同一逻辑接收人在同一投递账号的同一 provider 下 SHALL 至多有一条绑定；同一平台账号在同一投递账号下 SHALL 最多绑定一个逻辑接收人。一个逻辑接收人 SHALL 可被多个通道引用，通道解析时 SHALL 只使用与通道投递账号匹配的绑定。平台身份在绑定写入前 SHALL 按 provider 校验：QQ 满足目标格式（trim 后非空、不超过 128 个 ASCII 字母/数字/下划线/连字符），微信满足 iLink `UserId` 规则（trim 后非空、不超过 256 字符、无控制字符）；非法身份 SHALL 拒绝绑定，不落库。

#### Scenario: 双边绑定

- **WHEN** 用户为同一逻辑接收人分别完成 QQ 与微信绑定
- **THEN** 该接收人可用于主备投递

#### Scenario: 单边绑定

- **WHEN** 逻辑接收人只有 QQ 或只有微信绑定
- **THEN** 该接收人只能用于单通道，不能参与需要双边绑定的主备切换

#### Scenario: 同一接收人绑定多个账号

- **WHEN** 同一逻辑接收人在两个 QQ 投递账号下分别绑定不同的 `openid`
- **THEN** 系统保留两条账号级绑定，并按通道选择的账号解析目标

#### Scenario: 平台账号重复绑定

- **WHEN** 同一 QQ `openid` 或微信 `user_id` 已绑定到同一账号下的其他接收人
- **THEN** 系统拒绝重复绑定并返回冲突

#### Scenario: 非法平台身份

- **WHEN** 绑定码回调携带不符合 QQ 或微信目标格式的平台身份
- **THEN** 系统按绑定不可用拒绝，不写入绑定

### Requirement: 接收人修改与删除

系统 SHALL 允许修改接收人名称、启停状态，并允许显式解绑单个账号级平台绑定。存在通道引用时删除 SHALL 返回 409 与引用列表，引用项形如 `#id hook_type（push_source）`（无推送来源时省略括号部分）；解除引用后删除 SHALL 立即移除绑定和上下文、取消待补发、按“投递历史去标识化”清理相关历史字段，并保留去标识化的历史投递与日志。解绑单个平台绑定 SHALL 只清理该绑定对应的待补发、历史 target 与通知字段，保留逻辑接收人及其他账号绑定。

#### Scenario: 被通道引用

- **WHEN** 用户删除仍被通道引用的接收人
- **THEN** 系统返回 409 并列出引用通道

#### Scenario: 解除引用后删除

- **WHEN** 接收人不再被任何通道引用
- **THEN** 系统删除绑定与上下文、取消待补发消息并去标识化历史记录

#### Scenario: 解绑单个平台

- **WHEN** 用户删除该接收人在指定投递账号下的 QQ 或微信绑定
- **THEN** 系统移除该绑定和微信上下文、清理该绑定对应历史与待补发，保留接收人及其他账号绑定

### Requirement: 通道目标校验

通道创建与更新 SHALL 校验模式与目标组合：`single` 至少有一个可用目标；`failover` 至少有一个在两侧投递账号均有绑定的接收人且不得包含 QQ 群。QQ 群 `group_openid` SHALL 满足 QQ 目标格式（trim 后非空、不超过 128 字符、仅 ASCII 字母/数字/下划线/连字符）；接收人绑定身份也 SHALL 满足对应平台格式。目标全部失效或残留 `parallel` 模式时 SHALL 拒绝保存并返回可读错误。

#### Scenario: 主备包含 QQ 群

- **WHEN** 用户把 QQ 群加入 `failover` 通道
- **THEN** 系统拒绝保存

#### Scenario: 主备缺少双边绑定

- **WHEN** `failover` 通道没有任何在 QQ 与微信两侧均有绑定的接收人
- **THEN** 系统拒绝保存

#### Scenario: 并行共用目标

- **WHEN** 用户尝试创建或更新使用并行模式及共用目标的通道
- **THEN** 系统拒绝保存，不创建并行目标组合

#### Scenario: 目标已删除

- **WHEN** 通道引用的接收人或目标在保存时均不可用
- **THEN** 系统拒绝保存

#### Scenario: 非法 QQ 群目标

- **WHEN** 通道目标 `group_openid` 包含空格、斜杠、非 ASCII 字符或超过 128 字符
- **THEN** 系统拒绝保存并返回格式错误
