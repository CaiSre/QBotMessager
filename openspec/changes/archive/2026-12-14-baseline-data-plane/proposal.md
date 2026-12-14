# Proposal

## Why

数据面覆盖 Webhook 入站、平台消息转换、QQ 推送与 MySQL 队列，已有成熟实现但没有基线规格。后续调整插件契约、重试语义或分片拓扑时，缺少可对照的行为契约。本变更把当前数据面行为固化为初始能力规格，不改变运行时行为。

## What Changes

- 新增 5 个数据面能力规格：Webhook 入站、自定义插件、消息转换、QQ 推送、队列与运行时。
- 规格以现有代码和集成测试为事实来源，需求正文附关键实现路径。
- 不修改任何业务代码、API、数据库 schema、依赖或部署配置。

## Capabilities

### New Capabilities

- `webhook-ingress`: 插件契约、统一入站流程、内置插件、凭据生命周期、去重与错误响应。
- `custom-inbound-plugins`: 自定义插件定义、CRUD、热加载、签名/token-only 与字段映射。
- `message-transformation`: 平台适配器、统一消息模型、QQ 渲染、清洗、长度限制与目标解析。
- `qq-push-delivery`: token 缓存、账号级频控、退避重试、逐目标审计与扫码绑定。
- `push-queue-runtime`: 入队容量、任务幂等、worker、分片拓扑、进程模式、健康与保留。

### Modified Capabilities

- 无。

## Impact

- 文档与规格：`openspec/changes/baseline-data-plane/`、归档后的 `openspec/specs/`。
- 运行时：无变化。
- 证据来源：`backend/src/plugins/`、`backend/src/adapters/`、`backend/src/api/webhook.rs`、`backend/src/services/push.rs`、`backend/src/services/qq.rs`、`backend/src/services/queue.rs`、`backend/src/worker.rs`、`backend/tests/`。

## Known Documentation Drift

- README 称 `PUBLIC_BASE_URL` 为空时按请求头推导，代码返回空前缀或相对路径，避免信任可伪造的 Host。
- README 称 worker 不绑定端口，代码绑定回环健康端口；准确说法是不绑定业务 HTTP 端口。
- README 仍列出 `LOG_LEVEL`，代码已移除该运行设置。
- 投递去重是有限窗口：任务完成态受每小时 vacuum 影响，`sent_guards` TTL 为 900 秒，同步占位 TTL 为 300 秒。
- 多 Web 副本的 `PUSH_QUEUE_MAX` 与频控均为进程内闸门，无法严格保证全局一致。
