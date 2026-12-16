# Tasks

## 1. Schema、迁移与基础模型

- [x] 1.1 新增按日期排序的迁移，创建 `delivery_accounts`、`qq_accounts`、`wechat_ilink_accounts`、`recipients`、`recipient_bindings`、`channel_destinations`、`channel_targets`、`deliveries`、`delivery_legs`、`delivery_leg_targets`、`delivery_notices`、`wechat_pending_outbox`、`recipient_bind_sessions`、`wechat_login_sessions`、`system_alerts`；在空 MySQL 与 MariaDB 上执行全部迁移成功。
- [x] 1.2 为 `channels` 增加 `owner_user_id`、`mode`、`primary_provider`、`wechat_pending_ttl_seconds` 与必要索引，保留旧 `bot_profile_id` 为 nullable legacy 字段；验证新旧列并存时应用启动和回滚演练 SQL 均可执行。
- [x] 1.3 编写 legacy 回填：`bot_profiles` 到账号与 QQ 账号、默认 openid 到接收人/绑定/通道目标、默认群到 QQ 群目标、`channels` 到 destination、`push_logs` 到 delivery account；用固定夹具验证数量与唯一约束。
- [x] 1.4 增加回填后核对查询与失败即停逻辑，覆盖重复 openid、空默认目标、多通道复用同一 bot、已过期 QQ 绑定会话；在 fixture 上验证不一致会阻止切换。
- [x] 1.5 更新 `db/models.rs` 与 `db/queries.rs` 的账号、接收人、绑定、通道目标、delivery/leg/target、notice、pending、login/bind session 行结构；为查询编写单元测试或 SQL 编译检查。
- [x] 1.6 为 `push_logs` 增加 `delivery_id`、`delivery_leg_id`、`delivery_leg_target_id`、`delivery_account_id`，保留旧字段；验证历史日志读取与新日志写入均可工作。

## 2. 路由、状态机与投递执行

- [x] 2.1 实现 provider/account/recipient/target 的领域校验：owner 隔离、单账号唯一 AppID、同一接收人在同一账号同一 provider 至多一条绑定、同账号平台身份唯一、QQ 群只允许 single/parallel；用单元测试覆盖每种冲突。
- [x] 2.2 实现 channel 模式校验与 delivery 目标快照：single、failover、parallel 共用/分侧目标；验证 failover 缺双边绑定、parallel 分侧空目标、运行时目标全失效分别被拒绝。
- [x] 2.3 实现 delivery/leg/target 状态转换与 delivery 行锁汇总，处理 parallel 并发完成、waiting_token、partial 和 both-failed；用并发单元测试或数据库集成测试验证不会覆盖终态。
- [x] 2.4 实现 failover 编排：仅失败且具备另一侧绑定的接收人进入 fallback leg；验证 primary 全成功时 fallback 为 `not_needed`，部分成功时只包含失败接收人。
- [x] 2.5 实现手动重试：只复制 failed/expired target，生成新 delivery/request/target ID 和 `retry_of_delivery_id`；验证 delivered delivery 不可重试且重复提交幂等。
- [x] 2.6 重构 `services/push.rs` 为 provider 分派，QQ 使用现有 `QqClient` 与错误/重试语义；用现有 QQ 单元测试和 mock 响应验证 200、去重码、5xx、超频、4xx 分类不回归。

## 3. 队列、worker 与同步回退

- [x] 3.1 将队列任务改为 `DeliveryLegJob`，携带 delivery/leg/account/target ID 与渲染内容，不携带凭据；用 serde 单元测试验证序列化、旧 age 字段默认值和最大长度。
- [x] 3.2 实现按账号分片：QQ 使用 `qq:{host}:{appid}`，微信使用 `wechat_ilink:{ilink_bot_id}`；用单元测试验证稳定落片、空标识和 1..64 分片。
- [x] 3.3 实现 leg 派发与 `dispatch_state` 恢复：首次入队失败或 worker 重启后由 60 秒维护任务重派，使用稳定幂等键；验证重复派发只产生一个任务。
- [x] 3.4 实现 target guard 新键、leg 重试只处理未成功 target、数据库查询失败按可重试处理；验证成功 target 不会因重试重复发送。
- [x] 3.5 调整同步回退为仅 `all` 模式 `single` 通道，failover/parallel 队列不可用返回 503；用 webhook 集成测试覆盖成功、部分失败、重复投递和双通道 503。
- [x] 3.6 更新 worker 维护：清理 guard、排队超时、终态任务、恢复未派发 leg、挂载 retention；验证 worker 启动、租约回收与优雅停止不回归。
- [x] 3.7 修复优雅关停租约释放：`all`/`worker` 进程在 worker 结束后执行幂等兜底释放，异常退出保留租约，并用集成测试覆盖重复释放与新实例立即接管。

