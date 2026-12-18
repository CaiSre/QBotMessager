# Design

## Context

动机与实测数据见 `proposal.md`。与本设计相关的现状：

- `backend/src/auth/passwords.rs`
  - `hash_password()` 固定用 `DEFAULT_ROUNDS = 600_000` 调 `hash_password_with`；`hash_password_with(password, salt, rounds)` 是显式轮数的确定性变体，已被 `auth_it`/`admin_it` 的夹具用于构造 1000 轮的测试账号。
  - `verify_password()` 从存储哈希字符串读取轮数（上限 `VERIFY_ROUNDS_MAX`）；生产路径的 `verify_password_async`、`hash_password_async`、`burn_password_async` 都经 `HASH_GATE`（并发 4）与 `spawn_blocking` 调用同步版本。
  - `dummy_hash()` 用 `OnceLock` 缓存一个按 `DEFAULT_ROUNDS` 生成的哑元哈希，供未知/无密码账号的 `burn_password` 做等价耗时。
  - `auth/mod.rs` 以 `pub mod passwords` 暴露模块并重导出若干符号。
- 两个集成套件都会经生产代码路径触发默认轮数：`auth_it` 注册/发码/改密/重置/登录 burn；`bootstrap_it` 的 `insert_user` 直接调 `hash_password_async`，`bootstrap::run` 新建超管调 `hash_password_async`、提升既有账号调 `verify_password_async`。
- 在 debug（未优化）构建下 600k 轮派生单次约 3s；`--test-threads=1` 实测 `auth_it` 110.85s、`bootstrap_it` 100.83s。同一套件在测试 profile 加 `opt-level=2` 后分别为 7.25s 与 21.01s。
- `backend/tests/bootstrap_it.rs`
  - `drop_all_tables` 逐表执行 `DROP TABLE IF EXISTS`（当前 schema 约 38 张表）。
  - 三个 legacy 迁移用例各自以 `reset_to_pre_cleanup_schema`（drop 全部表 + `migrator(version).run_to(PRE_CLEANUP_MIGRATION_VERSION)`）开始、以 `restore_full_schema`（drop 全部表 + `run_migrations` + `install_builtins`）结束；串行执行时相邻用例之间的 restore 会被下一次 reset 立刻丢弃。`opt-level=2` 下三个用例合计 16.35s（单个约 5.3-5.6s）。
  - 之后的 `migrated_database_has_delivery_schema_and_unique_versions` 与 `migration_lock_serializes_concurrent_startup` 依赖完整 schema，因此不能简单去掉 restore 而依赖测试顺序。

## Goals / Non-Goals

**Goals:**

- 让两个套件在默认 `cargo test`（debug）构建下显著加速：`auth_it` 目标降到约 10s 量级，`bootstrap_it` 目标降到约 25s 以内（含迁移用例结构优化）。
- 保持生产默认 PBKDF2 轮数 600000、哈希格式与校验语义完全不变；release 构建不暴露任何测试覆盖入口。
- 保留所有既有断言与覆盖（包括至少一次真实 600000 轮派生路径的单元测试），并保持 `bootstrap_it` 合并后的用例可单独用过滤器运行。
- 不改变编译 profile 与 CI 工作流。

**Non-Goals:**

- 不改 `[profile.test] opt-level` 或任何 Cargo profile（实测运行收益大但编译代价高，且影响全局）。
- 不把低轮数钩子接到其余六个集成套件（可后续复用，本次不扩大范围）。
- 不改 `auth_it` 的全局串行锁，不改动 `bootstrap_it` 的进程级测试，不改数据库 schema 查询语义、不改前端与 CI。
- 不改 `openspec/specs/` 文本（`skip_specs: true`）。

## Decisions

1. **用仅 debug 构建存在的进程内轮数覆盖，而不是 Cargo profile 或环境变量**
   - 在 `passwords.rs` 增加 `active_rounds()`：release 直接返回 `DEFAULT_ROUNDS`；debug 构建读取一个 `AtomicU32`（0 表示未覆盖，否则用覆盖值）。`hash_password()` 与 `dummy_hash()` 使用 `active_rounds()`；`hash_password_with` 与 `verify_password` 保持原样。
   - 暴露 `#[cfg(debug_assertions)] pub fn set_rounds_for_tests(rounds: u32)`（`auth/mod.rs` 可按需重导出，或测试直接走 `auth::passwords::`），将覆盖值限制在 `1..=DEFAULT_ROUNDS`（非法值 panic，避免 0/超大轮数导致测试失真）。
   - `dummy_hash()` 取消 `OnceLock` 缓存，改为按当前 `active_rounds()` 即时生成哑元哈希字符串再校验。生成 salt 与格式化的开销相对一次 PBKDF2 可忽略，且避免“setter 调用前先 burn 会固化 600k 缓存”的陷阱。
   - 测试夹具在进程初始化处调用 `set_rounds_for_tests(1_000)`：`auth_it` 放在 `test_pool()` 的 `OnceCell` 初始化前或 `setup()` 开头，`bootstrap_it` 放在 `test_pool()` 开头；调用用 `#[cfg(debug_assertions)]` 包裹，保证 `cargo test --release` 仍可编译（release 测试退回默认轮数）。
   - 子进程测试 `SpawnedProcess::spawn` 使用 `.env_clear()` 且不设置引导管理员密码，子进程二进制不调用钩子，保持生产默认轮数，不受影响。
   - 备选与取舍：
     - `[profile.test] opt-level=2`：运行 212s→28s，但冷编译 72s→约 199s，`auth_it.rs` opt2 单文件约 85s，CI 每次改测试源码都要付这份编译代价；不采用。
     - 只对 `pbkdf2`/`sha2`/`hmac` 依赖开 `opt-level=3`：实测单测 49.36s→30.53s，因为 `pbkdf2_hmac::<Sha256>` 的单态化在 `qbotmessager` crate 内；不采用。
     - 环境变量控制轮数：隐式、易被本地调试误设或被继承；显式钩子只在 debug 构建存在且由夹具调用，更可控。

