# Proposal

## Why

对 `openspec/specs/` 全部 16 份主规格的模块化审计发现一批 P0 阻断缺陷：它们导致核心投递、绑定、提醒或发布门禁失效，且多数是当前主规格已经描述、实现却未对齐或反向实现的行为。若不在继续演进前修复，后续变更会在错误的基线上叠加。

## What Changes

- 修复手动重试：重试 target 不再写入合成 `target_hash`，改用原始快照语义并通过 `plan_retry` 排除已由备用侧送达的逻辑组，确保重试可真正执行且不重复发送。
- 修复 QQ 绑定码：QQ 绑定会话改用排除易混淆字符的 `qq_bind` 生成/解析字符集；分享链接失败时删除刚创建的会话并返回 502。
- 修复 Webhook 提交快照：校验通道 owner 与账号/接收人/绑定归属一致，提交前校验 QQ/微信凭据可解密，相关失败返回 502；入口与快照数据库异常统一按规格映射。
- 修复审计写入语义：管理端与投递写操作的审计写入失败只告警，不回滚业务事务、不让业务请求失败。
- 修复 failover 快照：创建 delivery 时持久化备用侧账号、接收人、绑定与目标快照；执行 fallback 时只使用该快照并校验启停/删除，不再回读实时通道。
- 修复微信重新登录：生产路径复用 `ilink_bot_id` 协调逻辑；不同机器人不覆盖旧账号，同机器人保留绑定并标记旧上下文 stale，清理旧游标，所有者变化要求确认，`binded_redirect` 无新 token 不激活。
- 修复微信绑定失败限制：生产入站路径对未知码、跨账号码、重复微信身份累计失败/返回冲突，连续 5 次失败置为失效；前端正确终止 `invalidated` 状态轮询。
- 修复微信上下文与保活：`context_recovery_pending` 后不再领取/发送 `pre_expiry` 提醒；保活与辅助发送遵守普通重试策略并限制重试；`ret=-14` 统一标记 `login_expired` 并停止 poller；发送前重新校验账号/接收人启用状态；恢复确认与待补发具备后台重试。
- 修复 poller 告警：poller 告警通过统一 alert 记录/通知路径写入与恢复，确保 P0 恢复通知可发送且无竞态。
- 修复运行时生命周期：将微信停止纳入关停预算并去除预算外的额外等待；worker 启动不导入环境变量默认值写库，非 HTTP 模式只做只读设置加载。
- 收紧发布门禁：release-only diff 只放行三个文件的版本字段，不再放行依赖版本行；修复 package-cleanup 分页、owner 路径与 90 天边界。
- 本次除同步澄清 worker 只读加载运行期设置的规格措辞外不修改主规格文本；其余修复均对齐当前 `openspec/specs/` 的既有要求，变更在 `.openspec.yaml` 中设置 `skip_specs: true`。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。除同步澄清 worker 只读加载运行期设置的规格表述外，本次是恢复既有规格要求的实现修复，不改变其余 requirement 文本；需要裁决或修订规格的漂移项归入 P1 计划。

## Impact

- 后端：`backend/src/api/delivery.rs`、`backend/src/api/webhook.rs`、`backend/src/api/qqbot.rs`、`backend/src/api/admin/*`、`backend/src/services/delivery/*`、`backend/src/services/wechat/*`、`backend/src/services/qq_bind.rs`、`backend/src/services/alerts/*`、`backend/src/worker.rs`、`backend/src/main.rs`、`backend/src/services/retention.rs`、`backend/src/db/queries/*` 与新增迁移。
- 前端：`web/components/bots/recipient-bind-dialog.tsx` 等绑定状态展示。
- CI：`.github/workflows/ci.yml`、`.github/workflows/package-cleanup.yml`。
- 测试：`backend/tests/admin_it.rs`、`delivery_it.rs`、`qqbot_it.rs`、`wechat_it.rs`、`webhook_it.rs`、`bootstrap_it.rs`、`retention_it.rs`。
- 数据：为备用侧快照可能需要新增迁移；不修改历史迁移。
- 不涉及新增运行时依赖、外部服务或独立进程。