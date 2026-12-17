# Proposal

## Why

`parallel` 已被移除且不再允许创建或更新，但 domain 的 `ChannelMode` 枚举、校验/规划 match 分支、API 迁移标志、前端可编辑/存储模式类型与时间线 role 仍把 `parallel` 当作一等模式贯穿全链路；每处 match 都必须再处理一个不可创建分支，文档也仍把它写成可用模式。读侧历史记录与迁移提示必须保留（规格要求历史并行只读展示），其余实现应收敛回封闭的 `single` / `failover` 二态。

## What Changes

- 从 domain `ChannelMode` 枚举与 `FromStr` 移除 `Parallel` 变体；`ChannelSnapshot` 增加独立 legacy 标记表示数据库中的历史 `parallel` 行，规划、重试与校验只在入口处基于该标记返回迁移错误，不再在每个 match 重复 `Parallel` 分支。
- `aggregate_parallel_group` 保留为唯一的读侧历史 adapter（必要时重命名并注明），只用于历史并行 delivery 的汇总展示；`plan_delivery` / `plan_retry` / `validate_channel_configuration` 不再能构造并行 leg。
- API 继续返回存储的原始 `mode` 字符串与 `migration_required` 标志，历史投递时间线继续显示「历史并行」；不修改数据库 CHECK，存量 `parallel` 通道仍需管理员显式迁移。
- 前端 `ChannelMode` 只包含 `single` / `failover`，将 `parallel` 移到独立的存储/历史类型；通道表单、列表迁移提示与时间线展示保持规格要求的只读行为。
- 修正 `README.md`、`AGENTS.md`、`web/README.md` 中仍把 `parallel` 写成可用模式或队列降级模式的文档漂移。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。`bot-channel-admin`、`frontend-console`、`qq-delivery` 与 `webhook-ingestion` 已规定拒绝新并行配置、旧通道停止新投递并保留只读展示与迁移提示；本变更保持这些行为，只收束内部类型与重复分支。

## Impact

- 后端：`backend/src/services/delivery/domain.rs`、`backend/src/api/admin.rs`、`backend/src/api/delivery.rs`（leg role 展示映射）、`backend/tests/delivery_it.rs` 相关断言。
- 前端：`web/lib/types.ts`、`web/components/bots/channel-dialog.tsx`、`web/components/bots/channels-card.tsx`、`web/components/logs/delivery-detail-dialog.tsx`。
- 文档：`README.md`、`AGENTS.md`、`web/README.md`。