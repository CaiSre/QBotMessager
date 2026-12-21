# bot-channel-admin Specification

<!-- 基线证据：backend/src/api/admin.rs、backend/src/services/qq_bind.rs、backend/src/api/qqbot.rs、backend/src/plugins/custom.rs、backend/tests/admin_it.rs、backend/tests/qqbot_it.rs（HEAD 7930841） -->

## Purpose

管理机器人配置、接入通道、Webhook 凭据轮换、绑定码生成与 QQ 回调绑定，并允许管理员与所有者启停内置插件。

## Requirements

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

### Requirement: 创建接入通道

创建通道 SHALL 要求插件存在且已启用；`push_source` 不超过 64 字符；`auth_mode` 只接受 `signature` 或 `token`；缺省时，提交了非空 `secret` 按 `signature` 处理，否则支持 token-only 的插件按 `token` 处理、其余按 `signature` 处理。创建 SHALL 要求合法投递模式、账号归属和至少一个可用目标。成功返回 201，Webhook token 与签名密钥 SHALL 只在该响应中出现一次，数据库只存 token 的 SHA-256。

#### Scenario: 插件未启用

- **WHEN** 为未安装或已停用的插件创建通道
- **THEN** 系统拒绝创建

#### Scenario: 创建成功

- **WHEN** 参数、账号、模式和目标校验通过
- **THEN** 系统返回 201 与一次性明文凭据，数据库只保存 token 摘要

#### Scenario: 缺省认证方式

- **WHEN** 为支持 token-only 的插件创建通道且未传 `auth_mode`、未提交 `secret`
- **THEN** 系统按 `token` 模式创建通道且不生成签名密钥

#### Scenario: 未传 auth_mode 但提交 secret

- **WHEN** 创建自定义插件通道时未传 `auth_mode` 但提交了非空 `secret`
- **THEN** 系统按 `signature` 模式创建通道并返回签名密钥

#### Scenario: 内置插件缺省认证方式

- **WHEN** 为不支持 token-only 的插件创建通道且未传 `auth_mode`
- **THEN** 系统按 `signature` 模式创建通道

#### Scenario: 使用他人投递账号

- **WHEN** 通道引用了不属于当前用户的投递账号或接收人
- **THEN** 系统拒绝创建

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

### Requirement: QQ 回调端点

`POST /qqbot/callback` SHALL 不经过登录鉴权，请求体上限 1 MiB；缺少 `X-Bot-Appid` 返回 400，非法 JSON 返回 400，未知或停用 AppID 返回 404。回调配置 SHALL 只从启用的 QQ 投递账号读取，不得回退旧机器人配置。`op` 不是 0 或 13 时 SHALL 直接 ACK；`op=13` 返回 `{plain_token, signature}`；`op=0` 必须带 `X-Signature-Ed25519` 与 `X-Signature-Timestamp`，签名错误返回 401。ACK 固定为 `{"op":12,"d":0}`。

#### Scenario: 回调验证

- **WHEN** 收到 `op=13` 请求
- **THEN** 系统使用匹配 QQ 投递账号的 AppSecret 返回 Ed25519 签名与 `plain_token`

#### Scenario: 签名错误

- **WHEN** `op=0` 请求的 Ed25519 签名不匹配
- **THEN** 系统返回 401

#### Scenario: 未知 AppID

- **WHEN** `X-Bot-Appid` 不匹配任何启用的 QQ 投递账号
- **THEN** 系统返回 404

### Requirement: 插件元数据与内置插件启停

`GET /api/plugins` SHALL 只要求登录；普通用户只看到自己通道的计数，管理员与所有者看到全站计数；响应 SHALL 包含注册表插件与代码缺失的孤儿安装行，自定义插件不重复作为孤儿展示。`PATCH /api/admin/plugins/{id}` SHALL 允许管理员与所有者访问，拒绝 `custom-` 前缀，未安装返回 404，缺少 `enabled` 返回 400，成功后写 `plugin.enable`/`plugin.disable` 审计。

#### Scenario: 普通用户查看插件

