# Design

## Context

见 `proposal.md` 与各能力 delta。现有实现以 `BotProfile`、`PushJob`、`push_logs` 为中心，`backend/src/api/webhook.rs` 在请求上下文内解析目标并渲染 QQ 消息，`backend/src/services/push.rs` 和 worker 共用单 provider 发送逻辑。`backend/src/services/queue.rs` 已按 `bot_host + bot_appid` 分片，`backend/src/services/qq.rs` 已实现 QQ token 缓存、频控和错误分类。数据库迁移编译期内嵌，`all` 模式同时运行 HTTP、poller 和 worker。

微信 iLink 使用 HTTPS 长轮询而非 Webhook，官方默认 API 为 `https://ilinkai.weixin.qq.com`，`context_token` 只能从入站私聊消息获得。协议依据：

- https://github.com/Tencent/openclaw-weixin/blob/main/docs/protocol_zh_CN.md
- https://github.com/gfydfhcf/wechat-ilink-muse-bridge

## Goals / Non-Goals

**Goals:**

- 以逻辑接收人为中心，支持 QQ/微信单通道、主备和并行。
- 将一次逻辑投递拆成可观测的 delivery/leg/target 三层，并保持按 provider 账号分片。
- 在 `context_token` 失效时可解释地等待、补发或失败，不用无 token 请求赌服务端行为。
- 保持 QQ 现有 token、频控、去重、重试和队列租约语义。
- 提供可演练、可验证、可冷回滚的数据迁移。

**Non-Goals:**

- 不支持微信群聊；带 `group_id` 的入站消息只记录并忽略。
- 不实现微信冷启动主动推送，不伪造或猜测 `context_token`。
- 不实现多实例并发 poller；本项目仍按单实例部署。
- 不引入 Prometheus、通用告警 Webhook 或 Redis。
- 不在本次实现他人实名绑定（`bot_spam_ticket`）流程；首版只支持扫码者本人绑定机器人。
- 不在发布前完成真实微信端到端验收；首版只做单元测试和协议 mock。

## Decisions

### 1. 使用显式投递聚合，不继续扩展 `bot_profiles`

选择：

- `delivery_accounts` 作为统一账号主体，`provider` 为 `qq` 或 `wechat_ilink`。
- `qq_accounts` 和 `wechat_ilink_accounts` 保存 provider 私有字段。
- `recipients` 保存逻辑接收人，`recipient_bindings` 保存平台绑定和微信上下文。
- `channels` 保留 Webhook 凭据与启用状态，新增 `owner_user_id`、`mode`、`primary_provider`、`wechat_pending_ttl_seconds`；`owner_user_id` 由 legacy 机器人归属回填，后续通道归属与账号/目标归属一致。
- `channel_destinations` 记录通道使用的投递账号，`channel_targets` 记录逻辑接收人或 QQ 群。

替代方案是继续扩展 `bot_profiles` 并在其中存放微信字段，但会产生大量 nullable 列、两套目标语义和难以约束的 provider 组合；因此不采用。

数据表与关键约束：

| 表 | 作用 | 关键约束 |
|---|---|---|
| `delivery_accounts` | 账号主体与归属 | `UNIQUE(owner_user_id, name)`；`provider` 固定枚举 |
| `qq_accounts` | QQ AppID、密文密钥、主机 | `delivery_account_id` 主键；AppID 在同一 owner 内应用层唯一 |
| `wechat_ilink_accounts` | `ilink_bot_id`、token、base URL、游标、poller 状态 | `ilink_bot_id` 唯一；凭据密文保存 |
| `recipients` | 逻辑接收人 | `UNIQUE(owner_user_id, name)`；可停用 |
| `recipient_bindings` | 平台身份与微信 token | 每接收人在同一投递账号的同一 provider 下至多一条；同一账号内平台身份唯一 |
| `channel_destinations` | 通道到账号的映射 | `UNIQUE(channel_id, provider)` |
| `channel_targets` | 通道目标 | `provider` 为 `qq`/`wechat`/`both`；群目标仅 QQ |
| `deliveries` | 逻辑消息快照与汇总状态 | `request_id` 唯一；可引用 `retry_of_delivery_id` |
| `delivery_legs` | 单 provider/账号尝试 | `UNIQUE(delivery_id, provider, role)` |
| `delivery_leg_targets` | 单接收人结果 | 保存创建时绑定 ID，执行时校验绑定未变化 |
| `delivery_notices` | 提醒与恢复确认 | `UNIQUE(dedupe_key)` |
| `wechat_pending_outbox` | 微信待补发明文 | 含 `expires_at`，活跃记录不按终态清理 |
| `recipient_bind_sessions` | QQ/微信一次性绑定码 | 只存 code hash；记录失败次数 |
| `wechat_login_sessions` | 二维码登录状态 | 仅所有者可见；过期 24 小时后清理 |
| `system_alerts` | 站内告警与邮件去重 | `UNIQUE(dedupe_key)`，保存状态变化与恢复时间 |

