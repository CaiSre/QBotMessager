# Design

## Context

本轮审计发现 P0 问题集中在“已存在规格但实现反转/缺失”与“核心流程在特定数据状态下不可用”。P0 范围只包含不改变主规格语义、可直接按现有 requirement 修复的阻断缺陷；需要产品口径裁决的 OAuth 状态码、幂等键公式、legacy marker 语义、保活竞争顺序等与规格修订相关的项目留待 P1。

约束：

- 不修改历史迁移文件（`sqlx::migrate!` 校验 checksum）；需要 schema 变化时新增迁移，兼容 MySQL 与 MariaDB。
- 审计与业务的事务边界需要保持现有数据一致性，同时满足“审计失败不阻断业务”。
- 不新增 Node/Redis 等运行时依赖；水平扩容限制保持不变。
- 所有修复必须在现有单元测试 + 八个集成套件中可验证；不弱化既有测试。

## Goals / Non-Goals

**Goals:**

- 让手动重试、QQ 绑定、Webhook 提交、failover、微信重新登录/绑定/保活/恢复与关停按当前规格工作。
- 消除核心流程中“界面显示成功但实际不工作”和“瞬时故障被持久化为终态”的路径。
- 让发布仅版本号快速通道与 package cleanup 在多页/依赖变更场景下仍安全。

**Non-Goals:**

- 不裁决或改写 OAuth 回调状态码、队列幂等键公式、legacy 迁移 marker 语义、保活与真实消息竞争顺序、验证码冷却例外等需要规格变更的 P1 议题。
- 不重构无关模块，不删除 P1/P2 清单中的死代码或测试补全项（除本次修复直接涉及的路径）。
- 不新增外部依赖。

## Decisions

### 1. 手动重试与备用侧去重

重试创建 target 时复制源 target 的 `target_hash`（保留创建时平台身份语义），不再生成 `retry:...` 合成哈希；执行期仍以当前绑定校验，因此绑定变化会被正确识别为 `binding_changed`。重试过滤必须调用 `domain::plan_retry`，排除同一逻辑组中已由 fallback 送达的失败 target，并把新 leg 通过现有队列派发/补派机制推进，避免只置 `ready` 等待 60 秒轮询。为单通道、failover、QQ 群与微信 target 增加端到端重试执行测试。

### 2. QQ 绑定码字符集与分享链接清理

QQ 绑定会话生成与解析统一使用 `qq_bind::generate_code()`/`parse_bind_code()` 的排除易混淆字符字母表；微信绑定继续使用其现有 8 位码状态机，避免破坏微信端到端格式。分享链接生成失败时，删除事务内刚创建的绑定会话（或先取得分享链接再提交会话），不留下 `blocked` 残留会话。

### 3. Webhook 提交前校验

`load_channel`/快照加载阶段比较 `channels.owner_user_id` 与所有投递账号 owner，并校验接收人/绑定 owner；不一致返回 502「投递配置不可用」。提交前对 QQ/微信账号凭据做解密预检，任一无法解密返回同一 502，不创建 delivery。入口查询插件/通道与快照查询的数据库错误分别统一映射为 503，不伪装为无目标或 500。旧 `services/delivery/ingest.rs` 的校验语义作为参考，但生产主路径以 `submit.rs` + `snapshot.rs` 为准。

### 4. 审计 best-effort 写入

业务事务内完成业务写入后提交；审计条目在事务内收集、提交后以独立连接 best-effort 写入，插入失败只 `tracing::warn!`。需要保证已有审计字段（actor、action、target、detail、ip）不丢失。对于依赖事务结果生成审计详情的路径，先计算 detail 再提交。新增审计表不可用/插入失败时业务请求仍成功的集成或单测覆盖。

### 5. 主备快照持久化

delivery 创建时除主 leg target 外，持久化备用侧所需快照（账号、接收人、绑定、目标）。执行 fallback 时只从 delivery 快照构造 targets，并保留账号/通道/接收人/绑定停用或删除的运行期校验；不回读实时 channel destinations/targets。实现优先采用新增快照列/表并新增迁移，不修改历史 SQL。

### 6. 微信重新登录与绑定状态机收口

