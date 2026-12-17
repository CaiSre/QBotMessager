# Design

## Context

`admin.rs` 的职责已经按注释区块聚集（通道、插件、自定义插件、审计、告警、用户/邀请、OAuth、设置、统计与时区工具），但全部位于同一文件，共享大量私有结构体与 helper。`validate_channel_configuration_input` 与 `insert_channel_configuration` 包含完整的快照构建、owner 校验、模式/目标校验与多表事务写入，却被 HTTP handler 直接拥有。

## Goals / Non-Goals

**Goals:**

- 按领域拆分 `admin.rs`，让每个领域的 handler 与 DTO 落在同一 module，admin 根 module 只做路由注册与共享参数辅助。
- 让通道配置校验/写入成为一个可独立测试的 deep module interface。
- 把 TZif 解析与本地时间换算从 HTTP 层移到服务 module，并保留其全部单元测试。

**Non-Goals:**

- 不改动任何 HTTP 路由、鉴权、请求/响应字段、错误文案、审计动作或事务边界。
- 不移动 OAuth、设置、插件的数据库查询实现；它们保持在现有 queries/services 中，由拆分后的领域 module 调用。
- 不修改前端。

## Decisions

1. **目录 module 而非继续单文件**：将 `backend/src/api/admin.rs` 改为 `backend/src/api/admin/mod.rs`，新增 `channels.rs`、`plugins.rs`、`audit.rs`、`users.rs`、`oauth.rs`、`settings.rs`、`stats.rs`（告警等按实际 handler 归属放入 `users.rs` 或独立子 module；不再有 `/api/logs` 处理器）；`configure` 在 `mod.rs` 中注册各 module 的 handler。
2. **通道规则下沉到深 module**：`services/delivery/channel_admin.rs` 暴露 `validate_channel_configuration_input` 与 `insert_channel_configuration`（或等价命名），handler 只做 JSON 解析、owner 上下文获取与响应映射；错误 `PlanError -> AppError` 映射随 module 一起移动。
3. **共享辅助保持可见性最小**：`audit_tx`、`owned_channel`、`isoformat`、参数解析、`json_config` 等放入合适的共享子 module 或 `mod.rs`，仅 `pub(crate)` 暴露给同目录子 module。
4. **时区解析独立**：新增 `services/timezone.rs`，暴露 `local_date`、`local_midnight_utc` 等函数；`stats.rs` 只依赖该 interface。TZif 解析测试随 module 移动，确保不依赖宿主机 tzdata 的测试策略不变。

## Risks / Trade-offs

- [大文件机械移动可能遗漏可见性/导入] → 分步移动并在每一步运行 `cargo check --all-targets --all-features`，最后运行 clippy 与单元测试。
- [响应/错误行为漂移] → 保持函数体逐字迁移，除路径与 `pub(crate)` 调整外不改逻辑；集成测试验证行为不变。

## Migration Plan

1. 先移动 TZif/时区函数到 `services/timezone.rs` 并运行其单元测试。
2. 把通道配置校验与事务写入移到 `services/delivery/channel_admin.rs`。
3. 按领域拆出 `api/admin/*.rs`，保留 `configure` 路由注册与既有 URL。
4. 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features` 与 `admin_it`。

## Open Questions

None.