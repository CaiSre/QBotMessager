# Proposal

## Why

声明为「兼容投影」的 `push_logs` 实际承担了 `/api/stats` 今日计数、成功率、来源分布、7 日趋势与最近失败的权威数据源，同一响应另一部分又来自 delivery 聚合；runner 每个 target 完成时都要再写一遍，retention、去标识化、回填核对与前端类型因此维护两套模型。投递聚合 `deliveries` / `delivery_legs` / `delivery_leg_targets` 已保存每次投递的权威结果，可以统一统计来源。

## What Changes

- **BREAKING** 删除 `push_logs` 兼容投影：移除 runner 的逐 target 写入、`queries::push_logs` 查询、模型、retention 清理/预览清空、去标识化分支，并新增迁移删除 `push_logs` 表。
- 将 `GET /api/stats` 的 `today`、`success_rate`、`by_source`、`trend` 与 `recent_failures` 改为从 `delivery_leg_targets` 关联 `deliveries` 聚合；保持响应字段形状不变，时间口径使用 target 完成时间（`completed_at`/`updated_at`）。
- **BREAKING** 移除 `/api/logs` 与 `/api/logs/{log_id}` 端点；投递记录统一通过 `/api/deliveries` 查询。
- 删除前端死类型 `PushLog` / `LogPage` / `SystemAlert` / `SystemAlertLevel` 与 `format.ts` 未使用的 `STATUS_LABELS` / `STATUS_VARIANTS`，概览页不再回退旧 `today` / `success_rate` 字段。
- 同步更新 `push-queue`、`data-retention`、`access-control` 与 `qq-delivery` 规格，移除兼容日志要求并明确投递聚合字段。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `push-queue`: 移除逐目标写 `push_logs` 兼容日志与 `push_logs` 写入边界，改为逐目标更新 `delivery_leg_targets`。
- `data-retention`: 清理与去标识化只针对 delivery 明细与正文，不再维护推送日志表。
- `access-control`: 移除 `/api/logs` 路由与日志详情隔离要求。
- `qq-delivery`: 把「推送日志字段」改为投递结果字段，按 `delivery_leg_targets` 与所属 delivery 记录约束。

## Impact

- 后端：`backend/src/services/delivery/runner.rs`、`backend/src/services/delivery/deidentify.rs`、`backend/src/api/admin.rs`、`backend/src/db/queries.rs`、`backend/src/db/models.rs`、`backend/src/services/retention.rs`、`backend/src/config.rs`、`backend/src/db/backfill.rs` 与新增删除 `push_logs` 的迁移。
- 前端：`web/lib/types.ts`、`web/lib/format.ts`、`web/app/(console)/dashboard/page.tsx`。
- 测试与文档：`admin_it`、`webhook_it`、`delivery_it`、`retention_it`、`bootstrap_it` 中直接读写 `push_logs` 的用例；README/AGENTS 中关于 `/api/logs` 与推送日志的说明。