`recipient_bindings` 的平台用户 ID 使用“可解密密文 + HMAC/SHA-256 查找哈希”存储；微信 `user_id` 不进入日志。微信 token 额外保存 token 哈希用于提醒去重和 stale 清理。腾讯 `context_token` 只保留密文和哈希，列表接口不返回。同一逻辑接收人可在不同投递账号下分别维护绑定；通道解析时只使用与 `channel_destinations` 匹配的绑定。

`push_logs` 继续作为兼容日志保留，新增 `delivery_id`、`delivery_leg_id`、`delivery_leg_target_id`、`delivery_account_id`。delivery target 是权威明细，`push_logs` 是兼容投影。

### 2. 通道模式与目标解析

`channels.mode`：

- `single`：一个 provider destination。
- `failover`：两个 destination，`primary_provider` 为 `qq` 或 `wechat`，默认 `qq`。
- `parallel`：两个 destination，`primary_provider` 为空。

`channel_targets.provider`：

- `both`：共享逻辑接收人目标，不隐含双边绑定；single 只要求所选 provider 有绑定，failover 与 parallel 共用目标在保存时要求双边绑定。
- `qq` / `wechat`：并行分侧目标或 QQ 群目标。
- `target_kind=qq_group` 只允许 `provider=qq`。

解析规则：

- 单通道只生成一个 provider 的 leg。
- 主备先生成 primary leg；只有失败且具备另一侧绑定的接收人进入 fallback leg。
- 并行同时生成两个 leg；共用目标使用 `both`，分侧目标按 provider 过滤。
- 运行时通道快照只加载与 `channel_destinations` 匹配的接收人绑定；每条 leg 只解析与自身投递账号匹配的绑定，缺少对应账号绑定时该 target 记录 `binding_missing`，不得借用其他账号的绑定。
- 请求体顶层出现 `openid`、`group_openid`、`wechat_user_id` 一律 400。
- delivery 创建时快照 recipient、binding ID、QQ 群 ID 和 payload；执行时如果 binding 已删除、停用或平台身份已变化，target 标记 `binding_changed`，不按新身份误发。

### 3. Delivery / leg / target 编排

```text
Webhook
  |
  v
deliveries (pending)
  |
  +-- single ---> one leg ---> targets
  |
  +-- parallel -> QQ leg -----> QQ targets
  |            \-> WeChat leg -> WeChat targets
  |
  +-- failover -> primary leg
                    |
                    +-- success recipients: done
                    \-- failed recipients ---> fallback leg
```

状态：

- delivery：`pending`、`running`、`delivered`、`partial`、`failed`、`waiting_token`、`expired`、`cancelled`。
- leg：`pending`、`running`、`succeeded`、`failed`、`skipped`、`cancelled`、`not_needed`。
- target：`pending`、`running`、`delivered`、`delivered_unconfirmed`、`failed`、`cancelled`、`expired`。

leg 的投递状态与“是否已派发到队列”分离，增加 `dispatch_state`（`ready`、`queued`、`failed`）和 `dispatch_attempts`。worker 每 60 秒扫描 `ready` 或派发失败的 leg，用队列幂等键重试派发；因此 fallback leg 创建后即使首次入队失败，也无需人工补入。

每次 target 完成后在事务中更新 target，并对 delivery 行加锁重算汇总状态。`delivered_unconfirmed` 计入送达，但保留独立计数。

