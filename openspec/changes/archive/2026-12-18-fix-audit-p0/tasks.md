# Tasks

## 1. 手动重试与主备重试语义

- [x] 1.1 修改 `backend/src/api/delivery.rs` 的重试 target 构造，复制源 target 的 `target_hash` 而非生成 `retry:...` 合成哈希；用 `delivery_it` 覆盖失败 target 重试后不再因 `binding_changed` 被阻断。
- [x] 1.2 重试规划接入 `backend/src/services/delivery/domain.rs` 的 `plan_retry`，排除同一逻辑组中已由备用侧送达/取消的失败 target；补 failover 混合成功与失败接收人的重试集成测试。
- [x] 1.3 确保重试 leg 立即通过现有队列派发/补派机制推进，而不是仅置 `ready` 等待 60 秒轮询；用 `delivery_it`/`admin_it` 验证重试请求后 worker 能消费并回写最终状态。
- [x] 1.4 统一手动重试的幂等与文案，覆盖重复提交、无失败 target、来源正文已清理、账号已删除等分支；运行 `cargo test --test delivery_it` 与 `admin_it` 相关用例。

## 2. QQ 绑定码与分享链接失败

- [x] 2.1 在 `backend/src/services/delivery/identity.rs` 按 provider 选择绑定码生成与解析字符集：QQ 使用 `backend/src/services/qq_bind.rs` 的 `generate_code()` 与 `parse_bind_code()`，微信保持现有 8 位码状态机；用 `qqbot_it` 覆盖 API 生成码经好友添加与私聊两条路径完成绑定。
- [x] 2.2 修复 QQ 分享链接失败路径：分享链接失败时删除刚创建的绑定会话（或改为先取链接再提交会话），不再保留 `blocked` 残留会话并返回 502；补分享链接失败的 `qqbot_it`/`admin_it` 断言。
- [x] 2.3 校验 QQ 绑定码生成满足 600 秒 TTL、只存哈希、8 位且排除易混淆字符；保留旧码幂等/过期/跨账号不可用行为并补测试。

## 3. Webhook 归属、凭据与错误映射

- [x] 3.1 在 `backend/src/services/delivery/snapshot.rs` 与 `load_channel` 校验 `channels.owner_user_id` 与全部投递账号、接收人、绑定 owner 一致；不一致返回 502「投递配置不可用」，不创建 delivery，用 `webhook_it` 覆盖通道 owner 与账号 owner 不一致和接收人/绑定归属不一致。
- [x] 3.2 在 Webhook 提交快照阶段对 QQ/微信账号凭据做解密预检；凭据无法解密返回 502「投递配置不可用」，不再先返回 200 后由 worker 异步失败；同步更新相关现有测试。
- [x] 3.3 统一 Webhook 入口插件/通道查询与快照加载的数据库错误映射：数据库异常返回 503，不被包装成 500 或“无目标”；补 `webhook_it` 数据库错误场景。
- [x] 3.4 评估并收口 `backend/src/services/delivery/ingest.rs` 旧校验路径与新快照路径的分歧：至少确保生产路径与测试均覆盖同一归属/凭据规则，避免旧路径假阳性测试。

## 4. 审计写入不阻断业务

- [x] 4.1 审查 `backend/src/api/admin/*`、`backend/src/services/users.rs`、`backend/src/api/delivery.rs`、`backend/src/services/delivery/identity.rs` 中所有 `audit_tx(...).await?` 与 `record_audit(...).await?` 调用点，改为业务提交后 best-effort 写审计（失败仅 `tracing::warn!`）；保持审计内容字段完整。
- [x] 4.2 为依赖业务事务结果的审计详情先在提交前计算，提交后写入；确保数据库写入审计失败的场景下邀请码、用户、通道、插件、OAuth 提供方、投递账号/接收人/绑定与重试请求仍成功。
- [x] 4.3 增加审计写入失败的集成/单元验证路径（故障注入或 mock 连接），并运行 `admin_it`、`auth_it`、`delivery_it` 相关测试。

