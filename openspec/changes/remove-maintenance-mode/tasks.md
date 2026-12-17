# Tasks

## 1. 移除维护模式实现

- [x] 1.1 从 `backend/src/config.rs` 删除 `maintenance_mode` 字段、`MAINTENANCE_MODE` 解析与相关测试。
- [x] 1.2 删除 `backend/src/api/mod.rs` 的 `maintenance_mw`，移除 `backend/src/main.rs` 中的 middleware 注册与启动日志字段。
- [x] 1.3 从 `WechatRuntime` 删除维护 `AtomicBool`、`with_maintenance`、`maintenance_mode`、`set_maintenance_mode` 及相关测试；`pollers_enabled` 只依赖 `AppMode`。
- [x] 1.4 移除 `backend/src/services/wechat/production.rs` 的维护状态读取与门控日志，更新 `backend/src/state.rs` 与 `backend/src/auth/sessions.rs` 的构造调用。

## 2. 测试与文档

- [x] 2.1 删除 `bootstrap_it.rs` 的维护模式专项测试与 `test_config_with_maintenance` 辅助，移除各集成测试 `Config` 构造中的 `maintenance_mode` 字段。
- [x] 2.2 从 `.env.example` 与 `README.md` 删除 `MAINTENANCE_MODE` 说明，将升级步骤改为由部署层停止入口或实例。

## 3. 验证

- [x] 3.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- [ ] 3.2 运行受影响的集成套件（Admin/QQBot/Bootstrap/Webhook/Delivery/Retention/Auth）并确认无文档残留引用。