手动重试创建新 delivery，只复制失败/过期 target；新 delivery 使用新 `request_id` 和新 target ID，因此不会命中旧 `sent_guards`。只允许 `partial`、`failed`、`expired`。
重试请求 SHALL 携带 owner 内唯一的 `retry_idempotency_key`；重复提交返回同一重试 delivery，`deliveries.retry_idempotency_key` 与 `(owner_user_id, retry_idempotency_key)` 唯一索引保证幂等。

### 4. 队列按 provider 账号分片

队列仍使用 apalis-mysql 与现有拓扑 fencing：

- QQ 分片键：`qq:{host}:{appid}`。
- 微信分片键：`wechat_ilink:{ilink_bot_id}`。
- 单分片继续使用 `push` / `push-worker`，多分片命名不变。
- 升级窗口必须先排空旧 `PushJob` 队列；新 worker 启动时校验活跃队列任务均为 `DeliveryLegJob` 且 `job_version = 1`，发现旧格式任务即拒绝启动。
- 每个 leg 是一条队列任务，任务包含 delivery ID、leg ID、provider、account ID、target ID 和渲染内容，不携带任何凭据。
- `all` 与 `worker` 进程在确认 worker 正常结束或关停预算中止后，执行一次幂等的租约兜底释放；worker 异常退出保留租约保护。
- worker 执行前从数据库加载并解密账号凭据；账号、通道、recipient binding 任一失效则按 target 记录阻断。

`PushJob` 改为 `DeliveryLegJob`。同步回退仅保留给 `all` 模式下的 `single` 通道；`failover` / `parallel` 在队列不可用时返回 503。

Webhook 创建 delivery 后，只要任一必需 leg 已成功入队或幂等命中队列，即按插件成功语义返回；其余入队失败的 leg 保持可补派状态，由 worker 维护任务恢复。不得因部分 leg 入队失败返回 503 并触发上游重投，避免创建重复 delivery。

sent guard key 改为 `{delivery_id}:{leg_id}:{target_id}`，TTL 仍为 900 秒。队列幂等键由 delivery/leg ID 稳定生成，保留 36 位十六进制上限。

### 5. 微信 iLink 客户端

新增 `backend/src/services/wechat/`：

- `client.rs`：HTTP 请求、错误分类、登录、发送。
- `login.rs`：二维码会话与 PIN 状态机。
- `poller.rs`：每账号长轮询任务。
- `token.rs`：token 捕获、临近过期、pending/replay 与 notice。

新增 `wechat_http_client()`，连接超时 5 秒、总超时 45 秒、禁用重定向；普通出站客户端仍保持 15 秒。由服务端返回的 `baseurl` / `redirect_host` 只接受 HTTPS，且主机必须是 `weixin.qq.com` 或 `qq.com` 的子域。

请求头：

| 请求 | 头 |
|---|---|
| Bot API / 获取二维码 | `AuthorizationType: ilink_bot_token`、base64(随机 u32 十进制) 的 `X-WECHAT-UIN`、`iLink-App-Id: bot`、`iLink-App-ClientVersion: <0x00MMNNPP 十进制>`；Bot API 额外带 `Authorization: Bearer <bot_token>` |
| 二维码状态轮询 | `iLink-App-Id`、`iLink-App-ClientVersion`，不带 Authorization 与 X-WECHAT-UIN |

`base_info.channel_version` 读取运行期设置 `wechat_ilink_channel_version`，初始默认 `2.4.10`（参考实现当前值），允许线上修正；`bot_agent = QBotMessager/<CARGO_PKG_VERSION>`。版本字符串必须能解析出三段数字，编码为 `(major << 16) | (minor << 8) | patch` 的十进制。

接口：

- `POST /ilink/bot/get_bot_qrcode?bot_type=3`
- `GET /ilink/bot/get_qrcode_status?qrcode=...&verify_code=...`
- `POST /ilink/bot/getupdates`，请求含 `get_updates_buf` 与 `base_info`
- `POST /ilink/bot/sendmessage`，请求含 `msg` 与 `base_info`

登录状态机：

- `wait` / 超时 / 网络错误继续轮询。
- 任何 `need_verifycode` 状态要求 UI 提交数字；下一次轮询携带 `verify_code`。
- `scaned_but_redirect` 只切换后续轮询 host，确认后再持久化。
- `confirmed` 保存 `bot_token`、`ilink_bot_id`、`baseurl`、`ilink_user_id`。
- `expired` / `verify_code_blocked` 最多刷新 3 次；总会话 5 分钟。
- `binded_redirect` 无新 token 时不得标记 active。