## 4. 微信 iLink 客户端与登录

- [x] 4.1 新增微信 HTTP 客户端与请求头构造，验证普通请求 15 秒、长轮询 45 秒、禁用重定向，以及 API base URL/redirect host 的 HTTPS 与域名白名单。
- [x] 4.2 实现 `channel_version` 解析、`0x00MMNNPP` 编码、`X-WECHAT-UIN` 和 `bot_agent`；用单元测试覆盖合法版本、前缀 `v`、非法版本和默认回退。
- [x] 4.3 实现二维码登录启动/状态轮询/PIN/重定向/过期刷新/`binded_redirect` 状态机；用本地 TCP mock 覆盖 wait、scaned、need_verifycode、confirmed、expired、binded_redirect。
- [x] 4.4 实现登录成功账号创建/更新：相同 `ilink_bot_id` 原地更新并 stale 旧 token，不同 ID 不覆盖，扫码 owner 变化要求确认；用服务层测试覆盖四种分支。
- [x] 4.5 实现 QQ/微信接收人绑定会话、8 位绑定码、SHA-256 入库、600 秒 TTL、5 个未使用上限、5 次失败失效；用单元与 mock 测试验证一次性与并发绑定。
- [x] 4.6 实现消息发送请求、稳定 `client_id`、`ret/code/errcode` 归一化、-2/-14、5xx 与未知错误分类；验证无 token 时不会发起请求。
- [x] 4.7 为登录/绑定/发送日志增加脱敏断言，验证 token、context_token、user_id、绑定码不会进入 tracing、审计或错误响应。

## 5. Poller、token、待补发与提醒

- [x] 5.1 实现 `WechatRuntime`：`all`/`web` 启动 poller，`worker` 不启动；账号 active/停用/删除/login_expired 时正确启动、取消和重启；用生命周期测试验证无并发 poller。
- [x] 5.2 实现 `getupdates` 长轮询、游标持久化、超时/5xx 退避、-14 停机和 message_id 去重；用 mock 验证重启从游标继续、重复消息只处理一次。
- [x] 5.3 实现私聊消息解析：记录 `from_user_id`、message_id、原始时间与 `context_token`，忽略 `group_id` 并记录 `unsupported_group`；验证空消息和无文本消息不刷新 token。
- [x] 5.4 实现 token 捕获、加密、哈希、stale 标记和 30 天清空；用测试验证绑定消息、普通私聊刷新、重新登录 stale、删除接收人清空。
- [x] 5.5 实现 `context_expired` 待补发、其他 provider 成功后取消 pending、窗口过期、顺序补发、原始时间前缀和取消；用 mock 验证恢复后只补发未被其他 provider 送达的消息、过期后不再发送。
- [x] 5.6 实现临近失效判定、提醒附加在消息正文、定时保活提醒、notice 去重与恢复确认；验证单微信不额外提醒、双通道经 QQ 提醒、有 pending 时不先发恢复确认。
- [x] 5.7 将 poller 健康接入管理台与 `system_alerts`，但排除 `/readyz`；验证 poller 5 分钟无成功触发 P0、恢复后按去重规则解除。

## 6. 管理 API 与 Webhook

- [x] 6.1 新增 `api/delivery.rs` 并注册投递账号、微信登录、接收人、绑定、delivery、alert 路由；用路由级测试验证鉴权顺序、404/403 和响应结构。
- [x] 6.2 实现账号 CRUD、微信扫码登录状态 API、账号删除引用保护与审计；用 `admin_it` 覆盖 owner 隔离、409 引用列表和敏感字段掩码。
- [x] 6.3 实现接收人 CRUD、QQ/微信绑定与账号级解绑 API、QQ 回调写入 `recipient_bindings`；用 `admin_it`/`qqbot_it` 覆盖绑定成功、冲突、过期、解绑和删除保护。
- [x] 6.4 实现 channel 创建/更新/轮换的新模式、账号和目标校验，以及目标快照；用 `admin_it` 覆盖三种模式、无效组合、改绑他人账号和凭据一次性返回。
- [x] 6.5 改造 `api/webhook.rs`：完全从通道快照解析目标，顶层 `openid`/`group_openid`/`wechat_user_id` 返回 400；用 `webhook_it` 覆盖三种字段、无目标 400、配置不可用 502、数据库错误 503。
- [x] 6.6 实现 delivery 列表、详情时间线、失败 target 重试与运维/业务统计；用集成测试验证 waiting_token 不进分母、unconfirmed 单独计数、重试只包含失败目标。
- [x] 6.7 保留 `/api/logs` 兼容读取并接入新字段，确认旧日志和新 delivery 都能展示；用 API 契约测试验证前端字段。

