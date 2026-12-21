//! 启动引导、数据库迁移与 legacy 身份迁移集成测试。
//!
//! 覆盖：
//! - 首次引导只创建/提升唯一所有者，不创建投递账号、接收人、绑定或通道；
//! - 新库迁移直接得到无 legacy 表/列的新 schema；
//! - 旧库升级先完成一次性身份映射与核对，再执行 cleanup 迁移；
//! - 不一致数据 fail-closed 中止且不执行后续破坏性 DDL；
//! - 重复迁移与重复启动保持幂等；
//! - 真实进程拒绝非法配置、SIGTERM/SIGINT 预算关停及 worker 租约释放/异常退出。
//!
//! 数据库为真实 MySQL/MariaDB（默认 `qbot_test_bootstrap`）。所有用例共享全局
//! schema 与数据，因此用进程内互斥锁串行化；legacy 迁移三场景合并为串行用例，
//! 场景间各自重置到 cleanup 前 schema，最后统一恢复完整 schema。

mod common;

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use chrono::{NaiveDateTime, Utc};
use qbotmessager::auth::passwords::{hash_password_async, verify_password_async};
use qbotmessager::bootstrap;
use qbotmessager::config::Config;
use qbotmessager::crypto::{ENC_PREFIX, decrypt_secret};
use qbotmessager::db::backfill::{LegacyIdentityMigrationError, run_legacy_identity_migration};
use qbotmessager::db::models::{ROLE_ADMIN, ROLE_OWNER, ROLE_USER, STATUS_ACTIVE, STATUS_DISABLED};
use qbotmessager::db::queries;
use qbotmessager::db::queries::users::NewUser;
use qbotmessager::db::{
    CLEANUP_MIGRATION_VERSION, DROP_PUSH_LOGS_MIGRATION_VERSION, MigrationError,
    PRE_CLEANUP_MIGRATION_VERSION, migrator,
};
use qbotmessager::services::queue::{QueueError, ensure_no_legacy_active_jobs};
use qbotmessager::services::runtime_settings::RuntimeSettings;
use serde_json::json;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection};

/// 测试管理员密码。
const ADMIN_PASSWORD: &str = "BootstrapPassw0rd!";
/// 既有账号的旧密码。
const OLD_PASSWORD: &str = "OldPassw0rd!";

/// 全局 schema / 数据操作串行化。
static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// 进程内只执行一次默认迁移，避免并发 DDL 冲突。
static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:testpw@127.0.0.1:13306/qbot_test_bootstrap".to_string()
        });
    // 库名固定为本套件的库：与其它套件隔离，避免并跑时互相清库。
    common::with_database(&url, "qbot_test_bootstrap")
}

async fn test_pool() -> MySqlPool {
    // 仅调试构建：测试进程把生产路径的默认 PBKDF2 轮数降到 1000，避免未优化
    // 构建下每次 600k 轮派生耗时数秒；release 测试构建退回默认轮数。
    #[cfg(debug_assertions)]
    qbotmessager::auth::passwords::set_rounds_for_tests(1_000);
    MIGRATED
        .get_or_init(|| async {
            let pool = MySqlPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(StdDuration::from_secs(15))
                .connect(&database_url())
                .await
                .expect("连接测试 MySQL 失败（请设置 MYSQL_URL）");
            qbotmessager::db::run_migrations(&pool)
                .await
                .expect("执行数据库迁移失败");
            qbotmessager::plugins::install_builtins(&pool)
                .await
                .expect("播种内置插件失败");
        })
        .await;
    MySqlPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(StdDuration::from_secs(15))
        .connect(&database_url())
        .await
        .expect("连接测试 MySQL 失败（请设置 MYSQL_URL）")
}

/// 在 TEST_LOCK 保护下用环境变量构造 Config，避免测试直接依赖 Config 字段列表。
///
/// 引导环境变量（含已弃用的 `BOOTSTRAP_ADMIN_*`）一律先清空再按 `pairs` 设置，
/// 避免宿主环境或前一个用例的残留影响结果。
fn config_from_env(pairs: &[(&str, &str)]) -> Config {
    let managed = [
        "BOOTSTRAP_OWNER_EMAIL",
        "BOOTSTRAP_OWNER_PASSWORD",
        "BOOTSTRAP_ADMIN_EMAIL",
        "BOOTSTRAP_ADMIN_PASSWORD",
    ];
    let mut keys: Vec<&str> = managed.to_vec();
    for (key, _) in pairs {
        if !keys.contains(key) {
            keys.push(*key);
        }
    }
    let saved: Vec<(&str, Option<OsString>)> = keys
        .iter()
        .map(|key| (*key, std::env::var_os(key)))
        .collect();
    // SAFETY: 所有 bootstrap_it 用例都在 TEST_LOCK 下串行读写进程环境。
    for key in &keys {
        unsafe { std::env::remove_var(key) };
    }
    for (key, value) in pairs {
        unsafe { std::env::set_var(key, value) };
    }
    let config = Config::from_env().expect("从环境变量加载测试配置失败");
    for (key, value) in saved.into_iter().rev() {
        // SAFETY: 同上，按原值恢复环境变量。
        match value {
            Some(value) => unsafe { std::env::set_var(key, value) },
            None => unsafe { std::env::remove_var(key) },
        }
    }
    config
}

fn test_config_with_env(fernet_key: Option<String>, extra: &[(&str, &str)]) -> Config {
    let mut pairs: Vec<(&str, String)> = vec![
        ("MYSQL_URL", database_url()),
        ("APP_MODE", "all".to_string()),
        ("TRUST_PROXY", "false".to_string()),
        ("TRUSTED_PROXIES", String::new()),
        ("WORKER_SHARDS", "1".to_string()),
        ("WORKER_SHARD_INDEX", "0".to_string()),
        ("BOOTSTRAP_OWNER_EMAIL", String::new()),
        ("BOOTSTRAP_OWNER_PASSWORD", String::new()),
        ("QQ_APPID", String::new()),
        ("QQ_APP_SECRET", String::new()),
        ("OPENID", String::new()),
    ];
    match fernet_key {
        Some(key) => {
            pairs.push(("APP_SECRET_KEY", key));
            pairs.push(("ALLOW_PLAINTEXT_SECRETS", "false".to_string()));
        }
        None => {
            pairs.push(("APP_SECRET_KEY", String::new()));
            pairs.push(("ALLOW_PLAINTEXT_SECRETS", "true".to_string()));
        }
    }
    for (key, value) in extra {
        pairs.push((key, (*value).to_string()));
    }
    let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    config_from_env(&borrowed)
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn count(pool: &MySqlPool, table: &str) -> i64 {
    // sqlx 0.9 只接受静态 SQL；表名仅用于选择本文件内的常量语句。
    let sql = match table {
        "users" => "SELECT CAST(COUNT(*) AS SIGNED) FROM users",
        "delivery_accounts" => "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts",
        "qq_accounts" => "SELECT CAST(COUNT(*) AS SIGNED) FROM qq_accounts",
        "recipients" => "SELECT CAST(COUNT(*) AS SIGNED) FROM recipients",
        "recipient_bindings" => "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings",
        "channels" => "SELECT CAST(COUNT(*) AS SIGNED) FROM channels",
        "channel_destinations" => "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_destinations",
        "channel_targets" => "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_targets",
        other => panic!("未登记的表名：{other}"),
    };
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|err| panic!("统计 {table} 失败：{err}"))
}

/// 清空引导涉及的投递与账号表（先子表后父表）。
async fn reset(pool: &MySqlPool) {
    for sql in [
        "DELETE FROM channel_targets",
        "DELETE FROM channel_destinations",
        "DELETE FROM recipient_bindings",
        "DELETE FROM recipients",
        "DELETE FROM qq_accounts",
        "DELETE FROM delivery_accounts",
        "DELETE FROM channels",
        "DELETE FROM users",
        "DELETE FROM system_settings WHERE `key` = 'delivery_legacy_backfill_v1'",
    ] {
        sqlx::query(sql)
            .execute(pool)
            .await
            .expect("清空引导测试表失败");
    }
}

async fn table_exists(pool: &MySqlPool, table: &str) -> bool {
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_name = ?",
    )
    .bind(table)
    .fetch_one(pool)
    .await
    .unwrap_or_else(|err| panic!("检查表 {table} 失败：{err}"));
    count > 0
}

