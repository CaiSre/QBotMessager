# Design

## Context

`MAINTENANCE_MODE` 在 `config.rs` 解析后传入 `WechatRuntime` 与 HTTP middleware。它声称在迁移窗口阻止 webhook、写 API 与微信 poller，但 `/qqbot/callback` 不在拦截范围，而且所有相关迁移文档已归档。当前没有运行期管理接口或环境变量之外的使用方式。

## Goals / Non-Goals

**Goals:**

- 删除维护模式的全部运行期实现、配置、测试参数与文档说明。
- 保持 `APP_MODE=all|web|worker` 语义不变。

**Non-Goals:**

- 不新增替代的只读或停写开关。
- 不改变健康检查、静态资源与 QQ 回调的行为。

## Decisions

1. **停写交给部署层**：迁移窗口的对外停写通过反向代理下线、停止 `all`/`web` 实例或摘除流量完成，不在应用内保留第三个运行状态。
2. **直接删除而非保留废弃字段**：`Config` 不再解析 `MAINTENANCE_MODE`；即使环境存在该变量也被忽略，避免静默半启用。
3. **同步收缩微信 runtime interface**：`WechatRuntime::pollers_enabled` 只依据 `AppMode`；`with_maintenance`、`maintenance_mode`、`set_maintenance_mode` 全部删除。
4. **顶层 middleware 移除**：`api::maintenance_mw` 及 `main.rs` 的 `wrap` 调用删除，错误响应只保留鉴权与路由既有分支。

## Risks / Trade-offs

- [运维脚本仍设置 `MAINTENANCE_MODE`] → 变量被忽略，升级后不再阻止写请求；README 与 `.env.example` 明确停写应通过部署层完成。
- [测试直接调用 `maintenance_mw` 或 `set_maintenance_mode`] → 删除相关专项测试，并去掉各套件 `Config` 中的 `maintenance_mode` 字段。

## Migration Plan

1. 删除配置、middleware、runtime 与 supervisor 中的维护实现。
2. 更新测试构造器与文档。
3. 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features` 及受影响的集成套件。

## Open Questions

None.