- **WHEN** 普通用户请求插件列表
- **THEN** 计数只统计其本人通道

#### Scenario: 管理员查看插件

- **WHEN** 管理员或所有者请求插件列表
- **THEN** 计数统计全站通道

#### Scenario: 启停内置插件

- **WHEN** 管理员或所有者 PATCH 已安装内置插件的 `enabled`
- **THEN** 系统更新状态并写审计

#### Scenario: 通过内置接口启停自定义插件

- **WHEN** 管理员或所有者对 `custom-` 前缀插件调用该接口
- **THEN** 系统返回 400

### Requirement: 自定义插件管理

管理员与所有者 SHALL 通过 `/api/admin/custom-plugins` 创建、修改与删除自定义插件；创建返回 201，修改与删除返回 200，删除返回 `{"ok":true}`。删除 SHALL 停用该 `hook_type` 下的通道但保留通道数据。创建或修改成功后 SHALL 热加载注册表；热加载失败只记日志，不回滚数据库。

#### Scenario: 删除自定义插件

- **WHEN** 管理员或所有者删除自定义插件
- **THEN** 系统删除定义与安装行，并停用其通道

#### Scenario: 热加载失败

- **WHEN** 数据库提交成功但注册表重载失败
- **THEN** 管理请求仍成功，系统记录错误日志

### Requirement: 投递账号管理

系统 SHALL 支持由投递账号所有者、`admin` 或 `owner` 角色创建、列出、更新、停用和删除 QQ/微信投递账号。账号 SHALL 归属单一用户，名称在同一所有者内唯一；敏感凭据 SHALL 加密保存且列表只返回掩码或存在性标记。

#### Scenario: 创建 QQ 投递账号

- **WHEN** 投递账号所有者提交合法名称、QQ AppID、AppSecret 和允许的 QQ 主机
- **THEN** 系统创建投递账号与 QQ 账号并返回 201

#### Scenario: 账号列表隔离

- **WHEN** 普通用户请求投递账号列表
- **THEN** 系统只返回该用户拥有的账号

#### Scenario: 管理员查看全站账号

- **WHEN** 管理员或所有者请求投递账号列表
- **THEN** 系统返回全部用户的投递账号

#### Scenario: AppID 冲突

- **WHEN** 同一所有者已存在相同 QQ AppID 的账号
- **THEN** 系统返回 409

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

### Requirement: QQ 接收人绑定码

系统 SHALL 为指定 QQ 投递账号和逻辑接收人生成 8 位一次性绑定码，有效期 600 秒，字符集排除易混淆字符，数据库只保存哈希。生成前 SHALL 获取有效 QQ 分享链接；分享链接失败 SHALL 删除刚创建的会话并返回 502。

#### Scenario: 生成 QQ 绑定码

- **WHEN** 用户为归属正确的 QQ 账号和接收人请求绑定
- **THEN** 系统返回 600 秒有效的绑定码与 QQ 分享链接

#### Scenario: 分享链接失败

- **WHEN** QQ 分享链接接口失败
- **THEN** 系统删除刚创建的绑定会话并返回 502

### Requirement: QQ 绑定回调

`POST /qqbot/callback` 收到好友添加或私聊绑定码时，系统 SHALL 校验回调 AppID 与接收人绑定会话所属 QQ 投递账号一致，并把事件中的 `openid` 写入该会话指定的逻辑接收人。系统 SHALL NOT 回退旧机器人绑定会话或旧默认用户列表。已完成的绑定 SHALL 幂等返回；过期、跨账号或不存在 SHALL 返回不可用。事件处理失败 SHALL 只记日志并仍 ACK。

#### Scenario: 好友添加完成绑定

- **WHEN** 好友添加事件的 `scene_param` 对应有效 QQ 绑定码
- **THEN** 系统把事件 `openid` 绑定到会话指定的接收人

#### Scenario: 私聊发送绑定码

- **WHEN** QQ 私聊消息正文包含有效绑定码
- **THEN** 系统按消息发送者 `openid` 完成接收人绑定

#### Scenario: 跨账号绑定码

