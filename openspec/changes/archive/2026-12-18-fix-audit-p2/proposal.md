# Proposal

## Why

完成 P0 阻断修复与 P1 契约/漂移修复后，审计仍留下两类低优先级债务：一是被新实现取代或仅测试使用的死代码/遗留字段，二是大量未覆盖的边界测试与少量运维可观测性细节。它们不影响主流程正确性，但会持续误导维护者并让回归问题逃逸，需要单独成批清理。

## What Changes

- 清理已无生产调用的遗留实现与误导性注释：`queue::dedupe_key`（按 P1 裁决结果保留或删除）、`plugins::body_targets`、旧 `services/delivery/ingest.rs`、`recipients.keepalive_interval_seconds`、`wechat/token.rs` 未使用辅助函数、仅测试使用的绑定状态机/方法、`WechatClient::set_channel_version`、仅测试使用的微信账号登录状态机与旧注释。
- 补齐审计覆盖缺口对应的自动化测试：Webhook 各插件 HTTP 路径、自定义插件校验矩阵、请求体上限、拆分模式 503、适配器边界、队列过期与租约、数据保留 Markdown 清理、去标识化残留、认证分页/OAuth/Passkey/验证码边界、运行期设置加载与并发、静态资源与安全头、关停/启动进程级行为、CI 工作流判定脚本与前端可测逻辑。
- 修复剩余低优先级可观测性与文档细节：`PORT=0` 启动日志输出实际监听端口、API `/api` 精确路径缓存头边界、文档与注释与 P0/P1 最终实现保持一致。
- 不改变规格级行为；如发现需要调整规格，转交 P1 决策或单独 spec change。`.openspec.yaml` 设置 `skip_specs: true`。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。本次只为清理、测试补齐与小范围可观测性修正，不改变规格文本。

## Impact

- 后端：`backend/src/services/queue.rs`、`plugins/*`、`services/delivery/ingest.rs`、`services/wechat/*`、`services/retention.rs`、`config.rs`/`main.rs`、相关迁移与测试。
- 测试：`backend/tests/*` 与单元测试模块、CI 工作流校验脚本/用例。
- 前端：既有组件的静态检查/可测逻辑验证（不引入新测试依赖）。
- 文档：`README.md`、`AGENTS.md`、`web/README.md` 与代码注释中的遗留描述。
- 不涉及生产行为变更（除 P0/P1 未覆盖的极低风险日志/边界修正）。