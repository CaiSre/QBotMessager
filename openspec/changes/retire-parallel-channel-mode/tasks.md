# Tasks

## 1. 收束 domain 与运行时

- [x] 1.1 从 `domain.rs` 的 `ChannelMode` 移除 `Parallel` 变体与 `FromStr` 分支；请求解析遇到 `parallel` 时返回迁移错误文案。
- [x] 1.2 在 `ChannelSnapshot` 与加载路径增加 `legacy_parallel` 标记（数据库 `mode='parallel'`），在 `plan_delivery` / `plan_retry` / `validate_channel_configuration` 入口统一返回 `ParallelModeRemoved`，删除各处重复的 `ChannelMode::Parallel` match。
- [x] 1.3 保留并标注历史并行聚合 adapter（`aggregate_parallel_group`），更新 domain 单元测试构造 legacy 快照并保留迁移错误与聚合测试。
- [x] 1.4 清理 `api/admin.rs` 与 `api/delivery.rs` 的并行枚举分支，保持 API 返回原始 `mode` 与 `migration_required` 兼容语义。

## 2. 前端与文档

- [x] 2.1 在 `web/lib/types.ts` 将 `ChannelMode` 收窄为 `single | failover`，新增 `StoredChannelMode` 表达历史 `parallel`；`CHANNEL_MODE_LABELS` 移除 `parallel`。
- [x] 2.2 更新 `channel-dialog.tsx`、`channels-card.tsx`、`delivery-detail-dialog.tsx`：表单只提供两态，旧并行通道保留迁移提示、历史 timeline 保留「历史并行」展示。
- [x] 2.3 修正 `README.md`、`AGENTS.md`、`web/README.md` 中把 `parallel` 描述为可用/队列降级模式的残留，并统一为旧并行只读迁移口径。

## 3. 验证

- [x] 3.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- [ ] 3.2 运行 `delivery_it` 与 `admin_it`，并在 `web/` 运行 `bun run typecheck`；检查文档无 `parallel` 可用模式漂移。