发送请求：

```json
{
  "msg": {
    "from_user_id": "",
    "to_user_id": "<binding user_id>",
    "client_id": "qbot-<delivery>-<target>",
    "message_type": 2,
    "message_state": 2,
    "context_token": "<latest token>",
    "item_list": [{"type": 1, "text_item": {"text": "<正文>"}}]
  },
  "base_info": {"channel_version": "<setting>", "bot_agent": "QBotMessager/<version>"}
}
```

`client_id` 对同一 target 的自动重试保持稳定；手动重试产生新 target ID，因此允许再次发送。

### 6. 微信错误、待补发与提醒

业务码依次读取 `ret`、`code`、`errcode`，特殊码优先：

- `-14`：`login_expired`，停止账号 poller，禁止后续发送。
- `-2`：`context_expired`。
- `0`：成功；响应没有 `message_id` 时记 `delivered_unconfirmed`。
- 网络错误 / 5xx：leg 可重试。
- 其他非零：默认不可重试，按实际观测补充映射。

`sendmessage` 的成功响应可能完全省略业务码；此时必须包含 `message_id` 才能记为 `delivered`。既没有业务码也没有消息 ID 时视为协议错误。
`getupdates` 的成功响应可能完全省略业务码；此时应直接按 `msgs` 与 `get_updates_buf` 解析，不视为协议错误。

没有 `context_token` 时绝不发起无 token 发送，也不把“服务端没报错”当作成功。

微信 `context_expired` 时，系统先按 delivery 汇总该逻辑接收人的其他 provider 结果：

1. 如果同一 delivery 内已有其他 provider 成功送达该接收人，微信 target 标记 `cancelled`，原因 `superseded_by_provider`，不写待补发。
2. 如果其他 provider 仍在执行，可先写 `wechat_pending_outbox` 作为暂存；任何其他 provider 成功后立即取消该 pending，且不补发。
3. 只有其他 provider 均未成功时，pending 继续生效，target 保持 `pending`，delivery 汇总为 `waiting_token`。
4. 用户再次私聊机器人后更新 token，poller 只补发仍活跃的 pending，并按 `original_created_at` 从旧到新补发。
5. 补发正文前缀：“延迟送达（原始时间：YYYY-MM-DD HH:MM:SS）”。
6. 没有可用 token 到达 `expires_at` 时标记 `expired`。

提醒：

- 默认估算 token TTL 24 小时，提前 4 小时进入提醒窗口；两者按微信账号配置。
- 临近失效提醒优先附加在真实消息正文；单微信无业务消息时不单独发提醒。
- 主备/并行且 QQ 可用时，把提醒附加在该接收人的 QQ 消息正文。
- 每个 `recipient_id + notice_type + token_hash` 只提醒一次。
- 接收人可开启定时保活提醒；该提醒只通过可用通道提醒用户回复，不会伪造用户消息，也不刷新 token。
- 用户恢复后，如果存在仍活跃且未被其他 provider 送达取消的 pending，则先补发；否则发送一次恢复确认。已经由 QQ 送达的旧消息不补发到微信。

`delivery_notices` 不写 `push_logs`。

### 7. Poller 生命周期与健康

`WechatRuntime` 保存在 `AppState`，每个 active 微信账号一个 `JoinHandle`，用 `CancellationToken` 停止。启动条件：

- `APP_MODE=all` 或 `web`。
- 账号 active 且登录态有效。
- 账号未停用、未删除。

`worker` 模式不启动 poller，避免拆分部署时重复长轮询。重新登录先停止旧 task；账号停用、删除或 `-14` 时取消 task。游标和 `last_success_poll_at` 落库；进程内 LRU 按 `message_id` 去重，cursor 与业务写入保持幂等。

poller 健康不参与 `/readyz`，只写入账号状态和管理台指标。连续 5 分钟无成功轮询产生 P0 告警。

### 8. 管理 API 与前端

新增 `backend/src/api/delivery.rs`，避免继续膨胀 `admin.rs`：