async fn column_exists(pool: &MySqlPool, table: &str, column: &str) -> bool {
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.columns \
         WHERE table_schema = DATABASE() AND table_name = ? AND column_name = ?",
    )
    .bind(table)
    .bind(column)
    .fetch_one(pool)
    .await
    .unwrap_or_else(|err| panic!("检查列 {table}.{column} 失败：{err}"));
    count > 0
}

async fn drop_all_tables(pool: &MySqlPool) {
    let mut conn = pool.acquire().await.expect("获取迁移测试连接失败");
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_type = 'BASE TABLE'",
    )
    .fetch_all(&mut *conn)
    .await
    .expect("读取测试库表列表失败");
    if tables.is_empty() {
        return;
    }
    sqlx::query("SET FOREIGN_KEY_CHECKS = 0")
        .execute(&mut *conn)
        .await
        .expect("关闭外键检查失败");
    // 合并为单条多表 DROP：MySQL/MariaDB 每条 DDL 都会隐式提交，
    // 逐表执行会把迁移用例的整库重建放大成数十次往返。
    let escaped: Vec<String> = tables
        .iter()
        .map(|table| format!("`{}`", table.replace('`', "``")))
        .collect();
    sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP TABLE IF EXISTS {}",
        escaped.join(", ")
    )))
    .execute(&mut *conn)
    .await
    .unwrap_or_else(|err| panic!("删除测试表失败：{err}"));
    sqlx::query("SET FOREIGN_KEY_CHECKS = 1")
        .execute(&mut *conn)
        .await
        .expect("恢复外键检查失败");
}

async fn reset_to_pre_cleanup_schema(pool: &MySqlPool) {
    drop_all_tables(pool).await;
    let version: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(pool)
        .await
        .expect("读取数据库版本失败");
    let migrator = migrator(version.contains("MariaDB"));
    migrator
        .run_to(PRE_CLEANUP_MIGRATION_VERSION, pool)
        .await
        .expect("执行 cleanup 前迁移失败");
}

async fn restore_full_schema(pool: &MySqlPool) {
    drop_all_tables(pool).await;
    qbotmessager::db::run_migrations(pool)
        .await
        .expect("恢复完整迁移 schema 失败");
    qbotmessager::plugins::install_builtins(pool)
        .await
        .expect("播种内置插件失败");
}

/// 重置到角色迁移（20261224000000）之前的 schema，供角色转换用例预置存量数据。
async fn reset_to_pre_role_migration_schema(pool: &MySqlPool) {
    drop_all_tables(pool).await;
    let version: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(pool)
        .await
        .expect("读取数据库版本失败");
    let migrator = migrator(version.contains("MariaDB"));
    migrator
        .run_to(20261223000000, pool)
        .await
        .expect("执行角色迁移前迁移失败");
}

async fn apply_pending_migrations(pool: &MySqlPool) {
    let version: String = sqlx::query_scalar("SELECT VERSION()")
        .fetch_one(pool)
        .await
        .expect("读取数据库版本失败");
    migrator(version.contains("MariaDB"))
        .run(pool)
        .await
        .expect("应用待执行迁移失败");
}

async fn migration_versions(pool: &MySqlPool) -> Vec<i64> {
    sqlx::query_scalar("SELECT version FROM _qbot_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .expect("读取迁移版本失败")
}

fn assert_versions_ordered(versions: &[i64]) {
    assert!(!versions.is_empty(), "迁移记录不能为空");
    assert!(
        versions.windows(2).all(|pair| pair[0] < pair[1]),
        "迁移版本必须严格递增且无重复：{versions:?}"
    );
}

/// 创建一条既有账号，返回其 id 与密码哈希。
async fn insert_user(pool: &MySqlPool, email: &str, role: &str, status: &str) -> (i64, String) {
    let password_hash = hash_password_async(OLD_PASSWORD)
        .await
        .expect("生成密码哈希失败");
    let id = queries::users::insert(
        pool,
        &NewUser {
            email,
            name: &format!("u{}", suffix()),
            password_hash: Some(&password_hash),
            role,
            status,
            created_at: Utc::now().naive_utc(),
        },
    )
    .await
    .expect("插入测试账号失败");
    (id, password_hash)
}

struct LegacyFixture {
    bot_id: i64,
    channel_id: i64,
    openids: Vec<String>,
    group_openid: String,
}

async fn insert_legacy_fixture(
    pool: &MySqlPool,
    owner_user_id: i64,
    now: NaiveDateTime,
) -> LegacyFixture {
    let marker = suffix();
    let openids = vec![
        format!("legacy-openid-a-{marker}"),
        format!("legacy-openid-b-{marker}"),
    ];
    let group_openid = format!("legacy-group-{marker}");
    let bind_code = format!("bind{}", &marker[..12]);
    let bot_id = sqlx::query(
        "INSERT INTO bot_profiles \
         (owner_user_id, name, qq_appid, qq_app_secret, qq_host, default_openids, \
          default_group_openid, enabled, created_at) \
         VALUES (?, ?, ?, ?, 'https://api.bot.qq.com', ?, ?, TRUE, ?)",
    )
    .bind(owner_user_id)
    .bind(format!("legacy-bot-{marker}"))
    .bind(format!("legacy-appid-{marker}"))
    .bind("plain1:legacy-app-secret")
    .bind(json!(openids))
    .bind(&group_openid)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入 legacy 机器人失败")
    .last_insert_id() as i64;

    let channel_id = sqlx::query(
        "INSERT INTO channels \
         (owner_user_id, bot_profile_id, hook_type, webhook_token_hash, push_source, enabled, \
          extra, created_at) \
         VALUES (?, ?, 'dingtalk', ?, 'legacy', TRUE, NULL, ?)",
    )
    .bind(owner_user_id)
    .bind(bot_id)
    .bind(format!("legacy-token-hash-{marker}"))
    .bind(now)
    .execute(pool)
    .await
    .expect("插入 legacy 通道失败")
    .last_insert_id() as i64;

    sqlx::query(
        "INSERT INTO qq_bind_sessions \
         (code, bot_profile_id, created_by, status, bound_openid, created_at, expires_at) \
         VALUES (?, ?, ?, 'pending', NULL, ?, ?)",
    )
    .bind(bind_code)
    .bind(bot_id)
    .bind(owner_user_id)
    .bind(now)
    .bind(now + chrono::Duration::hours(1))
    .execute(pool)
    .await
    .expect("插入 legacy 绑定会话失败");

    LegacyFixture {
        bot_id,
        channel_id,
        openids,
        group_openid,
    }
}

// --------------------------------------------------------------------------- 引导与运行时

/// 内置插件播种幂等，且不覆盖已有启停状态。
#[tokio::test]
async fn builtin_plugin_seed_preserves_disabled_state() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    sqlx::query("UPDATE plugins SET enabled = FALSE WHERE id = 'github'")
        .execute(&pool)
        .await
        .expect("停用 GitHub 插件失败");

    let inserted = qbotmessager::plugins::install_builtins(&pool)
        .await
        .expect("重复播种失败");
    assert_eq!(inserted, 0);

    let enabled: bool = sqlx::query_scalar("SELECT enabled FROM plugins WHERE id = 'github'")
        .fetch_one(&pool)
        .await
        .expect("查询插件状态失败");
    assert!(!enabled, "重复播种不应覆盖停用状态");

    sqlx::query("UPDATE plugins SET enabled = TRUE WHERE id = 'github'")
        .execute(&pool)
        .await
        .expect("恢复 GitHub 插件失败");
}

/// 首次引导创建启用的所有者，并忽略 legacy 投递环境变量，不创建任何投递数据。
#[tokio::test]
async fn creates_owner_and_ignores_legacy_delivery_env() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let marker = suffix();
    let email = format!("Boot{marker}@Example.COM");
    let normalized = email.trim().to_lowercase();
    let key = URL_SAFE.encode([7u8; 32]);
    let config = test_config_with_env(
        Some(key),
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", ADMIN_PASSWORD),
            ("QQ_APPID", "102000001"),
            ("QQ_APP_SECRET", "bootstrap-app-secret"),
            ("OPENID", "openid-a,openid-b"),
        ],
    );
    let runtime = RuntimeSettings::new(config.app_secret_key.clone());

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");
    assert_eq!(summary.owner_created.as_deref(), Some(normalized.as_str()));
    assert!(summary.owner_promoted.is_none());

    let user = queries::users::find_by_email(&pool, &normalized)
        .await
        .expect("查询账号失败")
        .expect("未创建所有者账号");
    assert_eq!(user.role, ROLE_OWNER);
    assert_eq!(user.status, STATUS_ACTIVE);
    assert_eq!(user.name, format!("boot{marker}"));
    assert!(
        verify_password_async(
            ADMIN_PASSWORD,
            user.password_hash.as_deref().expect("缺少密码哈希")
        )
        .await,
        "引导写入的密码无法校验"
    );

    for table in [
        "delivery_accounts",
        "qq_accounts",
        "recipients",
        "recipient_bindings",
        "channels",
        "channel_destinations",
        "channel_targets",
    ] {
        assert_eq!(count(&pool, table).await, 0, "{table} 不应在引导中创建");
    }
}

