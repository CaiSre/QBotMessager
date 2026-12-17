# Proposal

## Why

`backend/src/api/admin.rs` 约 3400 行，混合通道、插件、自定义插件、审计、用户与邀请码、OAuth 提供方、运行期设置、告警、统计以及内嵌 TZif 时区解析器；通道配置校验与事务写入也直接写在 HTTP handler 中。修改任何一个领域都需要在单个大文件里导航并跨领域复用私有 helper，locality 很差，规则难以通过 module interface 测试。

## What Changes

- 将 `api/admin.rs` 拆为 `api/admin/mod.rs` 与按领域划分的子 module（通道、插件、审计、用户与邀请码、OAuth、运行期设置、统计；告警按实际归属并入用户或独立子 module），`mod.rs` 只保留路由注册与共享请求辅助。
- 将通道配置校验与目标事务写入从 HTTP handler 移入 `services/delivery/channel_admin.rs`，由 handler 调用深 module；错误映射保持现有 HTTP 状态码与中文文案。
- 将 `admin.rs` 内嵌的 TZif 时区解析器与本地日期/午夜换算移入 `services/timezone.rs`（含原有单元测试），统计 handler 只调用其 interface。
- 不改变路由路径、鉴权 middleware、请求/响应 JSON 字段、错误文案、审计事件与数据库行为。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。纯内部重构，对外 HTTP 契约与持久化行为不变。

## Impact

- 后端：`backend/src/api/admin.rs` 拆分为目录 module；`backend/src/services/delivery/channel_admin.rs` 新增；`backend/src/services/timezone.rs` 新增；`backend/src/api/mod.rs` 路由注册路径调整。
- 测试：既有单元测试随 module 移动；不改变集成测试断言。