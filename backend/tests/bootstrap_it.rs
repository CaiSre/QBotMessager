//! 启动引导集成测试。
//!
//! 覆盖 `src/bootstrap.rs` 的四个分支：
//! - 凭据齐全时创建超管，并导入默认机器人与三条通道；
//! - 重复执行幂等，不重复写入；
//! - 缺少管理员或 QQ 凭据时相应跳过；
//! - 邮箱已存在时仅在系统没有启用超管的情况下提升角色，且不改密码。
//!
//! 数据库为真实 MySQL（默认 `qbot_test_bootstrap`）。引导逻辑读写的是全局表，
//! 因此用例用进程内互斥锁串行化，并在每个用例开始时清空相关表。

mod common;

use std::path::PathBuf;
use std::time::Duration as StdDuration;

use actix_web::http::StatusCode;
use actix_web::test::TestRequest;
use actix_web::{App, web};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use chrono::Utc;
use qbotmessager::auth::passwords::{hash_password_async, verify_password_async};
use qbotmessager::bootstrap;
use qbotmessager::config::Config;
use qbotmessager::crypto::{ENC_PREFIX, decrypt_secret};
use qbotmessager::db::backfill::{LegacyBackfillError, run_legacy_backfill};
use qbotmessager::db::models::{ROLE_SUPER_ADMIN, ROLE_USER, STATUS_ACTIVE, STATUS_DISABLED};
use qbotmessager::db::queries;
use qbotmessager::db::queries::users::NewUser;
use qbotmessager::services::queue::{QueueError, ensure_no_legacy_active_jobs};
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::state::AppState;
use serde_json::json;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use std::sync::Arc;

/// 测试管理员密码。
const ADMIN_PASSWORD: &str = "BootstrapPassw0rd!";
/// 既有账号的旧密码。
const OLD_PASSWORD: &str = "OldPassw0rd!";

/// 引导会改写全局表，进程内串行化。
static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// 进程内只执行一次迁移，避免并发 DDL 冲突。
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

/// 清空引导涉及的表（先子表后父表）。
async fn reset(pool: &MySqlPool) {
    reset_backfill(pool).await;
    sqlx::query("DELETE FROM users")
        .execute(pool)
        .await
        .expect("清空 users 失败");
}

/// 清空 legacy 回填涉及的聚合表；顺序先子表后父表。
async fn reset_backfill(pool: &MySqlPool) {
    for sql in [
        "DELETE FROM system_settings WHERE `key` = 'delivery_legacy_backfill_v1'",
        "DELETE FROM push_logs",
        "DELETE FROM channel_targets",
        "DELETE FROM channel_destinations",
        "DELETE FROM recipient_bindings",
        "DELETE FROM recipients",
        "DELETE FROM qq_accounts",
        "DELETE FROM delivery_accounts",
        "DELETE FROM channels",
        "DELETE FROM qq_bind_sessions",
        "DELETE FROM bot_profiles",
    ] {
        sqlx::query(sql)
            .execute(pool)
            .await
            .expect("清空 legacy 回填表失败");
    }
}

fn test_config_with_maintenance(fernet_key: Option<String>, maintenance_mode: bool) -> Config {
    Config {
        mysql_url: database_url(),
        app_secret_key: fernet_key,
        app_name: "QBotMessager".to_string(),
        cookie_name: "sid".to_string(),
        bootstrap_admin_email: String::new(),
        bootstrap_admin_password: String::new(),
        qq_appid: String::new(),
        qq_app_secret: String::new(),
        openids: Vec::new(),
        qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
        db_pool_size: 5,
        db_max_overflow: 5,
        db_pool_timeout: 10,
        push_queue_max: 20,
        push_queue_max_per_user: 20,
        app_mode: Default::default(),
        maintenance_mode,
        worker_shards: 1,
        worker_shard_indices: vec![0],
        retention: Default::default(),
        trust_proxy: false,
        trusted_proxies: Vec::new(),
        static_dir: PathBuf::from("./web/out"),
        http_port: 3000,
        worker_health_addr: None,
        actix_workers: 2,
    }
}