- **WHEN** 回调 AppID 与会话所属 QQ 账号不一致
- **THEN** 系统拒绝绑定并仍返回 ACK

### Requirement: 通道投递模式

每条通道 SHALL 配置 `single` 或 `failover` 两种模式之一，默认 `single`。`single` SHALL 只配置一个投递 provider；`failover` SHALL 配置 QQ 与微信两侧并只在接收人粒度切换。系统 SHALL 拒绝新创建或更新为 `parallel`。

#### Scenario: 单通道

- **WHEN** 通道模式为 `single`
- **THEN** 系统只允许配置一个投递 provider 及其目标

#### Scenario: 单通道忽略其他 provider 绑定

- **WHEN** `single` 微信通道的接收人同时存在无关 QQ 绑定
- **THEN** 运行时通道快照只加载微信 destination 匹配的绑定
- **AND** 系统不因无关 QQ 绑定拒绝投递

#### Scenario: 单通道忽略其他方向绑定

- **WHEN** `single` QQ 通道的接收人同时存在无关微信绑定
- **THEN** 运行时通道快照只加载 QQ destination 匹配的绑定
- **AND** 系统不因无关微信绑定拒绝投递

#### Scenario: 主备

- **WHEN** 通道模式为 `failover`
- **THEN** 系统要求 QQ 与微信账号均存在，并要求参与切换的接收人具有双边绑定

#### Scenario: 并行

- **WHEN** 用户创建或更新通道并提交 `parallel`
- **THEN** 系统拒绝保存并返回可读错误，提示选择 `single` 或 `failover`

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

### Requirement: 通道目标快照

创建 delivery 时，系统 SHALL 快照通道模式、账号、接收人、平台目标和渲染所需数据。之后修改通道 SHALL 只影响新 delivery；执行时仍 SHALL 校验账号、通道、接收人和绑定是否停用或删除。

#### Scenario: 修改通道后执行旧任务

- **WHEN** 通道在 delivery 创建后被修改
- **THEN** 旧 delivery 按其创建时快照执行

#### Scenario: 接收人在执行前被停用

- **WHEN** delivery 执行时某接收人或绑定已停用
- **THEN** 系统跳过该目标并记录可解释状态

### Requirement: 旧并行通道迁移

已存在的 `parallel` 通道 SHALL 停止执行新 delivery，并保留历史投递、事件和时间线的只读展示。管理端与 API SHALL 提示管理员显式迁移为 `single` 或 `failover`，不得把原并行语义静默映射为任一模式。

#### Scenario: 旧并行通道阻止新投递

- **WHEN** 新 delivery 命中仍为 `parallel` 的旧通道
- **THEN** 系统拒绝执行，不创建任何 provider leg，并返回需要迁移的错误

#### Scenario: 查看旧并行通道

- **WHEN** 管理员查看仍为 `parallel` 的通道
- **THEN** 系统显示“旧并行模式，需迁移”状态，并保留目标配置供修改

#### Scenario: 显式迁移

- **WHEN** 管理员把旧并行通道改为有效的 `single` 或 `failover` 配置并保存
- **THEN** 系统更新渠道模式，后续新 delivery 按新模式执行，历史并行记录不变

### Requirement: 微信绑定保活提醒开关

每个微信绑定 SHALL 提供默认关闭的保活提醒开关，供绑定所有者启用或关闭。开关只控制临近失效窗口且没有真实业务消息时是否主动发送独立保活提醒，不改变真实消息尾部提醒、主备转投提醒和恢复确认。

#### Scenario: 默认关闭

- **WHEN** 用户完成新的微信绑定且未修改设置
- **THEN** 该绑定的保活提醒为关闭状态

#### Scenario: 用户开启

- **WHEN** 绑定所有者开启该微信绑定的保活提醒
- **THEN** 系统保存开启状态，后续满足窗口、token 和额度条件时允许主动发送一次保活提醒

#### Scenario: 用户关闭

- **WHEN** 绑定所有者关闭该微信绑定的保活提醒
- **THEN** 系统取消后续保活调度，不删除既有提醒记录，也不影响已经排定的真实消息投递
