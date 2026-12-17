# Proposal

## Why

P0 变更处理会直接阻断核心流程的缺陷后，审计中仍有一批 P1 问题属于规格与实现之间的契约漂移、边界行为不一致和可观测性/数据保留缺口。它们不会立刻让主流程不可用，但会让规格失去权威性、让测试锁定错误行为，或在异常/边界场景下造成静默错误。需要在不等待所有 P2 清理的前提下，先建立明确的 P1 修复基线。

## What Changes

- 同步两处明确的规格漂移：在 `runtime-settings` 主规格补齐 3 项微信 iLink 设置及 `reminder_at < send_limit` 约束；按合并后的归档设计更新 `service-runtime` 的 legacy 身份迁移语义（检测 schema、重映射剩余行、不信任旧 marker）。
- 将一批待裁决口径显式列为决策门槛：OAuth 回调状态码（统一 302 vs 400/502/409/403）、队列幂等键公式、保活与真实消息竞争语义、验证码冷却例外、新会话 step-up 资格与 `__Host-` Cookie 命名、Webhook 插件能力/响应契约、通道名称与目标格式限制等。
- 修复队列与投递的边界正确性：执行前过期状态、无目标 fallback leg、`prepare_sender` 数据库错误可重试、`provider_request_id`、统计口径、QQ Host 规范化与分享链接频控、重试派发时延。
- 修复数据保留与去标识化边界：清空 `content_markdown`、stale token 清理判据与前端文案、解绑/删除去标识化语义、retention 日志与批次让出。
- 修复 Webhook/插件契约：自定义插件校验与 token-only 错误码、空 rules 的 `source_msgtype`、headers/message_rules/body_limit 边界、插件能力模型（`token_in_path`/`body_targets`）、Ignored/重复投递响应、空白凭据 trim、目标格式校验、入口 DB 错误映射、旧 `ingest.rs` 死路径收口。
- 修复运行期设置与管理端契约：`wechat_ilink_channel_version` 接线或移除、PATCH 400 与并发校验、`qq_host` 白名单加载校验、非法布尔与数据库非法值处理、管理端 1 MiB→128 KiB、通道名称/接收人引用列表、QQ 回调 op 顺序。
- 修复认证/访问控制与前端：分页截断、修改邮箱同值早退、`password-code` IP 限速与冷却、OAuth secret 解密错误码/空 query fragment/link Cookie 行为、Passkey flow 错误码、重置密码错误码、邀请码排序、停用账号端点边界、前端缓存清理/step-up/OAuth 提示/过期待补发展示。
- 修复服务运行时与发布：`/readyz` 中文 detail、worker 健康绑定、bootstrap 禁用超管边界、静态路径口径、发布 tag 版本一致性校验、迁移并发约束评估。
- 补齐微信入站语义：原始消息时间/消息 ID 处理、缺失 `context_token` 原因日志。
- 规格文本修改仅在明确无歧义的两处先落地；决策项在确认后按需追加对应 delta 或改实现，不在本提案中静默替用户定稿。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `runtime-settings`: 新增「微信 iLink 设置」Requirement，补齐 `wechat_ilink_channel_version`、`wechat_context_token_send_limit`、`wechat_context_token_reminder_at` 的默认值、范围、跨字段约束与说明。
- `service-runtime`: 修改「Legacy 身份迁移」Requirement，按当前归档设计改为检测 schema 并重映射剩余数据、不信任旧 `delivery_legacy_backfill_v1` 完成标记，完成后清理标记。

## Impact

- 后端：`backend/src/api/*`、`services/delivery/*`、`services/wechat/*`、`services/runtime_settings.rs`、`services/retention.rs`、`services/alerts/*`、`services/push.rs`、`worker.rs`、`main.rs`、`db/queries/*`、`db/backfill.rs`、相关迁移与八个集成套件。
- 前端：`web/lib/api.ts`、`web/lib/hooks.ts`、`web/app/(console)/*`、`web/components/bots/*`。
- CI：`.github/workflows/release.yml` 及相关工作流脚本。
- 规格：`openspec/specs/runtime-settings/spec.md`、`openspec/specs/service-runtime/spec.md`；其他决策项在裁决后补充对应 delta。
- 不引入新运行时依赖；不改变单进程/单二进制设计目标。