- `GET/POST /api/delivery-accounts`；`PATCH/DELETE /api/delivery-accounts/{id}`
- `POST /api/delivery-accounts/{id}/wechat-login`；`GET /api/wechat-login-sessions/{id}`；`POST /api/wechat-login-sessions/{id}/verify-code`
- `GET/POST /api/recipients`；`PATCH/DELETE /api/recipients/{id}`
- `POST /api/recipients/{id}/bindings/{provider}`；`DELETE /api/recipients/{id}/bindings/{provider}/{delivery_account_id}`；`GET /api/recipients/{id}/binding-sessions/{session_id}`
- `GET/POST /api/channels` 与现有 create/patch/rotate/delete 路径保持
- `GET /api/deliveries`；`GET /api/deliveries/{id}`；`POST /api/deliveries/{id}/retry`
- `GET /api/admin/alerts`（超管）
- 保留 `GET /api/logs` 作为兼容接口，前端改读 delivery 时间线

所有用户级资源按 `owner_user_id` 隔离；超管可读全站但仍不能直接使用他人凭据。写操作写审计，不额外要求 step-up。

前端：

- `/bots` 改为“投递中心”，Tab 为投递账号、接收人、Webhook 通道。
- 微信账号弹窗展示二维码；处理 `need_verifycode`、过期、重定向、已绑定无新 token。
- 接收人绑定弹窗先选账号；QQ 复用 `QrBindDialog` 的轮询模式，但写入 `recipient_bindings`。
- 通道弹窗单页渐进式：模式、主 provider、账号、目标；切换模式时清理不兼容选择。
- failover 禁用无双边绑定的接收人；parallel 提示同一接收人可能收到两条消息。
- 微信入口显示“实验性”，提供测试消息和验证指引。
- `/logs` 展示 delivery 列表与详情时间线；失败 target 可手动重试。
- 调试页移除目标字段输入，并提示目标由通道配置决定。

### 9. 告警与统计

新增 `system_alerts`，用于站内展示、状态去重和邮件冷却：

- P0 立即邮件：微信 `login_expired`、poller 5 分钟无成功、运行中检测到 `/readyz` 失败、worker 心跳长时间缺失。
- P1 持续 15 分钟后邮件：最老 pending 超过 30 分钟、15 分钟 delivery 失败率超过 20%、fallback 使用率超过 50%、15 分钟窗口内至少 20 个微信终态 target 且 unconfirmed 比例超过 10%。
- P2 只进管理台和日报视图。

收件人为 active `super_admin` 且有邮箱；无邮箱只写站内。邮件发送在独立任务中执行，失败只记日志，不影响投递。P0 状态变化和恢复各一次；P1 冷却 30 分钟。

测试夹具按真实实体命名：业务消息用 `msg-`，提醒/通知用 `notice-`，仅 `system_alerts` 使用 `alert-`。

业务统计按 delivery 计算完全成功率；运维统计按 leg/target 计算 provider 成功率、fallback、skipped、unconfirmed。`waiting_token` 和 `cancelled` 不进入业务成功率分母；provider leg 成功率分母排除 `not_needed`，但 skipped 统计同时包含 `skipped` 与 `not_needed`。

进程整体崩溃时进程内告警器无法发送邮件，这是“仅站内 + 邮件、无外部监控”的固有限制；部署侧仍需容器重启与外部可用性检查。设计中的 `/readyz` 告警只覆盖进程仍存活但依赖不健康的场景。

### 10. 安全与保留

- 所有 token、QQ AppSecret、微信 `context_token`、平台用户 ID、待补发明文使用现有 Fernet 主密钥加密；列表只返回掩码。
- 绑定码只存哈希；日志、审计、错误响应不包含 token、绑定码、微信 user ID。
- 微信 API base URL 与分享链接执行 HTTPS/域名白名单校验，禁止 localhost、IP、用户信息、查询和锚点。
- 自动清理：delivery 90 天、正文 7 天、notice 与 system alert 30 天、终态 pending 7 天、过期登录/绑定会话 24 小时、stale token 30 天清空密文。接收人和绑定只显式删除。
- 删除账号或接收人时先检查通道引用；历史 delivery 去标识化，保留状态与统计价值。

## Risks / Trade-offs