fn test_config(fernet_key: Option<String>) -> Config {
    test_config_with_maintenance(fernet_key, false)
}

fn suffix() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

async fn count(pool: &MySqlPool, table: &str) -> i64 {
    // sqlx 0.9 只接受静态 SQL；表名仅用于选择本文件内的常量语句。
    let sql = match table {
        "users" => "SELECT COUNT(*) FROM users",
        "bot_profiles" => "SELECT COUNT(*) FROM bot_profiles",
        "channels" => "SELECT COUNT(*) FROM channels",
        other => panic!("未登记的表名：{other}"),
    };
    let (total,): (i64,) = sqlx::query_as(sql)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|err| panic!("统计 {table} 失败：{err}"));
    total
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

/// 插入一个带两个默认接收人、一个默认群、一条历史日志和待绑定会话的 legacy 夹具。
async fn insert_legacy_fixture(
    pool: &MySqlPool,
    owner_user_id: i64,
    now: chrono::NaiveDateTime,
) -> i64 {
    let marker = suffix();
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
    .bind("legacy-app-secret")
    .bind(json!([
        format!("legacy-openid-a-{marker}"),
        format!("legacy-openid-b-{marker}")
    ]))
    .bind(format!("legacy-group-{marker}"))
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
        "INSERT INTO push_logs \
         (owner_user_id, channel_id, bot_profile_id, hook_type, push_source, source_msgtype, \
          target, status, request_id, created_at) \
         VALUES (?, ?, ?, 'dingtalk', 'legacy', 'text', 'legacy-target', 'delivered', ?, ?)",
    )
    .bind(owner_user_id)
    .bind(channel_id)
    .bind(bot_id)
    .bind(format!("legacy-request-{marker}"))
    .bind(now)
    .execute(pool)
    .await
    .expect("插入 legacy 日志失败");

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

    bot_id
}

// --------------------------------------------------------------------------- 用例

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

/// 凭据齐全：创建超管、写入默认机器人，密文可解密；不创建接入通道。
#[tokio::test]
async fn creates_admin_bot() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let suffix = suffix();
    let email = format!("Boot{suffix}@Example.COM");
    let normalized = email.trim().to_lowercase();
    let key = URL_SAFE.encode([7u8; 32]);
    let mut config = test_config(Some(key.clone()));
    config.bootstrap_admin_email = email;
    config.bootstrap_admin_password = ADMIN_PASSWORD.to_string();
    config.qq_appid = "102000001".to_string();
    config.qq_app_secret = "bootstrap-app-secret".to_string();
    config.openids = vec!["openid-a".to_string(), "openid-b".to_string()];
    let runtime = RuntimeSettings::new(Some(key.clone()));

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert_eq!(summary.admin_created.as_deref(), Some(normalized.as_str()));
    assert!(summary.admin_promoted.is_none());
    assert!(summary.bot_created);

    let user = queries::users::find_by_email(&pool, &normalized)
        .await
        .expect("查询账号失败")
        .expect("未创建超管账号");
    assert_eq!(user.role, ROLE_SUPER_ADMIN);
    assert_eq!(user.status, STATUS_ACTIVE);
    assert_eq!(user.name, format!("boot{suffix}"));
    assert!(
        verify_password_async(
            ADMIN_PASSWORD,
            user.password_hash.as_deref().expect("缺少密码哈希")
        )
        .await,
        "引导写入的密码无法校验"
    );

    let bots = queries::bots::list_with_owner(&pool, Some(user.id))
        .await
        .expect("查询机器人失败");
    assert_eq!(bots.len(), 1);
    let bot = &bots[0].0;
    assert_eq!(bot.name, "默认机器人");
    assert_eq!(bot.qq_appid, "102000001");
    assert_eq!(bot.qq_host, runtime.qq_host());
    assert_eq!(bot.default_openids, json!(["openid-a", "openid-b"]));
    assert!(bot.enabled);
    assert!(
        bot.qq_app_secret.starts_with("enc1:"),
        "AppSecret 未加密：{}",
        bot.qq_app_secret
    );
    assert_eq!(
        decrypt_secret(&bot.qq_app_secret, Some(key.as_str())).expect("解密失败"),
        "bootstrap-app-secret"
    );

    // 接入通道不在引导里创建：令牌只存哈希，明文只能在控制台创建时交付一次。
    let channels = queries::channels::list_with_bot(&pool, Some(user.id))
        .await
        .expect("查询通道失败");
    assert!(channels.is_empty(), "引导不应创建接入通道");
}

