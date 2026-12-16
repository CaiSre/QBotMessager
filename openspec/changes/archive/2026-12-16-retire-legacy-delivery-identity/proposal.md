# Proposal

## Why

投递体系已经稳定运行，但 `bot_profiles`、`qq_bind_sessions` 与 `delivery_accounts` / `recipients` / `recipient_bindings` 两套身份实现仍在同时存在。旧映射列、旧回调回退和旧管理入口迫使回调、worker、去标识化与插件计数持续读取两套模型，且 `channel_counts_for_owner` 仍通过 `bot_profiles` JOIN，导致新通道在普通用户视角被漏算。

## What Changes

- **BREAKING** 将一个一次性、fail-closed 的 legacy 身份迁移放在应用接受写流量之前；迁移完成并通过校验后，删除 `bot_profiles`、`qq_bind_sessions`、`channels.bot_profile_id`、`delivery_accounts.legacy_bot_profile_id`、`recipients.legacy_identity_hash`，以及 `push_logs.bot_profile_id` 及其外键。
- **BREAKING** 废弃 `QQ_APPID`、`QQ_APP_SECRET`、`OPENID` 启动导入语义；管理员登录后在控制台创建投递账号与逻辑接收人。
- **BREAKING** 删除 `/api/bot-profiles`、旧 `/api/bot-profiles/{id}/bind-codes` 入口及 QQ 回调中的旧 `qq_bind` 回退；保留并复用新的接收人绑定码流程和 QQ 签名辅助实现。
- 把投递账号、逻辑接收人、绑定与 provider 身份查询的生命周期收进现有 `services/delivery` module；HTTP、QQ 回调与引导代码只做请求映射。
- 修复普通用户插件通道计数，按 `channels.owner_user_id` 统计，不再依赖旧机器人 JOIN。
- 不提供旧 schema 或旧二进制的回滚路径；删除回填完成标记、旧身份查询、旧绑定状态机及只验证双轨行为的测试，改用新 interface 的持久化与端到端用例。

## Capabilities

### New Capabilities

无。身份、绑定与投递账号行为已由现有 capability 承载；本次是要求变更与实现收束。

### Modified Capabilities

- `access-control`: 从登录即可访问的资源中移除 `/api/bot-profiles`，旧入口不再存在。
- `service-runtime`: 移除 `QQ_APPID` / `QQ_APP_SECRET` / `OPENID` 的首次导入要求，并定义一次性 legacy 身份迁移与 fail-closed 启动行为。
- `bot-channel-admin`: QQ 回调与绑定只使用投递账号、逻辑接收人与接收人绑定会话；不再接受或回退到 `bot_profiles` / `qq_bind_sessions`。
- `data-retention`: 去标识化不再处理旧机器人标识；历史投递与兼容日志只保留 delivery 关联并清除平台身份。

## Impact

- 后端：`backend/src/bootstrap.rs`、`config.rs`、`main.rs`、`api/admin.rs`、`api/delivery.rs`、`api/qqbot.rs`、`db/backfill.rs`、`db/models.rs`、`db/queries.rs`、`services/qq_bind.rs`、`services/delivery/*`、`services/delivery/runner.rs`、`services/delivery/deidentify.rs`、相关迁移与集成测试。
- 前端：移除 `Channel.bot_profile_id` 类型残留；控制台继续使用现有投递中心界面，不新增旧入口。
- 数据：一次性身份迁移是单向依赖；迁移通过后删除旧表与列，后续版本不再读取或写入旧身份。
- 文档与运维：更新 `README.md` 中的环境变量、legacy 入口、升级与回滚说明；部署流程需在切换新版本前完成备份与迁移检查。
