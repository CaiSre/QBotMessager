# Proposal

## Why

QBotMessager 已有完整的控制面实现，但 OpenSpec 的 `specs/` 仍为空。没有基线规格，后续变更缺少 delta 参照，文档与代码的漂移也无法被稳定识别。本变更把当前控制面行为固化为初始能力规格，不改变运行时行为。

## What Changes

- 新增 6 个控制面能力规格：认证、账号生命周期、管理治理、运行设置、控制台、平台运维。
- 规格以现有代码和集成测试为事实来源，需求正文附关键实现路径。
- 修正 `CLAUDE.md` 中已核实的文档漂移：31 项运行设置、任一目标可重试即整体重排、worker 绑定回环健康端口、自定义插件默认签名并支持 token-only、step-up 的实际覆盖范围。
- 不修改任何业务代码、API、数据库 schema、依赖或部署配置。

## Capabilities

### New Capabilities

- `user-authentication`: 密码、OAuth2、通行密钥登录、会话 Cookie 与 step-up 时间窗。
- `account-lifecycle`: 邀请码注册、邮箱验证码、密码/邮箱变更与初始管理员引导。
- `admin-governance`: 超管角色、资源隔离、用户/邀请码/OAuth 提供方管理与审计。
- `runtime-settings`: 31 项数据库运行设置、环境变量首次导入、校验与生效方式。
- `web-console`: 静态导出控制台的页面、交互、主题、可访问性与统一状态。
- `platform-operations`: 启动配置、Fernet 加密、迁移、静态托管、安全头、健康探针与容器基线。

### Modified Capabilities

- 无。

## Impact

- 文档与规格：`openspec/changes/baseline-control-plane/`、归档后的 `openspec/specs/`、`CLAUDE.md`。
- 运行时：无变化。
- 证据来源：`backend/src/auth/`、`backend/src/api/`、`backend/src/services/`、`backend/src/config.rs`、`backend/src/crypto.rs`、`backend/src/web.rs`、`backend/tests/`、`web/`。

## Known Documentation Drift

- `CLAUDE.md` 原写 32 项运行设置，代码 `CATALOG` 为 31 项。
- `CLAUDE.md` 原写“只有全部失败都可重试才整体重试”，代码为任一目标可重试即整体重排。
- `CLAUDE.md` 原写 worker 不绑定端口，代码绑定回环健康端口。
- `CLAUDE.md` 原写自定义插件“首版不做签名校验”，代码默认签名并支持 token-only。
- `CLAUDE.md` 原写“高风险账号操作”统一 step-up，代码对不同操作使用 step-up 或当前密码校验。