## 5. 主备备用 leg 快照

- [x] 5.1 设计并新增迁移（不修改历史 SQL），在 delivery 创建时持久化备用侧所需的账号、接收人、绑定与目标快照；兼容 MySQL/MariaDB，并用 `cargo test --lib` 迁移/模型单测验证。
- [x] 5.2 改造 `backend/src/services/delivery/runner.rs` 的 `create_or_keep_fallback_leg`：从 delivery 快照构造 fallback targets，不再执行期 `load_channel` 回读实时通道；保留账号/通道/接收人/绑定停用或删除的校验。
- [x] 5.3 补 `delivery_it` 用例：创建 delivery 后修改通道账号/接收人/绑定，旧 delivery 仍按创建时快照执行 fallback；全成功与失败接收人无备用绑定的 fallback 行为与规格一致。
- [x] 5.4 检查主备接管终态与统计在快照改造后保持不变，运行 `delivery_it` 相关回归。

## 6. 微信重新登录协调

- [x] 6.1 让 `backend/src/services/delivery/identity.rs` 的 `finish_wechat_login` 复用 `WechatAccountService` 的 `reconcile_login`/`apply_confirmed_login` 语义；实现相同 `ilink_bot_id` 原地更新、旧 `context_token` 标 stale、清理旧游标并停止旧 poller。
- [x] 6.2 实现不同 `ilink_bot_id` 不覆盖旧账号（要求新建或显式替换）、扫码所有者变化二次确认、`binded_redirect` 且无新 token 不置 active；更新 `db/queries/wechat_ilink_accounts.rs` 的登录更新字段。
- [x] 6.3 通过 API 会话创建 → 轮询 → `finish_wechat_login` 的生产路径补 `wechat_it` 集成测试，覆盖同 bot、不同 bot、所有者变化、`binded_redirect`、旧 poller 收敛与游标清理。

## 7. 微信绑定失败限制与重复身份

- [x] 7.1 将 `backend/src/services/wechat/binding_store.rs` 的失败计数接入生产入站路径：未知绑定码、账号不匹配、重复微信身份冲突累计对应未完成会话失败次数，达到 5 次置 `invalidated`；未鉴权响应不泄露码存在性或所属机器人。
- [x] 7.2 修复同一微信 `user_id` 已绑定其他接收人时返回冲突语义并结束/标记会话，不再只加 1 次 attempts 保持 `pending`；用 `wechat_it` 覆盖入站/轮询链路而非仅直接调用状态机。
- [x] 7.3 前端 `web/components/bots/recipient-bind-dialog.tsx` 将 `invalidated` 纳入终态并停止轮询、提示失败；运行 `bun run typecheck`。

## 8. 微信上下文、保活与辅助发送门禁

- [x] 8.1 在 `claim_pre_expiry` 与 `list_due_keepalive` 增加 `context_recovery_pending = FALSE` 门禁；在保活候选 SQL 检查当前 token 出站计数未达到额度提醒条件；补“窗口前已 `ret=-2` 后进入窗口不得发送”与 `send_count` 边界测试。
- [x] 8.2 为保活/提前提醒实现有界重试与退避：可重试失败不再每个 60 秒 tick 无限重领；窗口结束后清理/终止 pending notice；通过 notice 状态/次数字段与 worker 调度实现，补迁移与 `wechat_it` 用例。
- [x] 8.3 在 `backend/src/services/push.rs` 的 `wechat_notice_outcome` 区分 `LoginExpired`，在保活、恢复确认、待补发路径调用账号 `login_expired` 标记并停止 poller；补三路径 `ret=-14` 测试。
- [x] 8.4 保活发送前重新读取并校验账号/接收人启用状态、绑定 token/stale/hash；补候选后被停用的 TOCTOU 测试。
- [x] 8.5 恢复确认与待补发可重试失败接入自动重试调度（按普通发送策略，有界/退避），不再依赖用户再次私聊触发；补不依赖下一次入站的恢复确认与待补发成功测试。
- [x] 8.6 校验 `ret=-2` 后资源清理：标记 recovery pending、停止后续 `pre_expiry`、失败 notice 不重复叠加；运行 `wechat_it` 相关测试。

