# Tasks

## 1. 统计收敛

- [x] 1.1 在 `backend/src/db/queries.rs` 新增 target 维度统计函数（today 计数/成功、来源分布、按日计数、最近失败），以 `delivery_leg_targets` 关联 `deliveries` 计算。
- [x] 1.2 改造 `backend/src/api/admin.rs::get_stats` 使用新统计函数，保持响应字段名与 `business` / `operations` 口径不变。
- [x] 1.3 更新 `backend/tests/admin_it.rs` 统计与时区/trend 测试夹具，从 `push_logs` 切换为 delivery 聚合数据。

## 2. 删除 push_logs 投影

- [x] 2.1 从 `runner.rs` 删除 `write_push_log`、`NewPushLog`/`PushLogDeliveryLinksUpdate` 写入与调用；从 `models.rs`、`queries.rs` 删除 `PushLog`、`PushLogDeliveryLinks`、`PushLogDeliveryLinksUpdate` 与 `pub mod push_logs`。
- [x] 2.2 删除 `/api/logs`、`/api/logs/{log_id}` 路由、`PushLogView`、`PushLogPage`、`list_logs`、`get_log` 及对应测试；更新 `api/admin.rs` 模块文档。
- [x] 2.3 从 `retention.rs` 删除 push_logs 清理/预览清空与报告字段；从 `deidentify.rs` 删除 push_logs 字段与 SQL；更新 `config.rs` 注释；从 `backfill.rs` 移除 push_logs 关联迁移并确保表不存在时安全跳过。
- [x] 2.4 新增迁移删除 `push_logs` 表（不得修改历史迁移文件），更新 `bootstrap_it` 与 `webhook_it`、`delivery_it`、`retention_it`、`wechat_it` 中 push_logs 断言。

## 3. 前端与文档

- [x] 3.1 删除 `web/lib/types.ts` 的 `PushLog` / `LogPage` / `SystemAlert` / `SystemAlertLevel` 与 `web/lib/format.ts` 的 `STATUS_LABELS` / `STATUS_VARIANTS`；`dashboard/page.tsx` 移除旧字段回退。
- [x] 3.2 检查并更新 README/AGENTS/web README 中关于 `/api/logs`、推送日志、统计来源与兼容日志的描述，消除文档漂移。

## 4. 验证

- [x] 4.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- [x] 4.2 运行 `admin_it`、`webhook_it`、`delivery_it`、`retention_it`、`bootstrap_it`、`wechat_it`。
- [x] 4.3 在 `web/` 运行 `bun run typecheck`（必要时 `bun run build`）。
