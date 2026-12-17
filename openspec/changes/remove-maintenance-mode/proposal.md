# Proposal

## Why

`MAINTENANCE_MODE` 是为已归档的微信 iLink 数据迁移窗口引入的一次性开关，却仍横跨配置、HTTP middleware、微信 runtime、服务监督任务与 8 组测试构造器，形成与 `APP_MODE` 平行的第三个运行状态。当前 spec 已无相关要求，`set_maintenance_mode` 仅被测试调用，且 `/qqbot/callback` 不在 middleware 拦截范围内，该状态本身并不完整。

## What Changes

- 移除 `MAINTENANCE_MODE` 环境变量与 `Config.maintenance_mode` 字段及解析。
- 移除 `api::maintenance_mw` 与 `main.rs` 的 middleware 注册；Webhook 与写接口不再返回「系统维护中」503。
- 移除 `WechatRuntime` 的 `AtomicBool`、`with_maintenance`、`maintenance_mode()`、`set_maintenance_mode()` 以及 poller 启动条件中的维护判断；移除 `WechatSupervisor` 的维护门控与日志字段。
- 更新 `AppState` 构造、各集成测试的 `Config` 构造与维护模式专项测试；删除 `.env.example` 与 `README.md` 中的维护开关说明，迁移期停写由部署层停止入口或停止实例承担。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。现行 specs 不包含维护模式要求；历史归档设计中的迁移演练记录不作为现行行为契约。

## Impact

- 后端：`backend/src/config.rs`、`backend/src/api/mod.rs`、`backend/src/main.rs`、`backend/src/state.rs`、`backend/src/services/wechat/runtime.rs`、`backend/src/services/wechat/production.rs`、`backend/src/auth/sessions.rs` 及 `backend/tests/*.rs` 中的测试配置构造。
- 文档：`.env.example`、`README.md` 的环境变量表与升级步骤。