/// 同一配置重复执行：不再写入任何行。
#[tokio::test]
async fn rerun_is_idempotent() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let suffix = suffix();
    let email = format!("boot{suffix}@example.com");
    let key = URL_SAFE.encode([8u8; 32]);
    let mut config = test_config(Some(key.clone()));
    config.bootstrap_admin_email = email.clone();
    config.bootstrap_admin_password = ADMIN_PASSWORD.to_string();
    config.qq_appid = "102000002".to_string();
    config.qq_app_secret = "bootstrap-app-secret".to_string();
    let runtime = RuntimeSettings::new(Some(key));

    let first = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("首次引导失败");
    assert_eq!(first.admin_created.as_deref(), Some(email.as_str()));
    assert!(first.bot_created);

    let second = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("重复引导失败");
    assert!(second.admin_created.is_none());
    assert!(second.admin_promoted.is_none());
    assert!(!second.bot_created);

    assert_eq!(count(&pool, "users").await, 1);
    assert_eq!(count(&pool, "bot_profiles").await, 1);
    assert_eq!(count(&pool, "channels").await, 0);
}

/// 未配置管理员凭据：不创建账号，也不导入机器人。
#[tokio::test]
async fn skips_without_admin_credentials() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let mut config = test_config(None);
    config.qq_appid = "102000003".to_string();
    config.qq_app_secret = "bootstrap-app-secret".to_string();
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert!(summary.admin_created.is_none());
    assert!(summary.admin_promoted.is_none());
    assert!(!summary.bot_created);
    assert_eq!(count(&pool, "users").await, 0);
    assert_eq!(count(&pool, "bot_profiles").await, 0);
}

/// 有管理员但缺少 QQ 凭据：只创建账号，不导入机器人。
#[tokio::test]
async fn creates_admin_without_qq_credentials() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("boot{}@example.com", suffix());
    let mut config = test_config(None);
    config.bootstrap_admin_email = email.clone();
    config.bootstrap_admin_password = ADMIN_PASSWORD.to_string();
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert_eq!(summary.admin_created.as_deref(), Some(email.as_str()));
    assert!(!summary.bot_created);
    assert_eq!(count(&pool, "users").await, 1);
    assert_eq!(count(&pool, "bot_profiles").await, 0);
    assert_eq!(count(&pool, "channels").await, 0);
}

/// 邮箱已存在且系统没有启用超管：提升为超管，保留原密码，并为该账号导入机器人。
#[tokio::test]
async fn promotes_existing_user_without_active_super_admin() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("boot{}@example.com", suffix());
    let (user_id, original_hash) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;

    let key = URL_SAFE.encode([9u8; 32]);
    let mut config = test_config(Some(key));
    config.bootstrap_admin_email = email.to_uppercase();
    config.bootstrap_admin_password = OLD_PASSWORD.to_string();
    config.qq_appid = "102000004".to_string();
    config.qq_app_secret = "bootstrap-app-secret".to_string();
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert!(summary.admin_created.is_none());
    assert_eq!(summary.admin_promoted.as_deref(), Some(email.as_str()));
    assert!(summary.bot_created);

    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_SUPER_ADMIN);
    assert_eq!(user.password_hash.as_deref(), Some(original_hash.as_str()));
    assert!(verify_password_async(OLD_PASSWORD, &original_hash).await);
    assert!(!verify_password_async(ADMIN_PASSWORD, &original_hash).await);

    let bots = queries::bots::list_with_owner(&pool, Some(user_id))
        .await
        .expect("查询机器人失败");
    assert_eq!(bots.len(), 1);
}