2. **同步更新 `passwords.rs` 单元测试，避免 `cargo test --lib` 仍被 600k 拖慢**
   - 在 `round_trip`、`wrong_password_fails`、`different_salts_produce_different_hashes`、`async_variants_match_sync`、`burn_password_does_not_panic` 开头调用 `set_rounds_for_tests(1_000)`（幂等，多个测试并行设置同值无冲突）。
   - 保留 `stored_format_is_pbkdf2_sha256_django_style` 的显式 `600_000` 轮计算，作为默认轮数的真实派生覆盖（debug 下约 3s）；`rounds_are_read_from_stored_hash` 继续用显式 1_000 轮。
   - 新增不执行计算的常量断言测试 `default_rounds_is_600000`，或在已有格式测试中断言 `DEFAULT_ROUNDS == 600_000`，防止默认轮数被误改。

3. **合并三个 legacy 迁移场景并保留全部断言**
   - 将 `legacy_database_upgrade_maps_data_and_drops_legacy_schema`、`legacy_migration_aborts_on_unmapped_channel_without_cleanup`、`legacy_migration_aborts_on_unmapped_identity_without_cleanup` 合并为一个测试函数（例如 `legacy_identity_migration_scenarios`）：开头一次 `reset_to_pre_cleanup_schema`，场景 1 结束后再 `reset_to_pre_cleanup_schema` 进入场景 2，场景 2 结束后再 reset 进入场景 3，最后只做一次 `restore_full_schema`。
   - 每个场景原有准备代码、`reset`/insert 逻辑与所有断言逐条保留（场景之间仍按现状清理数据表），差别只在共享最后一次恢复。测试从 27 个变为 25 个（减少两个用例入口），任一单场景失败仍可由断言消息定位。
   - 合并后的用例自己完成前置 reset 与收尾 restore，因此 `cargo test --test bootstrap_it <name>` 单独运行可用，且测试结束后 schema 保持完整，不影响后续用例。
   - 备选：保留三个独立用例、删掉结尾 restore 而依赖执行顺序——libtest 顺序与 `TEST_LOCK` 竞争不可靠且过滤单跑会留坏 schema；不采用。把三个用例保留但只把 restore 挪到共享 teardown 需要全局的“迁移组”协调，复杂度更高；不采用。

4. **`drop_all_tables` 用单条多表 `DROP TABLE`**
   - 把查到的表名转义后拼成一条 `DROP TABLE IF EXISTS \`a\`, \`b\`, ...` 执行（仍先 `SET FOREIGN_KEY_CHECKS = 0`，结束后恢复为 1），替代逐表循环。
   - MySQL/MariaDB 均支持多表 `DROP TABLE IF EXISTS`；语句长度（约 38 个表名）远低于 `max_allowed_packet`。若双引擎实测发现差异则回退为逐表实现并保留合并迁移用例的收益。
   - 备选：`DROP DATABASE`/`CREATE DATABASE` 需要数据库级权限且会断开现有连接，CI 的 `qbotmessager` 账号仅有各测试库的 `ALL PRIVILEGES`；不采用。

5. **`insert_user` 保持使用 `hash_password_async`**
   - 轮数钩子生效后 `insert_user` 与 `bootstrap::run` 的哈希/校验都会走 1_000 轮，无需把 `insert_user` 改成 `hash_password_with`；保留它对“生产哈希入口在测试中可走通”的覆盖。

## Risks / Trade-offs

- [测试不再以 600000 轮跑生产路径，掩盖默认轮数回归] → 保留 `stored_format_is_pbkdf2_sha256_django_style` 的真实 600000 轮计算与 `DEFAULT_ROUNDS == 600_000` 常量断言；生产默认值常量与 release 代码路径未改。
- [进程内全局轮数覆盖污染单测] → 约定测试进程内统一设为 1_000 且幂等；显式 `hash_password_with` 不受影响；常量断言不依赖 `active_rounds`。
- [`cargo test --release` 下钩子不存在导致测试编译失败] → 夹具调用一律加 `#[cfg(debug_assertions)]`；release 测试构建退回默认轮数仍可运行。
- [合并后的迁移用例失败定位变粗] → 保留每个场景原有断言的消息与结构，并保证可单独过滤运行；如需排查可在实现中拆成内部子函数。
- [单条多表 DROP 在某个引擎语法/权限行为不同] → 在 MariaDB 与 MySQL 两种引擎运行 `bootstrap_it` 验证；有问题时回退逐表循环。
- [其余六个套件仍受默认轮数影响] → 本变更不处理，后续可在它们的夹具初始化处复用同一钩子。

## Migration Plan

1. 修改 `passwords.rs`（`active_rounds`、debug 钩子、`dummy_hash`）并更新其单测，运行 `cargo test --lib --all-features`。
2. `auth_it` 夹具在进程初始化处设置 1_000 轮，运行 `cargo test --test auth_it --all-features` 并记录耗时。
3. `bootstrap_it` 夹具设置 1_000 轮；合并三个 legacy 迁移用例；合并 `drop_all_tables` 的多表 DROP；在 MariaDB 与 MySQL 上运行 `bootstrap_it` 并记录耗时。
4. 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`，确认其他套件无回归（它们不调用钩子）。
5. 回滚：单次 revert 即可；不涉及 schema、迁移、依赖或对外契约。

## Open Questions

无阻塞问题。是否把低轮数钩子推广到其余六个集成套件可在本变更完成后单独评估。