/// 同一配置重复执行：活跃所有者存在时完全跳过，不再写入任何行。
#[tokio::test]
async fn rerun_is_idempotent() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let marker = suffix();
    let email = format!("boot{marker}@example.com");
    let key = URL_SAFE.encode([8u8; 32]);
    let config = test_config_with_env(
        Some(key),
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", ADMIN_PASSWORD),
            ("QQ_APPID", "102000002"),
            ("QQ_APP_SECRET", "bootstrap-app-secret"),
        ],
    );
    let runtime = RuntimeSettings::new(config.app_secret_key.clone());

    let first = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("首次引导失败");
    assert_eq!(first.owner_created.as_deref(), Some(email.as_str()));

    let second = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("重复引导失败");
    assert!(second.owner_created.is_none());
    assert!(second.owner_promoted.is_none());

    assert_eq!(count(&pool, "users").await, 1);
    assert_eq!(count(&pool, "delivery_accounts").await, 0);
    assert_eq!(count(&pool, "recipients").await, 0);
    assert_eq!(count(&pool, "channels").await, 0);
}

/// 未配置或仅配置一半所有者凭据：不创建账号，也不创建投递数据。
#[tokio::test]
async fn skips_without_owner_credentials() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("boot{}@example.com", suffix());
    for extra in [
        vec![
            ("QQ_APPID", "102000003"),
            ("QQ_APP_SECRET", "bootstrap-app-secret"),
        ],
        vec![
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("QQ_APP_SECRET", "bootstrap-app-secret"),
        ],
        vec![
            ("BOOTSTRAP_OWNER_PASSWORD", ADMIN_PASSWORD),
            ("QQ_APP_SECRET", "bootstrap-app-secret"),
        ],
    ] {
        let config = test_config_with_env(None, &extra);
        let runtime = RuntimeSettings::new(None);
        let summary = bootstrap::run(&pool, &config, &runtime)
            .await
            .expect("启动引导失败");
        assert!(summary.owner_created.is_none());
        assert!(summary.owner_promoted.is_none());
        assert_eq!(count(&pool, "users").await, 0);
        assert_eq!(count(&pool, "delivery_accounts").await, 0);
        assert_eq!(count(&pool, "channels").await, 0);
    }
}

/// 仅设置旧 BOOTSTRAP_ADMIN_*：不再读取，不创建或提升任何账号。
#[tokio::test]
async fn ignores_legacy_bootstrap_admin_env() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("legacyboot{}@example.com", suffix());
    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_ADMIN_EMAIL", email.as_str()),
            ("BOOTSTRAP_ADMIN_PASSWORD", ADMIN_PASSWORD),
        ],
    );
    assert!(config.bootstrap_owner_email.is_empty());
    assert!(config.bootstrap_owner_password.is_empty());
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");
    assert!(summary.owner_created.is_none());
    assert!(summary.owner_promoted.is_none());
    assert_eq!(count(&pool, "users").await, 0);
}

/// 邮箱已存在且系统没有所有者：密码匹配时提升为所有者，保留原密码。
#[tokio::test]
async fn promotes_existing_user_without_active_owner() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("boot{}@example.com", suffix());
    let (user_id, original_hash) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;

    let key = URL_SAFE.encode([9u8; 32]);
    let uppercase = email.to_uppercase();
    let config = test_config_with_env(
        Some(key),
        &[
            ("BOOTSTRAP_OWNER_EMAIL", uppercase.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", OLD_PASSWORD),
            ("QQ_APPID", "102000004"),
            ("QQ_APP_SECRET", "bootstrap-app-secret"),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert!(summary.owner_created.is_none());
    assert_eq!(summary.owner_promoted.as_deref(), Some(email.as_str()));

    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_OWNER);
    assert_eq!(user.status, STATUS_ACTIVE);
    assert_eq!(user.password_hash.as_deref(), Some(original_hash.as_str()));
    assert!(verify_password_async(OLD_PASSWORD, &original_hash).await);
    assert!(!verify_password_async(ADMIN_PASSWORD, &original_hash).await);
    assert_eq!(count(&pool, "delivery_accounts").await, 0);
}

/// 同邮箱既有管理员在密码匹配时被提升为所有者。
#[tokio::test]
async fn promotes_existing_admin_with_matching_password() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("admin{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_ADMIN, STATUS_ACTIVE).await;
    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", OLD_PASSWORD),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");
    assert_eq!(summary.owner_promoted.as_deref(), Some(email.as_str()));
    assert!(summary.owner_created.is_none());

    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_OWNER);
    assert_eq!(user.status, STATUS_ACTIVE);
}

/// 已存在其他活跃管理员但没有所有者：按引导凭据创建所有者，管理员角色不变。
#[tokio::test]
async fn creates_owner_when_only_active_admins_exist() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let admin_email = format!("admin{}@example.com", suffix());
    let (admin_id, _) = insert_user(&pool, &admin_email, ROLE_ADMIN, STATUS_ACTIVE).await;
    let email = format!("owner{}@example.com", suffix());
    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", ADMIN_PASSWORD),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");
    assert_eq!(summary.owner_created.as_deref(), Some(email.as_str()));
    assert!(summary.owner_promoted.is_none());

    let owner = queries::users::find_by_email(&pool, &email)
        .await
        .expect("查询账号失败")
        .expect("未创建所有者");
    assert_eq!(owner.role, ROLE_OWNER);
    assert_eq!(owner.status, STATUS_ACTIVE);
    let admin = queries::users::find_by_id(&pool, admin_id)
        .await
        .expect("查询管理员失败")
        .expect("管理员丢失");
    assert_eq!(admin.role, ROLE_ADMIN);
    assert_eq!(admin.status, STATUS_ACTIVE);
}

/// 已有活跃所有者：即使引导邮箱指向其他账号也完全跳过，不修改任何角色。
#[tokio::test]
async fn keeps_role_when_active_owner_exists() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let other_email = format!("root{}@example.com", suffix());
    insert_user(&pool, &other_email, ROLE_OWNER, STATUS_ACTIVE).await;
    let email = format!("boot{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;

    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", ADMIN_PASSWORD),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert!(summary.owner_created.is_none());
    assert!(summary.owner_promoted.is_none());
    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_USER);
    let owner = queries::users::find_by_email(&pool, &other_email)
        .await
        .expect("查询所有者失败")
        .expect("所有者丢失");
    assert_eq!(owner.role, ROLE_OWNER);
    assert_eq!(owner.status, STATUS_ACTIVE);
}

/// 存在非活跃 owner 行且引导邮箱不同：不创建第二个 owner，告警跳过。
#[tokio::test]
async fn skips_when_inactive_owner_has_different_email() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let other_email = format!("root{}@example.com", suffix());
    let (owner_id, _) = insert_user(&pool, &other_email, ROLE_OWNER, STATUS_DISABLED).await;
    let email = format!("boot{}@example.com", suffix());
    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", ADMIN_PASSWORD),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");
    assert!(summary.owner_created.is_none());
    assert!(summary.owner_promoted.is_none());
    assert_eq!(count(&pool, "users").await, 1);

    let owner = queries::users::find_by_id(&pool, owner_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(owner.role, ROLE_OWNER);
    assert_eq!(owner.status, STATUS_DISABLED);
    assert!(
        queries::users::find_by_email(&pool, &email)
            .await
            .expect("查询引导邮箱失败")
            .is_none(),
        "不得创建第二个所有者"
    );
}

/// 引导邮箱本身是被停用的所有者：密码匹配时恢复启用。
#[tokio::test]
async fn reactivates_same_email_disabled_owner() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("root{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_OWNER, STATUS_DISABLED).await;
    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", OLD_PASSWORD),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert_eq!(summary.owner_promoted.as_deref(), Some(email.as_str()));
    assert!(summary.owner_created.is_none());
    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_OWNER);
    assert_eq!(user.status, STATUS_ACTIVE);
}