/// 已存在其他启用的超管：普通账号保持原角色。
#[tokio::test]
async fn keeps_role_when_another_active_super_admin_exists() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let other_email = format!("root{}@example.com", suffix());
    insert_user(&pool, &other_email, ROLE_SUPER_ADMIN, STATUS_ACTIVE).await;
    let email = format!("boot{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;

    let mut config = test_config(None);
    config.bootstrap_admin_email = email;
    config.bootstrap_admin_password = ADMIN_PASSWORD.to_string();
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert!(summary.admin_created.is_none());
    assert!(summary.admin_promoted.is_none());
    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_USER);
}

/// 唯一的超管已禁用：仍视为「没有可用超管」，提升目标账号。
#[tokio::test]
async fn promotes_when_existing_super_admin_is_disabled() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let other_email = format!("root{}@example.com", suffix());
    insert_user(&pool, &other_email, ROLE_SUPER_ADMIN, STATUS_DISABLED).await;
    let email = format!("boot{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;

    let mut config = test_config(None);
    config.bootstrap_admin_email = email.clone();
    config.bootstrap_admin_password = OLD_PASSWORD.to_string();
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert_eq!(summary.admin_promoted.as_deref(), Some(email.as_str()));
    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_SUPER_ADMIN);
}

/// 引导密码必须满足登录密码策略，弱口令直接拒绝启动引导。
#[tokio::test]
async fn rejects_weak_bootstrap_password() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let mut config = test_config(None);
    config.bootstrap_admin_email = format!("boot{}@example.com", suffix());
    config.bootstrap_admin_password = "short".to_string();
    let runtime = RuntimeSettings::new(None);

    let error = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect_err("弱口令不应创建超管");
    assert!(
        error.detail().contains("BOOTSTRAP_ADMIN_PASSWORD"),
        "{}",
        error.detail()
    );
    assert_eq!(count(&pool, "users").await, 0);
}

/// 邮箱匹配但密码不匹配时不得提升，也不能导入机器人。
#[tokio::test]
async fn does_not_promote_without_matching_password() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset(&pool).await;

    let email = format!("boot{}@example.com", suffix());
    let (user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;

    let mut config = test_config(None);
    config.bootstrap_admin_email = email;
    config.bootstrap_admin_password = ADMIN_PASSWORD.to_string();
    config.qq_appid = "102000009".to_string();
    config.qq_app_secret = "bootstrap-app-secret".to_string();
    let runtime = RuntimeSettings::new(None);

    let summary = bootstrap::run(&pool, &config, &runtime)
        .await
        .expect("启动引导失败");

    assert!(summary.admin_promoted.is_none());
    assert!(!summary.bot_created);
    let user = queries::users::find_by_id(&pool, user_id)
        .await
        .expect("查询账号失败")
        .expect("账号丢失");
    assert_eq!(user.role, ROLE_USER);
    assert_eq!(count(&pool, "bot_profiles").await, 0);
}

