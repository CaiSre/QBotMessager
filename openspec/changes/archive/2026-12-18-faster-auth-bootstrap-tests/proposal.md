# Proposal

## Why

`auth_it` 与 `bootstrap_it` 在当前 debug 测试构建下分别耗时约 111 秒与 101 秒（本机 MariaDB 实测），是后端集成测试最慢的两个套件。根因不是业务逻辑或数据库，而是生产代码默认的 PBKDF2-HMAC-SHA256 600000 轮在未优化构建下单次约 3 秒：两个套件通过生产路径共触发约 60 次 600k 轮派生/校验（注册、发码、改密、未知账号 burn、`insert_user` 与 `bootstrap::run` 提升校验），其中 `auth_it` 约 94% 的时间花在这里；`bootstrap_it` 约 80% 的时间花在这里，其余大部分来自三个 legacy 迁移用例之间重复的整库 drop 与全量迁移重建（约 16 秒）。测试变慢直接拖慢本地反馈与 CI 的 `backend-it` 门禁。

## What Changes

- 新增仅 debug 构建可用的 PBKDF2 轮数测试覆盖入口（`#[cfg(debug_assertions)]`），默认值仍为 600000 轮，release 构建不包含该入口；`dummy_hash` 计时均衡哈希随当前默认轮数生成，避免缓存固化高轮数。
- `auth_it` 与 `bootstrap_it` 的测试夹具在进程初始化时把默认 PBKDF2 轮数降为 1000 轮，使所有经由生产代码路径的哈希、校验与 burn 在测试中快速执行；显式 `hash_password_with(..., rounds)` 与按存储哈希读取轮数的语义保持不变。
- 清理 `bootstrap_it` 中三个 legacy 迁移用例之间的重复整库重建：将三个场景（升级成功、unmapped channel 中止、unmapped identity 中止）合并为一个串行测试，共享最后一次完整恢复；并把 `drop_all_tables` 的逐表 `DROP TABLE` 合并为单条多表语句以减少 DDL 往返（以 MySQL/MariaDB 实测为准）。
- 保持所有既有断言、错误路径与数据校验不变；不改变生产默认轮数、HTTP/API、数据库 schema/行为、CI 配置或前端。
- 本次为测试基础设施与性能调整，不涉及可观测行为变化，在 `.openspec.yaml` 中设置 `skip_specs: true`。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。生产行为与 `openspec/specs/` 中的既有要求不变（`account-auth` 的“默认 600000 轮”仍成立）。

## Impact

- 后端：`backend/src/auth/passwords.rs`（测试轮数覆盖与 `dummy_hash`）、`backend/src/auth/mod.rs`（按需导出）；`backend/tests/auth_it.rs`、`backend/tests/bootstrap_it.rs`、可能 `backend/tests/common/mod.rs`（共享测试辅助）。
- 不涉及新增依赖、数据库迁移、API 契约、前端或 `.github/workflows/` 改动。
- 验证使用既有单元测试与 `auth_it`、`bootstrap_it` 集成套件，并记录优化前后耗时。