/// 被停用的普通账号在密码匹配时同时提升为所有者并恢复启用。
#[tokio::test]
async fn promotes_disabled_ordinary_user_and_reactivates_it() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("boot{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_DISABLED).await;
    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", OLD_PASSWORD),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert_eq!(summary.owner_promoted.as_deref(), Some(email.as_str()));
    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_OWNER);
    assert_eq!(user.status, STATUS_ACTIVE);
}

/// 同邮箱停用所有者但引导密码不匹配时保持原样。
#[tokio::test]
async fn inactive_owner_stays_disabled_when_password_mismatches() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("root{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_OWNER, STATUS_DISABLED).await;
    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", ADMIN_PASSWORD),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");
    assert!(summary.owner_created.is_none());
    assert!(summary.owner_promoted.is_none());
    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_OWNER);
    assert_eq!(user.status, STATUS_DISABLED);
}

/// 引导密码必须满足登录密码策略，弱口令直接拒绝启动引导。
#[tokio::test]
async fn rejects_weak_bootstrap_password() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("boot{}@example.com", suffix());
    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", "short"),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let error = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect_err("弱口令不应创建所有者");
    assert!(
        error.detail().contains("BOOTSTRAP_OWNER_PASSWORD"),
        "{}",
        error.detail()
    );
    assert_eq!(count(&pool, "users").await, 0);
}

/// 邮箱匹配但密码不匹配时不得提升，也不能创建投递数据。
#[tokio::test]
async fn does_not_promote_without_matching_password() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("boot{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;

    let config = test_config_with_env(
        None,
        &[
            ("BOOTSTRAP_OWNER_EMAIL", email.as_str()),
            ("BOOTSTRAP_OWNER_PASSWORD", ADMIN_PASSWORD),
            ("QQ_APPID", "102000009"),
            ("QQ_APP_SECRET", "bootstrap-app-secret"),
        ],
    );
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert!(summary.owner_created.is_none());
    assert!(summary.owner_promoted.is_none());
    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_USER);
    assert_eq!(count(&pool, "delivery_accounts").await, 0);
}

/// 新 worker 只允许在旧 `PushJob` 队列完全排空后启动。
#[tokio::test]
async fn legacy_push_queue_must_drain_before_new_worker() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    apalis_mysql::MySqlStorage::<()>::setup(&pool)
        .await
        .expect("初始化推送队列表失败");
    let suffix = suffix();
    let job_id = format!("legacy-job-{}", &suffix[..20]);
    sqlx::query(
        "INSERT INTO jobs \
         (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
         VALUES (X'7B7D', ?, 'push', 'Pending', 0, 1, NOW(), ?)",
    )
    .bind(&job_id)
    .bind(&job_id)
    .execute(&pool)
    .await
    .expect("插入旧版 PushJob 失败");

    let error = ensure_no_legacy_active_jobs(&pool)
        .await
        .expect_err("旧队列未排空时不应启动新 worker");
    assert!(
        matches!(error, QueueError::LegacyJobs(1)),
        "期望 LegacyJobs(1)，实际 {error:?}"
    );
    sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(&job_id)
        .execute(&pool)
        .await
        .expect("排空旧版 PushJob 失败");
    ensure_no_legacy_active_jobs(&pool)
        .await
        .expect("旧队列排空后应允许启动新 worker");

    let current_id = format!("current-job-{}", &suffix[..18]);
    let current_job = serde_json::to_vec(&json!({
        "delivery_id": 1,
        "job_version": 1,
    }))
    .expect("序列化新版任务失败");
    sqlx::query(
        "INSERT INTO jobs \
         (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
         VALUES (?, ?, 'push', 'Pending', 0, 1, NOW(), ?)",
    )
    .bind(&current_job)
    .bind(&current_id)
    .bind(&current_id)
    .execute(&pool)
    .await
    .expect("插入新版 DeliveryLegJob 失败");
    ensure_no_legacy_active_jobs(&pool)
        .await
        .expect("新版任务不应被误判为旧队列格式");
    sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(&current_id)
        .execute(&pool)
        .await
        .expect("清理新版任务失败");
}

// --------------------------------------------------------------------------- 迁移

/// 新数据库直接迁移到 cleanup 后的新 schema，不创建任何 legacy 结构。
#[tokio::test]
async fn new_database_migrates_to_clean_schema() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;

    drop_all_tables(&pool).await;
    qbotmessager::db::run_migrations_with_secret(&pool, None)
        .await
        .expect("新库迁移失败");

    for table in ["bot_profiles", "qq_bind_sessions", "push_logs"] {
        assert!(!table_exists(&pool, table).await, "{table} 不应存在");
    }
    for (table, column) in [
        ("channels", "bot_profile_id"),
        ("delivery_accounts", "legacy_bot_profile_id"),
        ("recipients", "legacy_identity_hash"),
    ] {
        assert!(
            !column_exists(&pool, table, column).await,
            "{table}.{column} 不应存在"
        );
    }
    for table in [
        "delivery_accounts",
        "qq_accounts",
        "wechat_ilink_accounts",
        "recipients",
        "recipient_bindings",
        "channel_destinations",
        "channel_targets",
        "deliveries",
        "delivery_legs",
        "delivery_leg_targets",
        "wechat_pending_outbox",
        "recipient_bind_sessions",
    ] {
        assert!(table_exists(&pool, table).await, "迁移后缺少 {table}");
    }
    let marker_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM system_settings \
         WHERE `key` = 'delivery_legacy_backfill_v1'",
    )
    .fetch_one(&pool)
    .await
    .expect("查询旧回填标记失败");
    assert_eq!(marker_count, 0, "cleanup 后不应保留旧回填标记");

    let first_versions = migration_versions(&pool).await;
    assert_versions_ordered(&first_versions);
    assert!(
        first_versions.contains(&CLEANUP_MIGRATION_VERSION),
        "迁移记录缺少 cleanup 版本"
    );
    assert!(
        first_versions.contains(&DROP_PUSH_LOGS_MIGRATION_VERSION),
        "迁移记录缺少 drop push_logs 版本"
    );

    qbotmessager::db::run_migrations_with_secret(&pool, None)
        .await
        .expect("重复迁移失败");
    assert_eq!(migration_versions(&pool).await, first_versions);

    qbotmessager::plugins::install_builtins(&pool)
        .await
        .expect("播种内置插件失败");
}