/// legacy 夹具回填后数量一致、唯一约束成立，重复执行只读取完成标记。
#[tokio::test]
async fn legacy_backfill_maps_fixture_and_is_idempotent() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset_backfill(&pool).await;

    let email = format!("backfill{}@example.com", suffix());
    let (owner_user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;
    let now = Utc::now().naive_utc();
    let bot_id = insert_legacy_fixture(&pool, owner_user_id, now).await;
    let secret_key = fernet::Fernet::generate_key();

    let report = run_legacy_backfill(&pool, Some(&secret_key))
        .await
        .expect("legacy 回填失败");
    assert!(!report.skipped);
    assert_eq!(report.delivery_accounts, 1);
    assert_eq!(report.qq_accounts, 1);
    assert_eq!(report.recipients, 2);
    assert_eq!(report.recipient_bindings, 2);
    assert_eq!(report.channel_destinations, 1);
    assert_eq!(report.recipient_targets, 2);
    assert_eq!(report.group_targets, 1);
    assert_eq!(report.push_logs_linked, 1);
    assert_eq!(report.qq_bind_sessions_expired, 1);

    let delivery_account: (i64, i64) = sqlx::query_as(
        "SELECT CAST(COUNT(*) AS SIGNED), \
         CAST(SUM(id = (SELECT delivery_account_id FROM qq_accounts LIMIT 1)) AS SIGNED) \
         FROM delivery_accounts WHERE legacy_bot_profile_id = ?",
    )
    .bind(bot_id)
    .fetch_one(&pool)
    .await
    .expect("读取回填账号失败");
    assert_eq!(delivery_account, (1, 1));

    let bindings: Vec<String> =
        sqlx::query_scalar("SELECT platform_user_id FROM recipient_bindings ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("读取回填绑定失败");
    assert_eq!(bindings.len(), 2);
    assert!(bindings.iter().all(|cipher| cipher.starts_with(ENC_PREFIX)));

    let duplicate_bindings: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM ( \
           SELECT delivery_account_id, provider, platform_user_hash FROM recipient_bindings \
           GROUP BY delivery_account_id, provider, platform_user_hash HAVING COUNT(*) > 1 \
         ) duplicates",
    )
    .fetch_one(&pool)
    .await
    .expect("核对绑定唯一性失败");
    assert_eq!(duplicate_bindings, 0);

    let target_counts: (i64, i64) = sqlx::query_as(
        "SELECT CAST(SUM(target_kind = 'recipient') AS SIGNED), \
         CAST(SUM(target_kind = 'qq_group') AS SIGNED) FROM channel_targets",
    )
    .fetch_one(&pool)
    .await
    .expect("读取通道目标失败");
    assert_eq!(target_counts, (2, 1));

    let linked_logs: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM push_logs WHERE delivery_account_id IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .expect("核对历史日志失败");
    assert_eq!(linked_logs, 1);

    let marker: String = sqlx::query_scalar(
        "SELECT `value` FROM system_settings WHERE `key` = 'delivery_legacy_backfill_v1'",
    )
    .fetch_one(&pool)
    .await
    .expect("读取回填标记失败");
    assert_eq!(marker, "done");

    let repeated = run_legacy_backfill(&pool, Some(&secret_key))
        .await
        .expect("重复回填失败");
    assert!(repeated.skipped);
    let account_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts")
            .fetch_one(&pool)
            .await
            .expect("重复回填后统计账号失败");
    assert_eq!(account_count, 1);
}

