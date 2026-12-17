# Design

## Context

`write_push_log` 在 `persist_target_result` 与 `block_leg` 中各写入一行 `push_logs`，内容来自 `deliveries`（owner、channel、hook_type、push_source、source_msgtype、request_id）与 target（target_label、error_code、error_message、duration_ms）以及渲染内容预览。`/api/logs` 直接分页查询 `push_logs`；`/api/stats` 的今日统计、来源分布、7 日趋势与最近失败也查询 `push_logs`，同时返回 delivery 聚合的 `business` 与 `operations`。retention 同时清理 `push_logs` 与 `deliveries`，deidentify 同时清理两者。

## Goals / Non-Goals

**Goals:**

- 每一个统计数字都从 delivery 聚合（`deliveries` / `delivery_legs` / `delivery_leg_targets`）得出。
- runner 每个 target 只更新一次 `delivery_leg_targets`，不再有第二次写入。
- 删除 `/api/logs`、前端死类型与所有 `push_logs` 维护代码。

**Non-Goals:**

- 不改变 `/api/stats` 的 JSON 字段名与 `business` / `operations` 计算口径。
- 不把历史 `push_logs` 行迁移成 target；该兼容投影随表删除，统计以 delivery 聚合为准。
- 不重命名 `RETENTION_PUSH_LOGS_DAYS` / `RETENTION_PUSH_PREVIEW_DAYS` 环境变量与 `RetentionPolicy` 字段（沿用既有部署配置名，仅作为投递明细/正文保留天数使用）。

## Decisions

1. **新增 target 统计查询**：在 `db::queries` 增加 `delivery_stats`（或放在 `delivery_leg_targets` 下）的聚合函数，按 `delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id`：
   - 统计窗口以 `COALESCE(t.completed_at, t.updated_at)` 落在 `[start, end)` 且 `t.attempts > 0` 的 target 行为准；
   - `total` 为这些 target 数，`success` 为 `t.status IN ('delivered','delivered_unconfirmed')`；
   - `by_source` 按 `d.push_source` 分组计数；
   - `recent_failures` 取 `t.status = 'failed'` 按 `COALESCE(t.completed_at, t.updated_at) DESC, t.id DESC LIMIT 5`，返回 target id、`d.hook_type`、`d.push_source`、`t.target_label`、错误字段与完成时间（无完成时间时用创建时间）。
   - 旧 `push_logs` 每次重试尝试写一行的语义不再保留：统计按 target 最终结果计数一次。
2. **删除而非保留视图**：`/api/logs`、`PushLogView`、`PushLogPage`、`queries::push_logs`、`PushLog` 模型全部删除；迁移 `DROP TABLE IF EXISTS push_logs`。`bootstrap_it` 中验证回填 push_logs 关联的用例随表移除，C1 迁移 adapter 不再读取或清理 `push_logs` 关联，表已删除时安全跳过。
3. **retention 简化**：删除 `RetentionReport.push_logs` 与 `push_previews_cleared`；`push_logs_days` 继续控制 `deliveries` 删除，`push_preview_days` 继续控制 `delivery_payloads_cleared`。`clear_previews` 只保留 `clear_delivery_payloads`。
4. **deidentify 简化**：删除 `DeidentifyReport.push_logs` 与所有 `UPDATE push_logs` SQL；target 去标识化继续更新 `delivery_leg_targets`。
5. **前端清理**：删除 `PushLog`、`LogPage`、`SystemAlert`、`SystemAlertLevel`、`STATUS_LABELS`、`STATUS_VARIANTS`；概览页 `business`/`operations` 为唯一数据源，不再 `?? today.total` 等旧字段回退（`today` 等响应字段仍保留用于返回形状兼容）。
6. **统计查询可测试**：`admin_it` 的统计测试改为插入 `deliveries`/`delivery_legs`/`delivery_leg_targets` 夹具并验证时区、trend 与来源统计。

## Risks / Trade-offs

- [统计数字与旧 push_logs 口径不同] → 旧口径按每次重试尝试计数；新口径按 target 最终结果计数。规格 delta 明确以 target 为权威来源，UI 错误提示与接口文档说明。
- [删除 `/api/logs` 影响外部调用方] → 兼容日志已声明为投影且前端不再使用；作为 BREAKING 在 proposal/spec 记录，投递详情改走 `/api/deliveries`。
- [C1 迁移 adapter 读取已删除的 `push_logs` 列/表] → 适配器不再处理 `push_logs` 关联；表已删除时不会查询或误判 schema，更新 `bootstrap_it` 用例覆盖新库直接迁移与升级后删表。

## Migration Plan

1. 新增 `delivery_stats` 查询并改造 `get_stats`，同步更新 `admin_it` 统计测试。
2. 删除 runner 写入、push_logs 查询/模型/view/路由、retention/deidentify/backfill 中 push_logs 分支，新增 drop table 迁移。
3. 更新前端类型与概览页，运行 `bun run typecheck`。
4. 运行后端 fmt/clippy/单测与 `admin_it`、`webhook_it`、`delivery_it`、`retention_it`、`bootstrap_it`、`wechat_it`。

## Open Questions

None.