/// legacy 身份迁移三场景（升级成功、未映射通道中止、未映射身份中止）串行执行：
/// 场景间各自重置到 cleanup 前 schema 隔离数据，最后统一恢复完整 schema，
/// 避免相邻用例之间多余的 drop 与全量迁移重建。
#[tokio::test]
async fn legacy_identity_migration_scenarios() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;

    // 场景一：旧库升级。adapter 忽略旧标记，映射剩余数据、丢弃旧绑定会话并保持幂等；
    // cleanup 通过后才删除旧表/旧列/旧标记与兼容 `push_logs` 表。
    reset_to_pre_cleanup_schema(&pool).await;

    let email = format!("backfill{}@example.com", suffix());
    let (owner_user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;
    let now = Utc::now().naive_utc();
    let fixture = insert_legacy_fixture(&pool, owner_user_id, now).await;
    // 旧标记写成 done，但当前 bot_profiles 仍有未映射行；adapter 不能信任它。
    sqlx::query(
        "INSERT INTO system_settings (`key`, `value`, updated_at, created_at) \
         VALUES ('delivery_legacy_backfill_v1', 'done', ?, ?) \
         ON DUPLICATE KEY UPDATE `value` = VALUES(`value`)",
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("写入旧回填标记失败");
    let secret_key = fernet::Fernet::generate_key();

    let report = run_legacy_identity_migration(&pool, Some(&secret_key))
        .await
        .expect("legacy 身份迁移失败");
    assert!(!report.skipped);
    assert_eq!(report.bot_profiles, 1);
    assert_eq!(report.delivery_accounts_created, 1);
    assert_eq!(report.qq_accounts_created, 1);
    assert_eq!(report.recipients, 2);
    assert_eq!(report.recipients_created, 2);
    assert_eq!(report.recipient_bindings, 2);
    assert_eq!(report.recipient_bindings_created, 2);
    assert_eq!(report.channel_destinations, 1);
    assert_eq!(report.channel_destinations_created, 1);
    assert_eq!(report.recipient_targets, 2);
    assert_eq!(report.recipient_targets_created, 2);
    assert_eq!(report.group_targets, 1);
    assert_eq!(report.group_targets_created, 1);
    assert_eq!(report.qq_bind_sessions_discarded, 1);
    assert_eq!(report.qq_bind_sessions_pending, 1);

    // adapter 只负责数据映射，不执行破坏性 DDL；旧表/旧列与旧标记仍存在。
    assert!(table_exists(&pool, "bot_profiles").await);
    assert!(table_exists(&pool, "qq_bind_sessions").await);
    assert!(column_exists(&pool, "channels", "bot_profile_id").await);
    assert!(column_exists(&pool, "delivery_accounts", "legacy_bot_profile_id").await);
    assert!(column_exists(&pool, "recipients", "legacy_identity_hash").await);

    let mapped_accounts: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT id, owner_user_id FROM delivery_accounts \
         WHERE legacy_bot_profile_id = ?",
    )
    .bind(fixture.bot_id)
    .fetch_all(&pool)
    .await
    .expect("查询回填账号失败");
    assert_eq!(mapped_accounts.len(), 1);
    assert_eq!(mapped_accounts[0].1, owner_user_id);

    let bindings: Vec<String> =
        sqlx::query_scalar("SELECT platform_user_id FROM recipient_bindings ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("读取回填绑定失败");
    assert_eq!(bindings.len(), 2);
    assert!(bindings.iter().all(|cipher| cipher.starts_with(ENC_PREFIX)));
    let mut decrypted: Vec<String> = bindings
        .iter()
        .map(|cipher| decrypt_secret(cipher, Some(&secret_key)).expect("解密回填绑定失败"))
        .collect();
    decrypted.sort();
    let mut expected_openids = fixture.openids.clone();
    expected_openids.sort();
    assert_eq!(decrypted, expected_openids);

    let target_counts: (i64, i64) = sqlx::query_as(
        "SELECT CAST(SUM(target_kind = 'recipient') AS SIGNED), \
         CAST(SUM(target_kind = 'qq_group') AS SIGNED) FROM channel_targets \
         WHERE channel_id = ?",
    )
    .bind(fixture.channel_id)
    .fetch_one(&pool)
    .await
    .expect("读取通道目标失败");
    assert_eq!(target_counts, (2, 1));

    let group_targets: Vec<String> = sqlx::query_scalar(
        "SELECT qq_group_openid FROM channel_targets \
         WHERE channel_id = ? AND target_kind = 'qq_group'",
    )
    .bind(fixture.channel_id)
    .fetch_all(&pool)
    .await
    .expect("读取群目标失败");
    assert_eq!(group_targets, vec![fixture.group_openid.clone()]);

    // 重复执行 adapter：不重复写入，仍保持完整映射与核对结果。
    let repeated = run_legacy_identity_migration(&pool, Some(&secret_key))
        .await
        .expect("重复执行身份迁移失败");
    assert!(!repeated.skipped);
    assert_eq!(repeated.bot_profiles, 1);
    assert_eq!(repeated.delivery_accounts_created, 0);
    assert_eq!(repeated.qq_accounts_created, 0);
    assert_eq!(repeated.recipients, 2);
    assert_eq!(repeated.recipients_created, 0);
    assert_eq!(repeated.recipient_bindings, 2);
    assert_eq!(repeated.recipient_bindings_created, 0);
    assert_eq!(repeated.channel_destinations, 1);
    assert_eq!(repeated.channel_destinations_created, 0);
    assert_eq!(repeated.recipient_targets, 2);
    assert_eq!(repeated.recipient_targets_created, 0);
    assert_eq!(repeated.group_targets, 1);
    assert_eq!(repeated.group_targets_created, 0);
    assert_eq!(repeated.qq_bind_sessions_discarded, 1);

    // 执行完整两阶段迁移：pre 迁移无操作、adapter 幂等、cleanup 生效。
    qbotmessager::db::run_migrations_with_secret(&pool, Some(&secret_key))
        .await
        .expect("执行完整迁移失败");

    for table in ["bot_profiles", "qq_bind_sessions", "push_logs"] {
        assert!(
            !table_exists(&pool, table).await,
            "cleanup 后 {table} 应删除"
        );
    }
    for (table, column) in [
        ("channels", "bot_profile_id"),
        ("delivery_accounts", "legacy_bot_profile_id"),
        ("recipients", "legacy_identity_hash"),
    ] {
        assert!(
            !column_exists(&pool, table, column).await,
            "cleanup 后 {table}.{column} 应删除"
        );
    }
    let marker_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM system_settings \
         WHERE `key` = 'delivery_legacy_backfill_v1'",
    )
    .fetch_one(&pool)
    .await
    .expect("查询旧回填标记失败");
    assert_eq!(marker_count, 0, "cleanup 应删除旧回填标记");

    assert_eq!(count(&pool, "delivery_accounts").await, 1);
    assert_eq!(count(&pool, "qq_accounts").await, 1);
    assert_eq!(count(&pool, "recipients").await, 2);
    assert_eq!(count(&pool, "recipient_bindings").await, 2);
    assert_eq!(count(&pool, "channel_destinations").await, 1);
    assert_eq!(count(&pool, "channel_targets").await, 3);

    let versions = migration_versions(&pool).await;
    assert_versions_ordered(&versions);
    assert!(versions.contains(&CLEANUP_MIGRATION_VERSION));
    assert!(versions.contains(&DROP_PUSH_LOGS_MIGRATION_VERSION));

    // cleanup 后重启：adapter 检测不到 legacy schema，跳过且不重复写入。
    let after_cleanup = run_legacy_identity_migration(&pool, Some(&secret_key))
        .await
        .expect("cleanup 后 adapter 应可跳过");
    assert!(after_cleanup.skipped);
    qbotmessager::db::run_migrations_with_secret(&pool, Some(&secret_key))
        .await
        .expect("cleanup 后重复迁移失败");
    assert_eq!(migration_versions(&pool).await, versions);
    assert_eq!(count(&pool, "delivery_accounts").await, 1);
    assert_eq!(count(&pool, "recipient_bindings").await, 2);

    // 场景二：不一致数据。未映射通道缺少 destination 时 fail-closed，回滚映射且不执行 cleanup。
    reset_to_pre_cleanup_schema(&pool).await;

    let email = format!("fail-unmapped{}@example.com", suffix());
    let (owner_user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;
    let now = Utc::now().naive_utc();
    insert_legacy_fixture(&pool, owner_user_id, now).await;
    let unmatched_channel_id = sqlx::query(
        "INSERT INTO channels \
         (owner_user_id, bot_profile_id, hook_type, webhook_token_hash, push_source, enabled, \
          extra, created_at) \
         VALUES (?, NULL, 'dingtalk', ?, 'unmatched', TRUE, NULL, ?)",
    )
    .bind(owner_user_id)
    .bind(format!("unmatched-token-hash-{}", suffix()))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入未映射通道失败")
    .last_insert_id() as i64;
    let secret_key = fernet::Fernet::generate_key();

    let error = qbotmessager::db::run_migrations_with_secret(&pool, Some(&secret_key))
        .await
        .expect_err("未映射通道缺少 destination 时必须中止");
    assert!(
        matches!(
            &error,
            MigrationError::Identity(LegacyIdentityMigrationError::Verification(message))
                if message.contains("缺少 destination")
        ),
        "期望 destination 核对失败，实际 {error:?}"
    );

    // 校验通过前不得执行 cleanup。
    assert!(table_exists(&pool, "bot_profiles").await);
    assert!(table_exists(&pool, "qq_bind_sessions").await);
    assert!(column_exists(&pool, "channels", "bot_profile_id").await);
    assert!(column_exists(&pool, "delivery_accounts", "legacy_bot_profile_id").await);
    assert!(column_exists(&pool, "recipients", "legacy_identity_hash").await);
    assert!(
        !migration_versions(&pool)
            .await
            .contains(&CLEANUP_MIGRATION_VERSION)
    );

    // 事务回滚：不留下半迁移的投递聚合数据，旧绑定会话也未被清除。
    for table in [
        "delivery_accounts",
        "qq_accounts",
        "recipients",
        "recipient_bindings",
        "channel_destinations",
        "channel_targets",
    ] {
        assert_eq!(
            count(&pool, table).await,
            0,
            "核对失败后 {table} 应随事务回滚"
        );
    }
    let pending_sessions: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM qq_bind_sessions WHERE status = 'pending'",
    )
    .fetch_one(&pool)
    .await
    .expect("统计旧绑定会话失败");
    assert_eq!(pending_sessions, 1);

    // 修正数据后重跑：映射与 cleanup 均成功。
    sqlx::query("DELETE FROM channels WHERE id = ?")
        .bind(unmatched_channel_id)
        .execute(&pool)
        .await
        .expect("清理未映射通道失败");
    qbotmessager::db::run_migrations_with_secret(&pool, Some(&secret_key))
        .await
        .expect("修正数据后迁移应成功");
    assert!(!table_exists(&pool, "bot_profiles").await);
    assert!(!table_exists(&pool, "qq_bind_sessions").await);
    assert_eq!(count(&pool, "delivery_accounts").await, 1);
    assert_eq!(count(&pool, "recipients").await, 2);
    assert_eq!(count(&pool, "recipient_bindings").await, 2);

    // 场景三：不一致数据。存在无法映射的 legacy 接收人身份时报告计数、回滚且不执行 cleanup。
    reset_to_pre_cleanup_schema(&pool).await;

    let email = format!("fail-identity{}@example.com", suffix());
    let (owner_user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;
    let now = Utc::now().naive_utc();
    insert_legacy_fixture(&pool, owner_user_id, now).await;
    sqlx::query(
        "INSERT INTO recipients \
         (owner_user_id, name, enabled, legacy_identity_hash, created_at, updated_at) \
         VALUES (?, 'unexpected', TRUE, 'unexpected-legacy-identity', ?, ?)",
    )
    .bind(owner_user_id)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入无法映射的 legacy 接收人失败");
    let secret_key = fernet::Fernet::generate_key();

    let error = qbotmessager::db::run_migrations_with_secret(&pool, Some(&secret_key))
        .await
        .expect_err("无法映射的 legacy 身份必须中止");
    assert!(
        matches!(
            &error,
            MigrationError::Identity(LegacyIdentityMigrationError::Verification(message))
                if message.contains("legacy 接收人数不一致")
                    && message.contains("期望 2")
                    && message.contains("实际 3")
        ),
        "期望报告期望/实际计数，实际 {error:?}"
    );
    assert!(
        !migration_versions(&pool)
            .await
            .contains(&CLEANUP_MIGRATION_VERSION)
    );
    assert!(table_exists(&pool, "bot_profiles").await);
    assert!(column_exists(&pool, "recipients", "legacy_identity_hash").await);
    assert_eq!(count(&pool, "delivery_accounts").await, 0);
    assert_eq!(count(&pool, "recipient_bindings").await, 0);

    sqlx::query("DELETE FROM recipients WHERE legacy_identity_hash = 'unexpected-legacy-identity'")
        .execute(&pool)
        .await
        .expect("清理冲突接收人失败");
    qbotmessager::db::run_migrations_with_secret(&pool, Some(&secret_key))
        .await
        .expect("修正数据后迁移应成功");
    assert!(!table_exists(&pool, "bot_profiles").await);
    assert_eq!(count(&pool, "recipients").await, 2);
    assert_eq!(count(&pool, "recipient_bindings").await, 2);

    restore_full_schema(&pool).await;
}

/// 存量角色迁移：启用 super_admin 中最小 id 成为唯一 owner，其余转 admin；
/// 全部停用或无 super_admin 时不产生 owner；唯一约束拒绝第二个 owner。
#[tokio::test]
async fn migration_and_role_hierarchy_scenarios() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;

    async fn role_and_status(pool: &MySqlPool, id: i64) -> (String, String) {
        let user = queries::users::find_by_id(pool, id)
            .await
            .expect("查询角色迁移账号失败")
            .expect("角色迁移账号丢失");
        (user.role, user.status)
    }

    async fn owner_count(pool: &MySqlPool) -> i64 {
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM users WHERE role = 'owner'")
            .fetch_one(pool)
            .await
            .expect("统计 owner 失败")
    }

    // 场景一：多个启用超管，停用超管也应被降为 admin。
    reset_to_pre_role_migration_schema(&pool).await;
    let (disabled_super, _) = insert_user(
        &pool,
        &format!("disabled{}@example.com", suffix()),
        "super_admin",
        STATUS_DISABLED,
    )
    .await;
    let (first_active, _) = insert_user(
        &pool,
        &format!("first{}@example.com", suffix()),
        "super_admin",
        STATUS_ACTIVE,
    )
    .await;
    let (second_active, _) = insert_user(
        &pool,
        &format!("second{}@example.com", suffix()),
        "super_admin",
        STATUS_ACTIVE,
    )
    .await;
    let (normal_user, _) = insert_user(
        &pool,
        &format!("user{}@example.com", suffix()),
        "user",
        STATUS_ACTIVE,
    )
    .await;

    apply_pending_migrations(&pool).await;

    assert_eq!(
        role_and_status(&pool, first_active).await,
        ("owner".to_string(), STATUS_ACTIVE.to_string())
    );
    assert_eq!(
        role_and_status(&pool, second_active).await,
        ("admin".to_string(), STATUS_ACTIVE.to_string())
    );
    assert_eq!(
        role_and_status(&pool, disabled_super).await,
        ("admin".to_string(), STATUS_DISABLED.to_string())
    );
    assert_eq!(
        role_and_status(&pool, normal_user).await,
        ("user".to_string(), STATUS_ACTIVE.to_string())
    );
    assert_eq!(owner_count(&pool).await, 1);

    // 唯一约束：不能插入或更新出第二个 owner。
    let second_owner = queries::users::insert(
        &pool,
        &NewUser {
            email: &format!("owner2{}@example.com", suffix()),
            name: &format!("owner2{}", suffix()),
            password_hash: None,
            role: "owner",
            status: STATUS_ACTIVE,
            created_at: Utc::now().naive_utc(),
        },
    )
    .await;
    assert!(second_owner.is_err(), "插入第二个 owner 应被唯一约束拒绝");
    let update_err = sqlx::query("UPDATE users SET role = 'owner' WHERE id = ?")
        .bind(normal_user)
        .execute(&pool)
        .await;
    assert!(
        update_err.is_err(),
        "把其他账号更新为 owner 应被唯一约束拒绝"
    );
    assert_eq!(owner_count(&pool).await, 1);

    // 场景二：全部 super_admin 停用，迁移后不产生 owner。
    reset_to_pre_role_migration_schema(&pool).await;
    let (disabled_only, _) = insert_user(
        &pool,
        &format!("only-off{}@example.com", suffix()),
        "super_admin",
        STATUS_DISABLED,
    )
    .await;
    let (normal_user, _) = insert_user(
        &pool,
        &format!("user2{}@example.com", suffix()),
        "user",
        STATUS_ACTIVE,
    )
    .await;
    apply_pending_migrations(&pool).await;
    assert_eq!(
        role_and_status(&pool, disabled_only).await,
        ("admin".to_string(), STATUS_DISABLED.to_string())
    );
    assert_eq!(role_and_status(&pool, normal_user).await.0, "user");
    assert_eq!(owner_count(&pool).await, 0);

    // 场景三：没有 super_admin，保持原角色且不产生 owner。
    reset_to_pre_role_migration_schema(&pool).await;
    let (normal_user, _) = insert_user(
        &pool,
        &format!("user3{}@example.com", suffix()),
        "user",
        STATUS_ACTIVE,
    )
    .await;
    apply_pending_migrations(&pool).await;
    assert_eq!(role_and_status(&pool, normal_user).await.0, "user");
    assert_eq!(owner_count(&pool).await, 0);

    restore_full_schema(&pool).await;
}