生产 `finish_wechat_login` 走 `WechatAccountService` 的协调语义（而非另写一套落库逻辑）：相同 `ilink_bot_id` 原地更新登录态、保留绑定并把旧 `context_token` 标 stale、清空旧游标并立即停止旧 poller；不同 `ilink_bot_id` 拒绝覆盖，要求新建或显式替换；扫码所有者变化要求二次确认；`binded_redirect` 且无新 token 不置 active。所有测试通过 API 会话轮询路径覆盖，而不是只手调服务对象。

绑定消费路径接入失败计数：对未知码、跨账号码与重复平台身份冲突计入未完成会话失败次数，达到 5 次置 `invalidated`；重复微信用户绑定另一接收人返回冲突语义；未鉴权响应不泄露码是否存在或所属机器人。前端把 `invalidated` 纳入终态并停止轮询。

### 7. 微信上下文、保活与恢复

- `claim_pre_expiry` 与 `list_due_keepalive` 增加 `context_recovery_pending = FALSE` 门禁，保证 `ret=-2` 后不再领取 token 级提前提醒；保活候选同时校验当前 token 出站计数未达到额度提醒条件。
- 保活、恢复确认与待补发辅助发送服从普通发送的重试策略（有界次数/退避），不在每个 60 秒 tick 无限重领；窗口结束后清理滞留 pending notice。
- `wechat_notice_outcome` 单独区分 `LoginExpired`，保活/恢复/待补发路径据此标记账号 `login_expired` 并停止 poller。
- 保活发送前重新校验账号、接收人启用状态与 token/stale 条件，缩小候选查询到发送之间的 TOCTOU。
- 恢复确认与待补发在可重试失败后由 worker 按退避自动重试，不再依赖用户再次私聊触发。

### 8. Poller 告警通知统一

`health_store` 不再直接 `upsert_firing`/`resolve` 绕过通知层；通过 `alerts::record_firing`/`record_recovery`/`notify_alert` 或等效统一路径写入并发送通知，确保连续 5 分钟无成功轮询产生 P0 告警与恢复通知各一次，且与 `evaluate_alerts` 无抢跑竞态。

### 9. 生命周期与发布门禁

- 关停：`wechat.stop_all()` 纳入统一截止时间（与 HTTP/worker 收尾并行或计入总预算）；移除 abort 后的额外 2 秒盲等；worker 健康端口遵守 1 秒预算；补三种模式时序测试。
- 启动：worker 不执行环境变量默认值导入写库，按只读或周期重载路径获取设置；保持 HTTP 模式插件安装/引导行为不变。同步澄清 `service-runtime` 与 `runtime-settings` 中 worker 只读加载、环境变量导入仅 HTTP 模式的规格表述。
- CI：release-only diff 精确匹配 `backend/Cargo.toml` 的 `[package] version`、`backend/Cargo.lock` 中 `name = "qbotmessager"` 包的 version、`web/package.json` 顶层 version；其他行（含依赖版本）必须走完整门禁；避免 `awk exit` 与 `pipefail` 的 SIGPIPE 脆弱性。package-cleanup 使用 `--paginate --slurp`（或逐页解析），按 owner 类型选择 `/users` 或 `/orgs`，年龄阈值对齐“超过 90 天”。

## Risks / Trade-offs

- 新增快照表/列会增加 delivery 写入数据量；需控制只保存必要身份/目标字段并保持现有分页/响应不变。
- 审计改为提交后 best-effort 写入会失去审计与业务的原子性，但符合规格要求的“不阻断业务”；通过记录完整条目与告警监控补偿。
- 辅助发送增加有界重试会引入调度状态与次数字段，需新增迁移并确保 worker 批处理幂等。
- 修复 QQ 绑定码字符集后需要同步前端展示/复制与既有测试，兼容期内不改变微信绑定码格式。
- 发布工作流无法在本地完全执行，需通过脚本化 diff 校验用例与 `actionlint`/人工审阅降低风险。

## Migration Plan

- 新增迁移（如 helper 发送重试状态、delivery 备用侧快照、绑定码失败状态等），只追加不回改历史迁移；启动前备份，回滚使用应用版本回退 + 冷备份边界，不提供向后兼容的降级 SQL。
- 先合并后端修复与测试，再合并前端状态展示与 CI 门禁修复；按模块独立验证八个集成套件。

## Open Questions

无（P0 不包含需裁决的规格冲突；相关议题见 P1 计划）。