- [真实协议未验证] → 首版标记实验性，`channel_version` 可运行期修正，按账号/通道停用止损；发布门槛和验证清单必须覆盖真实用户验证。
- [无全局 feature flag] → 不能一键关闭全站微信；只能停用账号或通道。上线窗口需人工值守，且先验证单账号单通道。
- [`ret=0` 可能不包含消息 ID] → 统一记 `delivered_unconfirmed`，不自动重试；UI 黄色提示，避免把静默丢弃误判为失败重发。
- [微信 TTL 非官方承诺] → 使用可配置估算值和提前量；提醒仅作为辅助，pending 窗口独立控制。
- [双 leg 并发汇总] → delivery 行加锁重算；避免 parallel 两个 leg 同时把状态覆盖为错误终态。
- [fallback 派发失败] → `dispatch_state` + worker 定时补派；队列幂等键避免重复执行。
- [单实例 poller] → 不做分布式锁；部署必须是单个 `all` 或单个 `web`。拆分多 web 前必须重新设计。
- [冷回滚丢失新数据] → 发布窗口内明确告知；只在新版本稳定后解除维护。
- [无真实微信账号] → mock 只能验证协议形状和本地状态机，不能证明官方服务端接受所有字段。

## Migration Plan

1. 发布前完成全库备份，并在 staging 用生产备份演练。
2. 进入维护窗口：由部署层停止对外 HTTP/`all` 实例并返回 503，保留旧 worker 消费旧队列。此阶段不能启动新 worker，因为新 `DeliveryLegJob` 与旧 `PushJob` 队列行不兼容。
3. 最多等待 20 分钟排空旧队列；未排空则重启旧版本并中止升级。
4. 停止旧 worker，再次确认队列为空，执行最终备份。
5. 部署新二进制，按日期顺序执行迁移：新表、`channels` 新列、legacy 数据回填、`push_logs` 关联列与索引。
6. 回填规则：
   - `bot_profiles` → `delivery_accounts(provider=qq)` + `qq_accounts`。
   - 同一 owner 的每个唯一 `default_openid` 只生成一个逻辑接收人；该 openid 在多个旧 bot 下出现时，为每个对应 QQ 投递账号生成一条 binding，并把引用这些 bot 的 channel 都指向同一接收人。
   - `default_group_openid` → 对应 channel 的 `qq_group` target。
   - `channels.bot_profile_id` → `channel_destinations(qq, delivery_account_id)`；旧列保留为 nullable legacy 字段。
   - `push_logs.bot_profile_id` → `delivery_account_id`。
   - 旧 QQ 绑定会话不迁移为活跃会话，统一过期；已绑定 openid 已由默认目标迁移。
7. 数据核对：账号数、QQ 账号数、通道 destination 数、群目标数、用户目标数、push_logs 关联数必须与旧表一致；不一致则停止并回滚。
8. 旧队列排空并停止旧 worker 后，以 `MAINTENANCE_MODE=true` 启动新版本；迁移在启动时执行，随后验证 `/healthz`、`/readyz`、迁移记录、QQ 回归测试和敏感字段检查。此时 webhook 和写接口返回 503，poller 不启动。
9. 关闭维护模式并重启，先启用一个测试微信账号/通道，验证扫码、绑定、测试发送、三种模式、`context_expired` 和恢复确认，再逐步放开用户。

`MAINTENANCE_MODE` 是启动环境变量而非运行期功能开关；维护模式下只允许健康检查和只读诊断，webhook 与写 API 返回 503。新 worker 只能消费新的 `DeliveryLegJob` 队列；旧 `PushJob` 队列必须在启动新 worker 前由旧 worker 排空。

回滚：

1. 将新实例切回维护模式或停止。
2. 停止 worker，确认没有新 delivery 在执行。
3. 恢复升级前全库备份。
4. 回退旧二进制并恢复旧 worker/web。
5. 接受从切换后到回滚前产生的新数据丢失；在发布说明和值班手册中明确该边界。

## Open Questions

- `channel_version` 的最终生产值只能由真实微信账号验证后确定；当前以 `2.4.10` 为初始默认并通过运行期设置修正，不阻塞实现。
- 官方 TTL 与 `ret=0` 是否稳定返回消息 ID 只能通过真实流量观察；当前以可配置估算值和 `delivered_unconfirmed` 兜底，不改变规格或任务拆分。