/// 迁移结果必须具备 delivery 结构，且版本记录不允许重复。
#[tokio::test]
async fn migrated_database_has_delivery_schema_and_unique_versions() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    let versions = migration_versions(&pool).await;
    assert_versions_ordered(&versions);
    assert!(versions.contains(&CLEANUP_MIGRATION_VERSION));
    assert!(versions.contains(&DROP_PUSH_LOGS_MIGRATION_VERSION));
    for table in [
        "delivery_accounts",
        "recipient_bindings",
        "channel_targets",
        "deliveries",
        "delivery_legs",
        "delivery_leg_targets",
        "wechat_pending_outbox",
    ] {
        assert!(table_exists(&pool, table).await, "迁移后缺少 {table}");
    }
}

/// 多实例同时启动时，迁移锁让后到者等待先到者完成全部三段迁移。
#[tokio::test]
async fn migration_lock_serializes_concurrent_startup() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    let mut lock_conn = pool
        .connect_options()
        .connect()
        .await
        .expect("连接迁移锁测试连接失败");
    let database: String = sqlx::query_scalar("SELECT COALESCE(DATABASE(), '')")
        .fetch_one(&mut lock_conn)
        .await
        .expect("读取当前测试库名失败");
    let lock_name = qbotmessager::db::migration_lock_name(&database);
    let acquired: Option<i64> = sqlx::query_scalar("SELECT GET_LOCK(?, 5)")
        .bind(&lock_name)
        .fetch_one(&mut lock_conn)
        .await
        .expect("获取测试迁移锁失败");
    assert_eq!(acquired, Some(1));

    let waiter = {
        let pool = pool.clone();
        tokio::spawn(async move { qbotmessager::db::run_migrations(&pool).await })
    };
    tokio::time::sleep(StdDuration::from_millis(200)).await;
    assert!(!waiter.is_finished(), "迁移锁被占用时后到者必须等待");

    let released: Option<i64> = sqlx::query_scalar("SELECT RELEASE_LOCK(?)")
        .bind(&lock_name)
        .fetch_one(&mut lock_conn)
        .await
        .expect("释放测试迁移锁失败");
    assert_eq!(released, Some(1));
    lock_conn.close().await.expect("关闭测试迁移锁连接失败");

    tokio::time::timeout(StdDuration::from_secs(10), waiter)
        .await
        .expect("锁释放后迁移应完成")
        .expect("迁移任务不应 panic")
        .expect("重复迁移应成功");
}

