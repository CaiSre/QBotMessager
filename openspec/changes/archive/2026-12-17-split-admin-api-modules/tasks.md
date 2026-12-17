# Tasks

## 1. 时区解析独立

- [x] 1.1 新增 `backend/src/services/timezone.rs`，把 `timezone_offset`、`local_offset`、`valid_zone_name`、`local_date`、`local_midnight_utc`、`local_midnight_utc_with`、`parse_tzif` 及对应单元测试从 `api/admin.rs` 移入。
- [x] 1.2 在 `backend/src/services/mod.rs` 注册 `timezone` module，`api/admin` 统计 handler 改为调用其 interface。

## 2. 通道规则下沉

- [x] 2.1 将 `validate_channel_configuration_input`、`ValidatedChannelConfiguration`、`ValidatedChannelTarget`、`insert_channel_configuration`、`plan_error` 等通道配置校验与事务写入移入 `backend/src/services/delivery/channel_admin.rs`，并在 `services/delivery/mod.rs` 暴露所需 interface。
- [x] 2.2 通道 handler 改为调用 `channel_admin` interface，保持响应字段、错误码与中文文案不变。

## 3. 拆分 admin module

- [x] 3.1 将 `backend/src/api/admin.rs` 改为 `backend/src/api/admin/mod.rs`，按领域拆出 `channels.rs`、`plugins.rs`、`audit.rs`、`users.rs`（含告警或独立告警子 module）、`oauth.rs`、`settings.rs`、`stats.rs`，共享辅助集中到 `mod.rs` 或小型共享 module。
- [x] 3.2 `mod.rs` 的 `configure` 保持既有路由注册顺序与鉴权 middleware，确认所有 handler 路径不变。
- [x] 3.3 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- [x] 3.4 运行 `admin_it` 集成套件并确认文档/注释无残留对旧单文件的错误描述。