## 7. 数据保留、告警与运行配置

- [x] 7.1 扩展 retention：delivery 90 天、payload 7 天、notice 与 system alert 30 天、终态 pending 7 天、过期 session 24 小时、stale token 30 天；用 `retention_it` 验证各 cutoff 和 0 值关闭语义。
- [x] 7.2 实现删除账号/接收人后的历史去标识化，保留状态与统计；验证平台 ID 和 token 被清空但 delivery 时间线仍可读。
- [x] 7.3 实现配置读取与校验：全局运行期设置 `wechat_ilink_channel_version`、账号 TTL/提前量字段、通道 pending TTL 字段；验证全局设置热更新、账号/通道字段即时生效且非法值被拒绝。
- [x] 7.4 实现 `system_alerts` 与邮件去重：P0 状态变化/恢复、P1 冷却 30 分钟、P2 站内；验证邮件失败不影响投递，且无 super_admin 邮箱时仅站内。
- [x] 7.5 实现 P0/P1 判据：login_expired、poller 5 分钟无成功、readyz 失败、worker 心跳缺失、pending 积压、失败率、fallback 比例和 unconfirmed 异常；用固定时间窗口测试阈值边界。
- [x] 7.6 更新配置文档与 `.env.example`：`MAINTENANCE_MODE`、微信版本、迁移窗口、实验性说明和回滚边界；验证文档命令可在本地执行。

## 8. 前端控制台

- [x] 8.1 更新 `web/lib/types.ts`、`api.ts`、`hooks.ts` 与缓存失效逻辑，加入投递账号、绑定会话、channel 模式、delivery 时间线和 alert 类型；`bun run typecheck` 通过。
- [x] 8.2 将 `/bots` 改为投递中心 Tab，完成投递账号列表、创建 QQ 账号、微信扫码登录和状态展示；验证 `need_verifycode`、过期、重定向、login_expired 的交互。
- [x] 8.3 完成接收人列表与 QQ/微信绑定弹窗，复用 QQ 轮询交互并支持微信绑定码轮询、冲突和重绑确认；验证绑定后列表刷新和错误文案。
- [x] 8.4 改造 channel 弹窗为单页渐进式表单：模式、主 provider、账号、目标、分侧配置和警告；验证切换模式会清理不兼容选择。
- [x] 8.5 改造 `/logs` 为 delivery 列表与详情时间线，展示 leg/target、unconfirmed 黄色状态、fail/expired 和手动重试；验证分页、筛选和刷新。
- [x] 8.6 改造仪表盘统计与调试页：业务/运维指标分层，移除请求体目标输入并提示通道配置；验证旧目标字段提交显示 400 文案。
- [x] 8.7 为微信入口增加“实验性”标识、测试消息和验证指引，并更新前端文档；`bun run typecheck` 与 `bun run build` 通过。

## 9. 测试、CI 与发布演练

- [x] 9.1 增加微信协议 mock 测试工具，不引入新测试依赖；覆盖登录、轮询、发送、错误码、重定向和敏感字段脱敏。
- [x] 9.2 新增 `delivery_it` 集成测试套件，覆盖 single/failover/parallel、pending/replay、手动重试和 dispatch 恢复；在 MySQL 与 MariaDB 上通过。
- [x] 9.3 增加迁移回填与维护模式演练：空库、旧数据夹具、旧 worker 排空旧 `PushJob` 队列、新二进制维护模式启动、回滚恢复；验证数量核对和失败中止。
- [x] 9.4 运行后端门禁：`cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`、`cargo test --all-features --no-run`；记录结果。
- [x] 9.5 运行前端门禁：`bun run typecheck`、`bun run build`；记录结果。
- [x] 9.6 更新 CI 范围判定、测试数据库初始化与 README/AGENTS 中的套件说明；验证 CI 配置语法和本地命令一致。
- [x] 9.7 完成日志/响应泄露扫描：构造 token、context_token、user_id、绑定码并检查 tracing、审计、错误 JSON 和数据库预览；确认无明文。
- [x] 9.8 在 staging 使用生产备份完成迁移、维护模式、QQ 回归、微信 mock 回归、冷回滚演练，并记录数据核对与耗时。

## Workflow follow-up

- 按发布门槛在真实用户环境完成微信扫码、绑定、测试发送、single/failover/parallel、context_expired 与恢复确认验证。
- 验证通过后归档本 change，并同步相关能力规格。