## 9. 恢复确认、待补发与 Poller 告警通知

- [x] 9.1 将 `backend/src/services/wechat/health_store.rs` 改为通过统一告警路径（`alerts::record_firing`/`record_recovery`/`notify_alert` 或等效实现）写入并发送 P0 告警/恢复通知；消除与 `evaluate_alerts` 的竞态。
- [x] 9.2 补 `wechat_it`/告警测试捕获触发与恢复通知（含 P0 恢复通知必发一次），验证 `system_alerts` 状态与通知去重一致。
- [x] 9.3 清理解绑后 `replaying` 状态待补发孤儿：解绑路径取消/回收非终态 outbox，`expire_due` 覆盖 `replaying` 或按租约回收；补 `wechat_it`/`delivery_it` 用例。

## 10. 启动顺序与关停预算

- [x] 10.1 调整 `backend/src/main.rs` 启动流程：worker 不执行环境变量默认值导入写库，仅 HTTP 模式执行设置初始化/导入；worker 启动与 60 秒重载只读加载数据库设置；补启动级单测/集成验证（如需可增加进程级测试）。
- [x] 10.2 修复关停预算：将 `wechat.stop_all()` 纳入统一截止时间或并行收尾；移除 abort 后额外 2 秒等待；worker 健康端口在 1 秒预算内停止；确保 `web` 最多 5 秒、`all` 合计 25 秒、`worker` 25 秒，异常退出保持非零码。
- [x] 10.3 补关停时序测试或可测辅助函数测试，覆盖 HTTP/worker 超时、租约释放与异常退出分支。

## 11. 发布门禁与清理工作流

- [x] 11.1 收紧 `.github/workflows/ci.yml` 的 release-only diff 校验：仅允许 `backend/Cargo.toml` 的 `[package] version`、`backend/Cargo.lock` 中 `name = "qbotmessager"` 的 `version`、`web/package.json` 顶层 `version` 变化；依赖版本/其他字段必须走完整门禁；消除 `awk exit` + `pipefail` 的 SIGPIPE 脆弱性。
- [x] 11.2 为 release-only 判定写可执行校验脚本或轻量测试用例（覆盖合法版本提交、Cargo.lock 依赖版本变更、Cargo.toml 依赖版本变更、未知行）。
- [x] 11.3 修复 `.github/workflows/package-cleanup.yml`：`gh api --paginate` 使用 `--slurp` 或逐页解析；按 owner 类型选择 `/users/{owner}` 或 `/orgs/{owner}`；候选年龄阈值对齐“超过 90 天”而非强制 91 天，并保留 dry-run 与 tag manifest 引用保护。

## 12. 集成验证

- [x] 12.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`，确认无新告警且单元测试通过。
- [x] 12.2 使用 MySQL 8.4 与 MariaDB 11.8 准备八个测试库，运行 `admin_it`、`auth_it`、`bootstrap_it`、`delivery_it`、`qqbot_it`、`retention_it`、`webhook_it`、`wechat_it`，确认 P0 修复无回归；无法连接数据库时记录未验证范围与风险。
- [x] 12.3 在 `web/` 运行 `bun run typecheck`（如修改组件或类型则补 `bun run build`）。
- [x] 12.4 人工核对每一项修复与当前 `openspec/specs/` 对应 requirement/scenario 一致；同步澄清 `service-runtime` 与 `runtime-settings` 中 worker 只读加载数据库设置、不导入环境变量的规格措辞。

## Workflow follow-up

- 本变更跳过规格 delta（`skip_specs: true`）；除核对时同步澄清 worker 只读加载运行期设置的规格措辞外，其余修复均恢复既有主规格要求；实现完成后运行 `openspec validate fix-audit-p0 --strict` 与 OpenSpec 验证流程，再按项目约定归档。P1/P2 议题在后续变更计划中跟踪。