// --------------------------------------------------------------------------- 进程级启停

/// 临时工作目录：避免真实二进制读取仓库根目录或测试目录中的 `.env`。
struct TempCwd {
    path: std::path::PathBuf,
}

impl TempCwd {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("qbot-process-{}", suffix()));
        std::fs::create_dir_all(&path).expect("创建临时工作目录失败");
        Self { path }
    }
}

impl Drop for TempCwd {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 与真实进程交互的测试句柄：捕获 stdout/stderr，析构时兜底终止子进程。
struct SpawnedProcess {
    child: Child,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
}

impl SpawnedProcess {
    fn spawn(mode: &str, extra: &[(&str, &str)], cwd: &std::path::Path) -> Self {
        let mysql_url = database_url();
        let mut command = Command::new(env!("CARGO_BIN_EXE_qbotmessager"));
        command
            .env_clear()
            .current_dir(cwd)
            .env("MYSQL_URL", mysql_url)
            .env("ALLOW_PLAINTEXT_SECRETS", "true")
            .env("APP_MODE", mode)
            .env("WORKER_SHARDS", "1")
            .env("WORKER_SHARD_INDEX", "0")
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in extra {
            command.env(key, value);
        }

        let mut child = command.spawn().expect("启动 qbotmessager 进程失败");
        let stdout = Arc::new(Mutex::new(String::new()));
        let stderr = Arc::new(Mutex::new(String::new()));
        spawn_pipe_reader(
            child.stdout.take().expect("缺少 stdout 管道"),
            stdout.clone(),
        );
        spawn_pipe_reader(
            child.stderr.take().expect("缺少 stderr 管道"),
            stderr.clone(),
        );
        Self {
            child,
            stdout,
            stderr,
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn plain_output(&self) -> String {
        let stdout = self
            .stdout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let stderr = self
            .stderr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        strip_ansi(&format!("{stdout}\n{stderr}"))
    }

    async fn wait_for_output(&self, needle: &str, timeout: StdDuration) -> String {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(line) = self
                .plain_output()
                .lines()
                .find(|line| line.contains(needle))
                .map(str::to_string)
            {
                return line;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "等待进程输出「{needle}」超时（{:?}）；当前输出：\n{}",
                    timeout,
                    self.plain_output()
                );
            }
            tokio::time::sleep(StdDuration::from_millis(25)).await;
        }
    }

    async fn wait_exit(&mut self, timeout: StdDuration) -> std::process::ExitStatus {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("等待子进程退出失败") {
                return status;
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!(
                    "子进程未在 {:?} 内退出；当前输出：\n{}",
                    timeout,
                    self.plain_output()
                );
            }
            tokio::time::sleep(StdDuration::from_millis(25)).await;
        }
    }
}

impl Drop for SpawnedProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: R, buffer: Arc<Mutex<String>>) {
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            let Ok(line) = line else { break };
            let mut guard = buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.push_str(&line);
            guard.push('\n');
        }
    });
}

/// 去掉 tracing 可能输出的 ANSI 颜色序列，便于稳定匹配日志。
fn strip_ansi(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        output.push(ch);
    }
    output
}

/// 从 `address=host:port` 日志字段解析实际端口。
fn parse_address_port(line: &str) -> Option<u16> {
    let clean = strip_ansi(line);
    let start = clean.find("address=")? + "address=".len();
    let value = clean[start..].split_whitespace().next()?;
    let (_, port) = value.rsplit_once(':')?;
    port.parse().ok()
}

fn send_process_signal(pid: u32, signal: &str) {
    let status = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .status()
        .expect("执行 kill 失败");
    assert!(status.success(), "向进程 {pid} 发送 SIG{signal} 失败");
}

fn try_http_get(port: u16, path: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(StdDuration::from_secs(5)))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}

async fn wait_http_status(port: u16, path: &str, expected_prefix: &str, timeout: StdDuration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let last_error = match try_http_get(port, path) {
            Ok(response) if response.starts_with(expected_prefix) => return,
            Ok(response) => response.lines().next().unwrap_or_default().to_string(),
            Err(err) => err.to_string(),
        };
        if tokio::time::Instant::now() >= deadline {
            panic!("等待 http://127.0.0.1:{port}{path} 返回 {expected_prefix} 超时：{last_error}");
        }
        tokio::time::sleep(StdDuration::from_millis(25)).await;
    }
}

/// 清空队列运行态表，避免前序用例残留影响真实进程启动。
async fn reset_queue_runtime_state(pool: &MySqlPool) {
    apalis_mysql::MySqlStorage::<()>::setup(pool)
        .await
        .expect("初始化推送队列表失败");
    for sql in [
        "DELETE FROM jobs WHERE job_type LIKE 'push%'",
        "DELETE FROM workers WHERE id LIKE 'push-worker%'",
        "UPDATE push_topology SET shards = 1 WHERE id = 1",
    ] {
        sqlx::query(sql)
            .execute(pool)
            .await
            .expect("清理队列运行态失败");
    }
}

/// 非法 APP_MODE 与 WORKER_HEALTH_BIND 必须在连接数据库前直接拒绝启动。
#[tokio::test]
async fn process_rejects_invalid_app_mode_and_worker_health_bind() {
    let _guard = TEST_LOCK.lock().await;
    let cwd = TempCwd::new();
    struct Case {
        mode: &'static str,
        extra: &'static [(&'static str, &'static str)],
        needle: &'static str,
    }
    let cases = [
        Case {
            mode: "server",
            extra: &[],
            needle: "APP_MODE",
        },
        Case {
            mode: "all",
            extra: &[("WORKER_HEALTH_BIND", "127.0.0.1:3100")],
            needle: "WORKER_HEALTH_BIND",
        },
        Case {
            mode: "worker",
            extra: &[("WORKER_HEALTH_BIND", "0.0.0.0:3100")],
            needle: "WORKER_HEALTH_BIND",
        },
    ];
    for case in cases {
        let mut process = SpawnedProcess::spawn(case.mode, case.extra, &cwd.path);
        let status = process.wait_exit(StdDuration::from_secs(10)).await;
        let output = process.plain_output();
        assert_eq!(
            status.code(),
            Some(1),
            "APP_MODE={} 应以配置错误退出；输出：\n{output}",
            case.mode
        );
        assert!(
            output.contains(case.needle),
            "APP_MODE={} 错误输出缺少 {}：\n{output}",
            case.mode,
            case.needle
        );
    }
}

