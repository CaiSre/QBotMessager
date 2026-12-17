# Design

## Context

数据库 `channels.mode` 与 `delivery_legs.leg_role` 的 CHECK 仍允许 `parallel`，历史行可能继续存在，spec 要求它们停止新投递、保留历史 delivery/事件/时间线只读展示并提示迁移。当前 `ChannelMode::Parallel` 进入 domain 枚举后，`validate_accounts_and_mode`、`plan_delivery`、`plan_retry`、`validate_targets_strict` 与 `FromStr` 多处分支都要处理它，前端表单类型也通过 `Exclude<ChannelMode, "parallel">` 补丁式排除。

## Goals / Non-Goals

**Goals:**

- `ChannelMode` 只表示可执行的 `single` 与 `failover`。
- 历史 `parallel` 通道在读取与校验边界由独立 legacy 状态识别，只产生一个迁移错误。
- 历史并行 delivery 的聚合/时间线展示行为不变。
- 前端表单类型不再携带 `parallel`，历史存储值有独立类型。

**Non-Goals:**

- 不迁移或删除存量 `parallel` 通道，不收紧 DB CHECK（存量行仍需可读以完成迁移）。
- 不删除历史并行 delivery 的聚合展示（`aggregate_parallel_group` 作为读侧 adapter 保留）。
- 不修改规格行为。

## Decisions

1. **领域枚举封闭**：`ChannelMode` 删除 `Parallel`，`FromStr` 只接受 `single` / `failover`；解析请求中的 `parallel` 时返回与现状一致的迁移文案「parallel 模式已移除，请将通道显式迁移为 single 或 failover」。
2. **legacy 标记放在快照边界**：`ChannelSnapshot` 新增 `legacy_parallel: bool`（由 `snapshot` 加载器根据数据库 `mode == "parallel"` 设置）；`plan_delivery`、`plan_retry` 与 `validate_channel_configuration` 在入口统一检查并返回 `PlanError::ParallelModeRemoved`，其余 match 只保留两态。`Channel` 模型与 API 继续保留原始 `mode` 字符串用于只读展示。
3. **读侧 adapter 唯一保留**：`aggregate_group` 中多行且无 fallback 的情况仍调用 `aggregate_parallel_group`，将其重命名/注释为历史并行 adapter；不删除相关聚合测试。
4. **前端类型分离**：`ChannelMode = "single" | "failover"`；新增 `StoredChannelMode = ChannelMode | "parallel"` 用于 `Channel.mode` / 历史 delivery 展示。`CHANNEL_MODE_LABELS` 只含两态；迁移徽标与「历史并行」展示使用显式 legacy 判断，表单 `EditableChannelMode` 直接等于 `ChannelMode`。
5. **文档对齐实现**：README/AGENTS/web README 改为只描述 `single`/`failover` 为可用模式；并行仅作为旧通道只读迁移状态提及，队列降级描述去掉 `parallel`。

## Risks / Trade-offs

- [遗漏某处 `ChannelMode::Parallel` 引用] → 依赖编译器穷尽检查，删除后运行全量 check/clippy/unit tests 与相关集成套件。
- [历史并行 delivery 展示回归] → 保留聚合 adapter 与前端 `ROLE_LABELS.parallel`/「历史并行」徽标，运行现有 domain 单元测试与 `delivery_it`。
- [API `mode` 字段类型收窄导致前端读取历史值] → `Channel.mode` 使用 `StoredChannelMode`，后端仍返回原始字符串。

## Migration Plan

1. 修改 `domain.rs` 与快照加载器，更新 domain 单元测试。
2. 清理 `admin.rs` / `delivery.rs` 中的并行 match 与类型引用。
3. 调整前端类型与组件，运行 `bun run typecheck`。
4. 修正文档并运行后端检查、单元测试与 `delivery_it`、`admin_it`。

## Open Questions

None.