/// 回填核对失败时必须整体回滚，不能写入完成标记或半迁移数据。
#[tokio::test]
async fn legacy_backfill_verification_failure_rolls_back() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    reset_backfill(&pool).await;

    let email = format!("backfill-fail{}@example.com", suffix());
    let (owner_user_id, _) = insert_user(&pool, &email, ROLE_USER, STATUS_ACTIVE).await;
    let now = Utc::now().naive_utc();
    insert_legacy_fixture(&pool, owner_user_id, now).await;

    sqlx::query(
        "INSERT INTO recipients \
         (owner_user_id, name, enabled, legacy_identity_hash, created_at, updated_at) \
         VALUES (?, '额外接收人', TRUE, 'unexpected-legacy-identity', ?, ?)",
    )
    .bind(owner_user_id)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入核对冲突接收人失败");

    let error = run_legacy_backfill(&pool, None)
        .await
        .expect_err("核对不一致不应提交");
    assert!(
        matches!(error, LegacyBackfillError::Verification(ref message) if message.contains("接收人数不一致")),
        "{error:?}"
    );

    for (label, sql) in [
        (
            "delivery_accounts",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts",
        ),
        (
            "recipient_bindings",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings",
        ),
        (
            "channel_destinations",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_destinations",
        ),
        (
            "channel_targets",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_targets",
        ),
        (
            "linked_push_logs",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM push_logs WHERE delivery_account_id IS NOT NULL",
        ),
        (
            "backfill_marker",
            "SELECT CAST(COUNT(*) AS SIGNED) FROM system_settings \
             WHERE `key` = 'delivery_legacy_backfill_v1'",
        ),
    ] {
        let total: i64 = sqlx::query_scalar(sql)
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|err| panic!("统计 {label} 失败：{err}"));
        assert_eq!(total, 0, "{label} 应随核对失败回滚");
    }

    let pending_sessions: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM qq_bind_sessions WHERE status = 'pending'",
    )
    .fetch_one(&pool)
    .await
    .expect("统计绑定会话失败");
    assert_eq!(pending_sessions, 1);

    sqlx::query("DELETE FROM recipients WHERE legacy_identity_hash = 'unexpected-legacy-identity'")
        .execute(&pool)
        .await
        .expect("清理核对冲突失败");
    let recovered = run_legacy_backfill(&pool, None)
        .await
        .expect("回滚后修正数据应可恢复回填");
    assert!(!recovered.skipped);
    assert_eq!(recovered.delivery_accounts, 1);
    assert_eq!(recovered.recipients, 2);
    assert_eq!(recovered.recipient_bindings, 2);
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

/// 维护模式保留健康与只读诊断，阻断 Webhook 和 API 写入。
#[tokio::test]
async fn maintenance_mode_blocks_writes_and_pollers() {
    let _guard = TEST_LOCK.lock().await;
    let pool = test_pool().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = Arc::new(test_config_with_maintenance(None, true));
    let http = reqwest::Client::new();
    let state = Arc::new(AppState::new(
        pool,
        config,
        RuntimeSettings::new(None),
        http,
        None,
    ));
    assert!(!state.wechat.pollers_enabled());
    assert!(state.wechat.maintenance_mode());

    let app = actix_web::test::init_service(
        App::new()
            .wrap(actix_web::middleware::from_fn(
                qbotmessager::api::maintenance_mw,
            ))
            .app_data(web::Data::from(state))
            .configure(qbotmessager::api::configure),
    )
    .await;

    let health = TestRequest::get().uri("/healthz").send_request(&app).await;
    assert_eq!(health.status(), StatusCode::OK);
    let read = TestRequest::get()
        .uri("/api/deliveries")
        .send_request(&app)
        .await;
    assert_eq!(read.status(), StatusCode::UNAUTHORIZED);

    for uri in ["/api/auth/logout", "/webhook/github"] {
        let blocked = TestRequest::post().uri(uri).send_request(&app).await;
        assert_eq!(blocked.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        let body: serde_json::Value = actix_web::test::read_body_json(blocked).await;
        assert_eq!(body, json!({"detail": "系统维护中，请稍后重试"}));
    }
}

/// 迁移结果必须具备 delivery 结构，且版本记录不允许重复。
#[tokio::test]
async fn migrated_database_has_delivery_schema_and_unique_versions() {
    let pool = test_pool().await;
    let versions: (i64, i64) = sqlx::query_as(
        "SELECT CAST(COUNT(*) AS SIGNED), CAST(COUNT(DISTINCT version) AS SIGNED) \
         FROM _qbot_migrations",
    )
    .fetch_one(&pool)
    .await
    .expect("读取迁移记录失败");
    assert!(versions.0 > 0);
    assert_eq!(versions.0, versions.1);
    for table in [
        "delivery_accounts",
        "recipient_bindings",
        "channel_targets",
        "deliveries",
        "delivery_legs",
        "delivery_leg_targets",
        "wechat_pending_outbox",
    ] {
        let exists: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.tables \
             WHERE table_schema = DATABASE() AND table_name = ?",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .unwrap_or_else(|err| panic!("检查 {table} 失败：{err}"));
        assert_eq!(exists, 1, "迁移后缺少 {table}");
    }
}