/// SIGTERM 与 SIGINT 都在 HTTP 关停预算内优雅退出，并输出 PORT=0 的真实监听端口。
#[tokio::test]
async fn process_http_shutdown_within_budget_on_sigterm_and_sigint() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset_queue_runtime_state(&pool).await;
    let cwd = TempCwd::new();

    for signal in ["TERM", "INT"] {
        let mut process = SpawnedProcess::spawn("web", &[("PORT", "0")], &cwd.path);
        let line = process
            .wait_for_output("HTTP 服务已监听", StdDuration::from_secs(20))
            .await;
        let port =
            parse_address_port(&line).unwrap_or_else(|| panic!("无法从日志解析实际端口：{line}"));
        assert_ne!(port, 0, "PORT=0 启动日志必须输出实际端口：{line}");
        wait_http_status(port, "/healthz", "HTTP/1.1 200", StdDuration::from_secs(10)).await;
        tokio::time::sleep(StdDuration::from_millis(100)).await;

        let started = std::time::Instant::now();
        send_process_signal(process.pid(), signal);
        let status = process.wait_exit(StdDuration::from_secs(10)).await;
        let elapsed = started.elapsed();
        let output = process.plain_output();
        assert!(
            status.success(),
            "SIG{signal} 后应正常退出，实际 {status:?}；输出：\n{output}"
        );
        assert!(
            elapsed <= StdDuration::from_secs(8),
            "SIG{signal} 关停耗时 {elapsed:?} 超出预算"
        );
        assert!(
            output.contains("收到关停信号，正在优雅退出"),
            "缺少关停信号日志：\n{output}"
        );
        assert!(
            output.contains("QBotMessager 后端已停止"),
            "缺少关停完成日志：\n{output}"
        );
    }
}

/// worker 模式收到 SIGTERM 后优雅退出，并把本进程分片租约回拨为可立即接管。
#[tokio::test]
async fn process_worker_graceful_shutdown_releases_lease() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset_queue_runtime_state(&pool).await;
    let cwd = TempCwd::new();

    let mut process = SpawnedProcess::spawn(
        "worker",
        &[("WORKER_HEALTH_BIND", "127.0.0.1:0")],
        &cwd.path,
    );
    let line = process
        .wait_for_output("worker 本地健康服务已监听", StdDuration::from_secs(20))
        .await;
    let port = parse_address_port(&line)
        .unwrap_or_else(|| panic!("无法从日志解析 worker 健康端口：{line}"));
    assert_ne!(port, 0, "WORKER_HEALTH_BIND=...:0 必须输出实际端口：{line}");
    wait_http_status(port, "/healthz", "HTTP/1.1 200", StdDuration::from_secs(10)).await;

    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(20);
    loop {
        if let Some(status) = process.child.try_wait().expect("查询 worker 进程状态失败") {
            panic!(
                "worker 在就绪前退出（{status:?}）；输出：\n{}",
                process.plain_output()
            );
        }
        let registered: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM workers WHERE id = 'push-worker'",
        )
        .fetch_one(&pool)
        .await
        .expect("查询 worker 注册失败");
        if registered > 0 {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("等待 worker 注册超时；输出：\n{}", process.plain_output());
        }
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    }
    tokio::time::sleep(StdDuration::from_millis(100)).await;

    send_process_signal(process.pid(), "TERM");
    let status = process.wait_exit(StdDuration::from_secs(15)).await;
    let output = process.plain_output();
    assert!(
        status.success(),
        "worker SIGTERM 后应正常退出，实际 {status:?}；输出：\n{output}"
    );
    assert!(
        output.contains("推送 worker 已停止"),
        "缺少 worker 停止日志：\n{output}"
    );

    let lease = qbotmessager::services::queue::lease_seconds(
        apalis_mysql::Config::default().heartbeat_interval.as_secs(),
    );
    let (age, has_started_at): (i64, bool) = sqlx::query_as(
        "SELECT COALESCE(TIMESTAMPDIFF(SECOND, last_seen, NOW()), 0), \
                started_at IS NOT NULL FROM workers WHERE id = 'push-worker'",
    )
    .fetch_one(&pool)
    .await
    .expect("查询 worker 租约失败");
    assert!(
        age >= lease,
        "优雅关停后 last_seen 应回拨至少一个租约窗口（lease={lease}s，实际 age={age}s）"
    );
    assert!(!has_started_at, "优雅关停后应清除 started_at 启动认领标记");

    reset_queue_runtime_state(&pool).await;
}

/// worker 启动阶段发现活租约属于另一实例时必须异常退出（非零码）且不释放租约。
#[tokio::test]
async fn process_worker_abnormal_exit_returns_nonzero_and_keeps_lease() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset_queue_runtime_state(&pool).await;
    sqlx::query(
        "INSERT INTO workers (id, worker_type, storage_name, layers, last_seen, started_at) \
         VALUES ('push-worker', 'push', 'push', '', NOW(), NOW())",
    )
    .execute(&pool)
    .await
    .expect("插入活租约 worker 行失败");
    let cwd = TempCwd::new();

    let mut process = SpawnedProcess::spawn(
        "worker",
        &[("WORKER_HEALTH_BIND", "127.0.0.1:0")],
        &cwd.path,
    );
    let status = process.wait_exit(StdDuration::from_secs(20)).await;
    let output = process.plain_output();
    assert_eq!(
        status.code(),
        Some(1),
        "worker 异常退出应返回非零码；输出：\n{output}"
    );
    assert!(
        output.contains("worker 租约仍有效"),
        "缺少活租约拒绝日志：\n{output}"
    );
    assert!(
        output.contains("推送 worker 已退出，进程跟随退出"),
        "缺少 worker 监督退出日志：\n{output}"
    );

    let lease = qbotmessager::services::queue::lease_seconds(
        apalis_mysql::Config::default().heartbeat_interval.as_secs(),
    );
    let (age, has_started_at): (i64, bool) = sqlx::query_as(
        "SELECT COALESCE(TIMESTAMPDIFF(SECOND, last_seen, NOW()), 0), \
                started_at IS NOT NULL FROM workers WHERE id = 'push-worker'",
    )
    .fetch_one(&pool)
    .await
    .expect("查询 worker 租约失败");
    assert!(
        age < lease,
        "异常退出不得释放租约（lease={lease}s，实际 age={age}s）"
    );
    assert!(has_started_at, "异常退出不得清除 started_at 启动认领标记");

    reset_queue_runtime_state(&pool).await;
}

/// 多分片但未显式设置 WORKER_SHARD_INDEX 时，真实 worker 必须告警只消费分片 0。
#[tokio::test]
async fn process_multi_shard_worker_without_explicit_index_warns() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset_queue_runtime_state(&pool).await;
    let cwd = TempCwd::new();

    let mut process = SpawnedProcess::spawn(
        "worker",
        &[
            ("WORKER_SHARDS", "2"),
            ("WORKER_SHARD_INDEX", ""),
            ("WORKER_HEALTH_BIND", "127.0.0.1:0"),
        ],
        &cwd.path,
    );
    let warning = process
        .wait_for_output(
            "WORKER_SHARDS > 1 但未显式设置 WORKER_SHARD_INDEX",
            StdDuration::from_secs(20),
        )
        .await;
    assert!(
        warning.contains("只消费分片 0"),
        "告警文案应说明默认只消费分片 0：{warning}"
    );

    let line = process
        .wait_for_output("worker 本地健康服务已监听", StdDuration::from_secs(20))
        .await;
    let port = parse_address_port(&line)
        .unwrap_or_else(|| panic!("无法从日志解析 worker 健康端口：{line}"));
    wait_http_status(port, "/healthz", "HTTP/1.1 200", StdDuration::from_secs(10)).await;

    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(20);
    loop {
        if let Some(status) = process.child.try_wait().expect("查询 worker 进程状态失败") {
            panic!(
                "worker 在就绪前退出（{status:?}）；输出：\n{}",
                process.plain_output()
            );
        }
        let registered: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM workers WHERE id = 'push-worker-2-0'",
        )
        .fetch_one(&pool)
        .await
        .expect("查询多分片 worker 注册失败");
        if registered > 0 {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "等待多分片 worker 注册超时；输出：\n{}",
                process.plain_output()
            );
        }
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    }
    tokio::time::sleep(StdDuration::from_millis(100)).await;

    send_process_signal(process.pid(), "TERM");
    let status = process.wait_exit(StdDuration::from_secs(15)).await;
    let output = process.plain_output();
    assert!(
        status.success(),
        "多分片 worker SIGTERM 后应正常退出，实际 {status:?}；输出：\n{output}"
    );
    assert!(
        output.contains("推送 worker 已停止"),
        "缺少多分片 worker 停止日志：\n{output}"
    );

    reset_queue_runtime_state(&pool).await;
}
