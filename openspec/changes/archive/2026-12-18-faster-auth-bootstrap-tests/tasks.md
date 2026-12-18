# Tasks

## 1. 仅 debug 可用的 PBKDF2 测试轮数钩子

- [x] 1.1 在 `backend/src/auth/passwords.rs` 增加 `active_rounds()` 与 `#[cfg(debug_assertions)]` 的 `set_rounds_for_tests(rounds: u32)`（覆盖值限制 1..=DEFAULT_ROUNDS，0 表示默认）；`hash_password()` 改用 `active_rounds()`；`dummy_hash()` 取消 `OnceLock` 缓存，改为按当前轮数即时生成并补注释说明原因；在 `backend/src/auth/mod.rs` 按需重导出该测试入口（cfg 门控）。验证：`cargo check --all-features` 与 `cargo check --all-targets --all-features --release` 通过，且 release 下无测试入口泄漏。
- [x] 1.2 更新 `passwords.rs` 单元测试：`round_trip`、`wrong_password_fails`、`different_salts_produce_different_hashes`、`async_variants_match_sync`、`burn_password_does_not_panic` 开头调用 `set_rounds_for_tests(1_000)`；保留 `stored_format_is_pbkdf2_sha256_django_style` 的真实 `600_000` 轮计算；新增 `DEFAULT_ROUNDS == 600_000` 常量断言。验证：`cargo test --lib --all-features auth::passwords::tests` 全通过且耗时从约 49s 降到约 5s 以内。

## 2. `auth_it` 接入低轮数

- [x] 2.1 在 `backend/tests/auth_it.rs` 的测试进程初始化处（`test_pool()` 的 `MIGRATED` 初始化前或 `setup()` 开头，早于任何哈希调用）以 `#[cfg(debug_assertions)]` 包裹调用 `set_rounds_for_tests(1_000)`。验证：`cargo test --test auth_it --all-features -- --test-threads=1` 全部通过，并记录耗时（基线 110.85s，目标约 10s 量级）。
- [x] 2.2 确认测试断言未弱化（`hash_password_with` 显式轮数、`verify_password` 按存储轮数读取的用例不变），且 `cargo check --all-targets --all-features --release` 仍可编译（`cargo test --release` 构建下夹具跳过钩子）。

## 3. `bootstrap_it` 接入低轮数与迁移用例重建优化

- [x] 3.1 在 `backend/tests/bootstrap_it.rs` 的 `test_pool()` 开头以 `#[cfg(debug_assertions)]` 包裹调用 `set_rounds_for_tests(1_000)`。验证：`cargo test --test bootstrap_it --all-features -- --exact --test-threads=1 creates_admin_and_ignores_legacy_delivery_env` 与 `does_not_promote_without_matching_password` 通过且耗时从秒级降到毫秒级。
- [x] 3.2 将 `legacy_database_upgrade_maps_data_and_drops_legacy_schema`、`legacy_migration_aborts_on_unmapped_channel_without_cleanup`、`legacy_migration_aborts_on_unmapped_identity_without_cleanup` 合并为一个串行测试（场景间各自 `reset_to_pre_cleanup_schema` 隔离，全部断言与数据准备逐条保留，仅最后做一次 `restore_full_schema`），并更新文件头注释说明共享恢复策略。验证：合并后的用例可单独过滤运行通过，且随后运行 `migrated_database_has_delivery_schema_and_unique_versions` 仍通过。
- [x] 3.3 将 `drop_all_tables` 的逐表 `DROP TABLE` 改为单条多表 `DROP TABLE IF EXISTS`（保留 `FOREIGN_KEY_CHECKS` 开关与表名转义）；若双引擎行为不一致则回退逐表实现。验证：MariaDB 与 MySQL 上 `bootstrap_it` 全部通过。
- [x] 3.4 运行 `bootstrap_it` 全量并记录耗时（基线 100.83s，目标约 25s 以内），确认用例数由 27 变为 25 且零失败。

## 4. 全量门禁与回归确认

- [x] 4.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`，全部通过。
- [x] 4.2 运行 `cargo test --all-features --no-run` 确认所有测试目标（含未接入钩子的其余套件）编译通过；在可用的 MariaDB/MySQL 环境运行 `auth_it` 与 `bootstrap_it` 全量通过。
- [x] 4.3 汇总优化前后 `auth_it`、`bootstrap_it` 与 `passwords` 单测耗时对比，记录在变更交付说明中。

## Workflow follow-up

- 实现与门禁完成后归档本变更并验证主规格无变化。