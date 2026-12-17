# Tasks

## 1. 一次性身份迁移与 schema 退役

- [ ] 1.1 在 `backend/src/db/mod.rs` 增加 cleanup migration 版本边界，把内嵌迁移拆成 cleanup 前后两段，并确保两段共用 `_qbot_migrations`；用 `cargo test --lib db::tests` 验证迁移集合完整且有序。
- [ ] 1.2 将 `backend/src/db/backfill.rs` 改为一次性 legacy 身份迁移 adapter：检测旧表/旧列是否存在，映射剩余 `bot_profiles`、默认 openid、通道目标与 `push_logs` 关联，丢弃 `qq_bind_sessions`，核对数量与唯一性，不一致时中止启动且不执行后续 DDL；用迁移集成测试覆盖完整迁移、重复执行和不一致 fail-closed。
- [ ] 1.3 新增 cleanup 迁移，依次移除 `push_logs.bot_profile_id`、`channels.bot_profile_id`、`delivery_accounts.legacy_bot_profile_id`、`recipients.legacy_identity_hash` 及各自外键/唯一键/索引，再删除 `qq_bind_sessions` 与 `bot_profiles`，并清理旧回填标记；不得改写历史迁移文件，用 MySQL/MariaDB 迁移测试验证新库和旧库升级均得到新 schema。
- [ ] 1.4 更新 `README.md` 的升级与回滚段落，明确一次性 fail-closed 迁移、无原地回滚和冷备份边界；人工核对迁移步骤与代码中的阶段顺序一致。

## 2. 收拢投递身份实现

- [ ] 2.1 在 `backend/src/services/delivery` 内建立账户/接收人/绑定生命周期的 deep module：统一 owner 校验、事务边界、QQ/微信凭据加密、账号引用检查和令牌缓存失效；用 `admin_it` 与 `delivery_it` 覆盖账号、接收人和绑定不变量。
- [ ] 2.2 把绑定会话创建/消费、启用 QQ/微信 provider 身份查询移入同一 module，HTTP 与 `api/qqbot.rs` 不直接拼装身份 SQL；用 `delivery_it` 和 `qqbot_it` 验证绑定码、跨账号拒绝与幂等。
- [ ] 2.3 让 `api/delivery.rs`、`api/admin.rs`、`api/qqbot.rs` 只做请求映射并调用新 module；删除重复的 `owned_account` / `owned_recipient` 式查询路径和旧身份分支，用相关集成套件证明响应与归属行为不变。
- [ ] 2.4 从 `ChannelRuntimeState` 读取 `channels.owner_user_id`，让 runner 直接校验通道归属；把 `queries::plugins::channel_counts_for_owner` 改为按 `channels.owner_user_id` 计数；用单元测试或 `admin_it` 覆盖多通道与新通道计数。
- [ ] 2.5 从模型、查询、runner、去标识化和测试中移除 `legacy_bot_profile_id`、`legacy_identity_hash`、`bot_profile_id`、`qq_bind_sessions`、旧默认 openid 合并及 `push_logs.bot_profile_id` 引用；用 `cargo test --lib --all-features` 与 `admin_it` 验证编译和行为。

## 3. 清理旧入口、QQ 回调与环境变量引导

- [ ] 3.1 从 `backend/src/config.rs` 移除 `QQ_APPID`、`QQ_APP_SECRET`、`OPENID` 字段和 `load_openids`，把 `bootstrap.rs` 收缩为仅创建/提升管理员；用 config 单测和 `bootstrap_it` 验证旧环境变量不创建投递账号、接收人、绑定或通道。
- [ ] 3.2 删除 `/api/bot-profiles`、旧 `/api/bot-profiles/{id}/bind-codes` 路由与处理器，移除通道创建/更新/列表中的 `bot_profile_id` 字段和前端类型残留；用 `admin_it` 验证旧入口返回通用 404，并在 `web/` 运行 `bun run typecheck`。
- [ ] 3.3 改造 `api/qqbot.rs`，回调验证和绑定只读取启用的 QQ 投递账号、接收人绑定会话与 `consume_recipient_bind_code`；删除旧 `qq_bind` 状态机与默认目标回退，保留并复用 Ed25519 签名和绑定码解析辅助；用 `qqbot_it` 覆盖验证、好友添加、私聊绑定码和跨账号拒绝。
- [ ] 3.4 更新 `README.md` 的环境变量、legacy 入口、首次引导和 QQ 绑定说明，删除 `QQ_APPID` / `QQ_APP_SECRET` / `OPENID` 与 `/api/bot-profiles` 的使用说明；用 `rg` 检查 `README.md` 不再引用已删除入口和环境变量。

## 4. 集成验证

- [ ] 4.1 运行 `cargo fmt --all --check` 与 `cargo clippy --all-targets --all-features -- -D warnings`，确认本次改动无新告警。
- [ ] 4.2 运行 `cargo test --lib --all-features`，确认迁移、身份、回调、计数和 bootstrap 单元测试通过。
- [ ] 4.3 使用 MySQL 8.4 与 MariaDB 11.8 准备八个测试库，运行 `bootstrap_it`、`admin_it`、`qqbot_it`、`delivery_it`，确认迁移、fail-closed、旧入口 404、回调绑定和 owner 隔离通过；无法连接数据库时记录未验证范围与剩余风险。
- [ ] 4.4 在 `backend/src`、`web` 与 `README.md` 检查运行期引用，确认不再出现 `/api/bot-profiles`、`legacy_bot_profile_id`、`legacy_identity_hash`、`qq_bind_sessions` 或运行期 `bot_profile_id` 读取。

## Workflow follow-up

- 实现完成后运行 OpenSpec 验证，确认所有 delta 与当前实现一致，再按项目流程归档变更。
