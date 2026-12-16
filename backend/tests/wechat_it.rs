//! 微信 iLink 协议与生产持久化集成测试。
//!
//! 套件使用独立数据库 `qbot_test_wechat`。当前覆盖账号归并的四个分支；
//! 后续 poller、绑定、token、pending、notice 与告警测试共用本套件夹具。

mod common;

use std::cell::RefCell;
use std::sync::Once;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use chrono::{FixedOffset, NaiveDateTime, TimeZone, Utc};
use qbotmessager::crypto::{decrypt_secret, encrypt_secret, hash_token};
use qbotmessager::db::models::{ROLE_USER, STATUS_ACTIVE};
use qbotmessager::db::queries;
use qbotmessager::services::wechat::account::{
    LoginAccountOutcome, WechatAccountError, WechatAccountService,
};
use qbotmessager::services::wechat::binding::{
    BIND_CODE_LEN, BIND_CODE_TTL_SECONDS, MAX_UNUSED_BIND_CODES,
};
use qbotmessager::services::wechat::binding_store::{
    BindingConsumeOutcome, BindingStoreError, WechatBindingService,
};
use qbotmessager::services::wechat::client::{ApiBase, BotToken, UserId};
use qbotmessager::services::wechat::health_store::{
    WechatHealthStore, login_alert_key, poller_alert_key,
};
use qbotmessager::services::wechat::inbound::{InboundOutcome, WechatInboundService};
use qbotmessager::services::wechat::login::LoginCredentials;
use qbotmessager::services::wechat::notice_store::{RecoveryNoticeOutcome, WechatNoticeService};
use qbotmessager::services::wechat::pending_store::{
    PendingReplayOutcome, PendingStageResult, WechatPendingStore,
};
use qbotmessager::services::wechat::poller::{InboundText, PollerHealth, PollerHealthUpdate};
use qbotmessager::services::wechat::token::{
    ContextToken, KEEPALIVE_NOTICE, PendingCancelReason, QQ_NEAR_EXPIRY_NOTICE,
    RECOVERY_CONFIRMATION, WECHAT_CONTEXT_QUOTA_NOTICE, WECHAT_NEAR_EXPIRY_NOTICE,
};
use qbotmessager::services::wechat::token_store::WechatTokenStore;
use qbotmessager::services::wechat::{
    append_reminder_if_due, prepare as prepare_quota, record_success as record_quota_success,
};
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use tracing_subscriber::fmt::MakeWriter;

static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

// 当前线程的捕获目标；未设置时丢弃日志。
thread_local! {
    static ACTIVE_LOG_CAPTURE: RefCell<Option<CapturedLogs>> = const { RefCell::new(None) };
}

static INSTALL_CAPTURE: Once = Once::new();

struct CapturedLogsWriter(Option<CapturedLogs>);

impl std::io::Write for CapturedLogsWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if let Some(logs) = &self.0 {
            logs.0.lock().unwrap().extend_from_slice(buffer);
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct ThreadLocalLogs;

impl<'a> MakeWriter<'a> for ThreadLocalLogs {
    type Writer = CapturedLogsWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CapturedLogsWriter(ACTIVE_LOG_CAPTURE.with(|capture| capture.borrow().clone()))
    }
}

struct CapturedLogsGuard;

impl Drop for CapturedLogsGuard {
    fn drop(&mut self) {
        ACTIVE_LOG_CAPTURE.with(|capture| {
            capture.borrow_mut().take();
        });
    }
}

fn capture_logs() -> (CapturedLogs, CapturedLogsGuard) {
    INSTALL_CAPTURE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .with_writer(ThreadLocalLogs)
            .finish();
        if tracing::subscriber::set_global_default(subscriber).is_ok() {
            tracing::callsite::rebuild_interest_cache();
        }
    });
    let logs = CapturedLogs::default();
    ACTIVE_LOG_CAPTURE.with(|capture| {
        *capture.borrow_mut() = Some(logs.clone());
    });
    (logs, CapturedLogsGuard)
}

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:qbotmessager@127.0.0.1:13306/qbot_test_wechat".to_string()
        });
    common::with_database(&url, "qbot_test_wechat")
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
        })
        .await;
    MySqlPoolOptions::new()
        .max_connections(5)
        .acquire_timeout(StdDuration::from_secs(15))
        .connect(&database_url())
        .await
        .expect("连接测试 MySQL 失败（请设置 MYSQL_URL）")
}

struct Fixture {
    pool: MySqlPool,
    key: String,
    prefix: String,
}

#[derive(Debug, Clone, Copy)]
struct DeliveryTargetIds {
    delivery_id: i64,
    target_id: i64,
}

impl Fixture {
    async fn new() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let key = URL_SAFE.encode([7u8; 32]);
        Self {
            pool: test_pool().await,
            key,
            prefix: format!("wechat{}", uuid::Uuid::new_v4().simple()),
        }
    }

    async fn user(&self, suffix: &str) -> i64 {
        queries::users::insert(
            &self.pool,
            &queries::users::NewUser {
                email: &format!("{}-{suffix}@example.com", self.prefix),
                name: &format!("{}-{suffix}", self.prefix),
                password_hash: None,
                role: ROLE_USER,
                status: STATUS_ACTIVE,
                created_at: Utc::now().naive_utc(),
            },
        )
        .await
        .expect("创建测试用户失败")
    }

    async fn add_binding(&self, account_id: i64, recipient_id: i64, token: &str) -> i64 {
        let now = Utc::now().naive_utc();
        let user_id = format!("{}-user", self.prefix);
        let user_cipher = qbotmessager::crypto::encrypt_secret(&user_id, Some(self.key.as_str()));
        let token_cipher = qbotmessager::crypto::encrypt_secret(token, Some(self.key.as_str()));
        sqlx::query(
            "INSERT INTO recipient_bindings \
             (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
              context_token, context_token_hash, context_token_captured_at, created_at, updated_at) \
             VALUES (?, ?, 'wechat_ilink', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(recipient_id)
        .bind(account_id)
        .bind(user_cipher)
        .bind(hash_token(&user_id))
        .bind(token_cipher)
        .bind(hash_token(token))
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .expect("创建微信绑定失败")
        .last_insert_id() as i64
    }

    async fn add_qq_account(&self, owner_user_id: i64, suffix: &str) -> i64 {
        let now = Utc::now().naive_utc();
        sqlx::query(
            "INSERT INTO delivery_accounts \
             (owner_user_id, name, provider, enabled, created_at, updated_at) \
             VALUES (?, ?, 'qq', TRUE, ?, ?)",
        )
        .bind(owner_user_id)
        .bind(format!("{}-{suffix}", self.prefix))
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .expect("创建 QQ 投递账号失败")
        .last_insert_id() as i64
    }

    async fn add_channel(&self, owner_user_id: i64) -> i64 {
        let now = Utc::now().naive_utc();
        sqlx::query(
            "INSERT INTO channels \
             (owner_user_id, bot_profile_id, hook_type, push_source, webhook_token_hash, \
              enabled, created_at) \
             VALUES (?, NULL, 'github', 'test', ?, TRUE, ?)",
        )
        .bind(owner_user_id)
        .bind(hash_token(&format!("{}-channel", self.prefix)))
        .bind(now)
        .execute(&self.pool)
        .await
        .expect("创建通道失败")
        .last_insert_id() as i64
    }

    async fn add_channel_destination(&self, channel_id: i64, delivery_account_id: i64) {
        let now = Utc::now().naive_utc();
        sqlx::query(
            "INSERT INTO channel_destinations \
             (channel_id, provider, delivery_account_id, created_at, updated_at) \
             VALUES (?, 'wechat_ilink', ?, ?, ?)",
        )
        .bind(channel_id)
        .bind(delivery_account_id)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .expect("创建通道微信目的账号失败");
    }

    async fn set_delivery_channel(&self, delivery_id: i64, channel_id: i64) {
        sqlx::query("UPDATE deliveries SET channel_id = ? WHERE id = ?")
            .bind(channel_id)
            .bind(delivery_id)
            .execute(&self.pool)
            .await
            .expect("更新 delivery 通道失败");
    }

    async fn add_delivery(&self, owner_user_id: i64, created_at: NaiveDateTime) -> i64 {
        sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, request_id, mode, primary_provider, hook_type, push_source, \
              source_msgtype, content_text, content_len, status, total_targets, \
              pending_targets, created_at, updated_at) \
             VALUES (?, ?, 'single', 'wechat_ilink', 'github', 'test', 'push', 'body', 4, \
                     'waiting_token', 1, 1, ?, ?)",
        )
        .bind(owner_user_id)
        .bind(format!("req-{}", uuid::Uuid::new_v4().simple()))
        .bind(created_at)
        .bind(created_at)
        .execute(&self.pool)
        .await
        .expect("创建 delivery 失败")
        .last_insert_id() as i64
    }

    #[allow(clippy::too_many_arguments)]
    async fn add_delivery_target(
        &self,
        delivery_id: i64,
        owner_user_id: i64,
        provider: &str,
        delivery_account_id: i64,
        recipient_id: i64,
        recipient_binding_id: Option<i64>,
        status: &str,
        created_at: NaiveDateTime,
    ) -> DeliveryTargetIds {
        let delivered = i64::from(matches!(status, "delivered" | "delivered_unconfirmed"));
        let leg_id = sqlx::query(
            "INSERT INTO delivery_legs \
             (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
              dispatch_state, target_count, delivered_targets, pending_targets, \
              created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'primary', ?, 'ready', 1, ?, ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(owner_user_id)
        .bind(provider)
        .bind(delivery_account_id)
        .bind(if delivered == 1 {
            "succeeded"
        } else {
            "pending"
        })
        .bind(delivered)
        .bind(1 - delivered)
        .bind(created_at)
        .bind(created_at)
        .execute(&self.pool)
        .await
        .expect("创建 delivery leg 失败")
        .last_insert_id() as i64;
        let target_hash = hash_token(&format!(
            "{}-{}-{}",
            self.prefix,
            provider,
            uuid::Uuid::new_v4().simple()
        ));
        let target_id = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, recipient_id, recipient_binding_id, target_kind, \
              target_hash, target_label, status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'recipient', ?, ?, ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(leg_id)
        .bind(recipient_id)
        .bind(recipient_binding_id)
        .bind(target_hash)
        .bind(format!("{provider}-target"))
        .bind(status)
        .bind(created_at)
        .bind(created_at)
        .execute(&self.pool)
        .await
        .expect("创建 delivery target 失败")
        .last_insert_id() as i64;
        DeliveryTargetIds {
            delivery_id,
            target_id,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn add_wechat_delivery_target(
        &self,
        owner_user_id: i64,
        delivery_account_id: i64,
        recipient_id: i64,
        recipient_binding_id: i64,
        created_at: NaiveDateTime,
    ) -> DeliveryTargetIds {
        let delivery_id = self.add_delivery(owner_user_id, created_at).await;
        self.add_delivery_target(
            delivery_id,
            owner_user_id,
            "wechat_ilink",
            delivery_account_id,
            recipient_id,
            Some(recipient_binding_id),
            "pending",
            created_at,
        )
        .await
    }

    async fn add_recipient(&self, owner_user_id: i64) -> i64 {
        self.add_named_recipient(owner_user_id, "recipient").await
    }

    async fn add_named_recipient(&self, owner_user_id: i64, suffix: &str) -> i64 {
        let now = Utc::now().naive_utc();
        sqlx::query(
            "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
             VALUES (?, ?, TRUE, ?, ?)",
        )
        .bind(owner_user_id)
        .bind(format!("{}-{suffix}", self.prefix))
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .expect("创建接收人失败")
        .last_insert_id() as i64
    }

    async fn add_wechat_account(&self, owner_user_id: i64, suffix: &str) -> i64 {
        let credentials = Fixture::credentials(
            &format!("bot-{suffix}-{}", self.prefix),
            &format!("token-{suffix}"),
            &format!("user-{suffix}"),
        );
        self.service()
            .apply_confirmed_login(owner_user_id, None, &credentials, false, Utc::now())
            .await
            .expect("创建微信账号失败")
            .delivery_account_id
    }

    fn service(&self) -> WechatAccountService {
        WechatAccountService::new(self.pool.clone(), Some(self.key.clone()))
    }

    fn binding_service(&self) -> WechatBindingService {
        WechatBindingService::new(self.pool.clone(), Some(self.key.clone()))
    }

    fn inbound_service(&self) -> WechatInboundService {
        WechatInboundService::new(self.pool.clone(), Some(self.key.clone()))
    }

    fn token_store(&self) -> WechatTokenStore {
        WechatTokenStore::new(self.pool.clone())
    }

    fn pending_store(&self) -> WechatPendingStore {
        WechatPendingStore::new(self.pool.clone(), Some(self.key.clone()))
    }

    fn notice_service(&self) -> WechatNoticeService {
        WechatNoticeService::new(self.pool.clone())
    }

    fn credentials(bot_id: &str, token: &str, user_id: &str) -> LoginCredentials {
        LoginCredentials {
            ilink_bot_id: bot_id.to_string(),
            api_base: ApiBase::parse("https://ilinkai.weixin.qq.com").unwrap(),
            ilink_user_id: UserId::new(user_id).unwrap(),
            bot_token: BotToken::new(token).unwrap(),
        }
    }

    async fn account(&self, id: i64) -> qbotmessager::db::models::WechatIlinkAccount {
        queries::wechat_ilink_accounts::find_by_delivery_account_id(&self.pool, id)
            .await
            .expect("查询微信账号失败")
            .expect("微信账号不存在")
    }

    async fn delivery_account(&self, id: i64) -> qbotmessager::db::models::DeliveryAccount {
        queries::delivery_accounts::find_by_id(&self.pool, id)
            .await
            .expect("查询投递账号失败")
            .expect("投递账号不存在")
    }
}

#[tokio::test]
async fn confirmed_login_creates_account_with_encrypted_credentials() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-create").await;
    let bot_id = format!("bot-create-{}", fixture.prefix);
    let credentials = Fixture::credentials(&bot_id, "bot-token-create", "wechat-user-create");
    let (logs, _guard) = capture_logs();

    let result = fixture
        .service()
        .apply_confirmed_login(owner, None, &credentials, false, Utc::now())
        .await
        .expect("首次登录应创建账号");

    assert_eq!(result.outcome, LoginAccountOutcome::Created);
    let account = fixture.account(result.delivery_account_id).await;
    assert_eq!(account.ilink_bot_id, bot_id);
    assert_eq!(account.login_state, "active");
    assert_eq!(
        decrypt_secret(&account.bot_token, Some(&fixture.key)).unwrap(),
        "bot-token-create"
    );
    assert_eq!(
        decrypt_secret(
            account.ilink_user_id.as_deref().expect("应有扫码用户"),
            Some(&fixture.key)
        )
        .unwrap(),
        "wechat-user-create"
    );
    let captured = logs.text();
    assert!(captured.contains("微信投递账号已创建"));
    for sensitive in ["bot-token-create", "wechat-user-create"] {
        assert!(!captured.contains(sensitive), "{captured}");
    }
    let audit_hits: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs \
         WHERE detail LIKE ? OR target_id LIKE ?",
    )
    .bind("%bot-token-create%")
    .bind("%wechat-user-create%")
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(audit_hits, 0);
}

#[tokio::test]
async fn sensitive_wechat_flow_does_not_leak_to_logs_audit_or_previews() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-leak-scan").await;
    let recipient = fixture.add_recipient(owner).await;
    let bot_id = format!("bot-leak-scan-{}", fixture.prefix);
    let bot_token = format!("bot-token-leak-scan-{}", fixture.prefix);
    let user_id = format!("wx-user-leak-scan-{}", fixture.prefix);
    let context_token = format!("context-token-leak-scan-{}", fixture.prefix);
    let (logs, _guard) = capture_logs();

    let account = fixture
        .service()
        .apply_confirmed_login(
            owner,
            None,
            &Fixture::credentials(&bot_id, &bot_token, &user_id),
            false,
            Utc::now(),
        )
        .await
        .expect("创建微信账号失败")
        .delivery_account_id;
    let issued = fixture
        .binding_service()
        .issue(owner, recipient, account, "wechat_ilink", Utc::now())
        .await
        .expect("生成绑定码失败");
    let bind_code = issued.code.expose().to_string();
    let binding_id = match fixture
        .binding_service()
        .consume(
            account,
            "wechat_ilink",
            &issued.code,
            &user_id,
            Some(&context_token),
            Utc::now(),
        )
        .await
        .expect("消费绑定码失败")
    {
        qbotmessager::services::wechat::binding_store::BindingConsumeOutcome::Bound {
            binding_id,
            ..
        } => binding_id,
        other => panic!("绑定应首次成功：{other:?}"),
    };

    let captured = logs.text();
    assert!(captured.contains("微信投递账号已创建"));
    assert!(captured.contains("微信绑定码已生成"));
    for sensitive in [
        bot_token.as_str(),
        user_id.as_str(),
        context_token.as_str(),
        bind_code.as_str(),
    ] {
        assert!(!captured.contains(sensitive), "{captured}");
    }

    let (bot_token_cipher, user_cipher): (String, String) = sqlx::query_as(
        "SELECT bot_token, COALESCE(ilink_user_id, '') FROM wechat_ilink_accounts \
         WHERE delivery_account_id = ?",
    )
    .bind(account)
    .fetch_one(&fixture.pool)
    .await
    .expect("读取微信账号密文失败");
    let (platform_cipher, context_cipher): (String, String) = sqlx::query_as(
        "SELECT platform_user_id, COALESCE(context_token, '') \
         FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("读取接收人绑定密文失败");
    let code_hash: String =
        sqlx::query_scalar("SELECT code_hash FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session.id)
            .fetch_one(&fixture.pool)
            .await
            .expect("读取绑定码哈希失败");
    for cipher in [
        bot_token_cipher.as_str(),
        user_cipher.as_str(),
        platform_cipher.as_str(),
        context_cipher.as_str(),
    ] {
        assert!(cipher.starts_with("enc1:"), "{cipher}");
    }
    for sensitive in [
        bot_token.as_str(),
        user_id.as_str(),
        context_token.as_str(),
        bind_code.as_str(),
    ] {
        for stored in [
            bot_token_cipher.as_str(),
            user_cipher.as_str(),
            platform_cipher.as_str(),
            context_cipher.as_str(),
            code_hash.as_str(),
        ] {
            assert!(!stored.contains(sensitive), "{stored}");
        }
    }

    let now = Utc::now().naive_utc();
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', '消息测试', 'text', '业务消息', 4, \
                 'pending', 1, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-leak-scan-{}", fixture.prefix))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入投递记录失败")
    .last_insert_id() as i64;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', ?, 'primary', 'pending', 'queued', 1, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入投递 leg 失败")
    .last_insert_id() as i64;
    let target_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, recipient_id, recipient_binding_id, target_kind, \
          platform_target, target_hash, target_label, status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'recipient', ?, ?, '接收人', 'pending', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(recipient)
    .bind(binding_id)
    .bind(encrypt_secret(&user_id, Some(&fixture.key)))
    .bind(hash_token(&user_id))
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入投递 target 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO push_logs \
         (owner_user_id, delivery_id, delivery_leg_id, delivery_leg_target_id, \
          delivery_account_id, hook_type, push_source, source_msgtype, target, \
          content_preview, content_len, status, error_message, duration_ms, request_id, created_at) \
         VALUES (?, ?, ?, ?, ?, 'github', '消息测试', 'text', '接收人', '业务消息', 4, \
                 'failed', '微信发送失败', 12, ?, ?)",
    )
    .bind(owner)
    .bind(delivery_id)
    .bind(leg_id)
    .bind(target_id)
    .bind(account)
    .bind(format!("msg-leak-scan-{}", fixture.prefix))
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入兼容日志失败");

    let preview: (String, String, String) = sqlx::query_as(
        "SELECT target, content_preview, COALESCE(error_message, '') FROM push_logs \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(target_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("读取数据库预览失败");
    assert_eq!(
        preview,
        (
            "接收人".to_string(),
            "业务消息".to_string(),
            "微信发送失败".to_string()
        )
    );
    for sensitive in [
        bot_token.as_str(),
        user_id.as_str(),
        context_token.as_str(),
        bind_code.as_str(),
    ] {
        let audit_hits: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs \
             WHERE detail LIKE ? OR target_id LIKE ? OR ip LIKE ?",
        )
        .bind(format!("%{sensitive}%"))
        .bind(format!("%{sensitive}%"))
        .bind(format!("%{sensitive}%"))
        .fetch_one(&fixture.pool)
        .await
        .expect("扫描审计日志失败");
        assert_eq!(audit_hits, 0, "{sensitive}");
    }
}

#[tokio::test]
async fn same_bot_updates_in_place_and_stales_old_contexts() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-same").await;
    let bot_id = format!("bot-same-{}", fixture.prefix);
    let created = fixture
        .service()
        .apply_confirmed_login(
            owner,
            None,
            &Fixture::credentials(&bot_id, "old-token", "old-user"),
            false,
            Utc::now(),
        )
        .await
        .expect("首次登录应成功");
    let recipient = fixture.add_recipient(owner).await;
    let binding_id = fixture
        .add_binding(created.delivery_account_id, recipient, "old-context")
        .await;

    let updated = fixture
        .service()
        .apply_confirmed_login(
            owner,
            Some(created.delivery_account_id),
            &Fixture::credentials(&bot_id, "new-token", "new-user"),
            false,
            Utc::now(),
        )
        .await
        .expect("同机器人应原地更新");

    assert_eq!(updated.delivery_account_id, created.delivery_account_id);
    assert_eq!(
        updated.outcome,
        LoginAccountOutcome::Updated { staled_bindings: 1 }
    );
    let account = fixture.account(created.delivery_account_id).await;
    assert_eq!(
        decrypt_secret(&account.bot_token, Some(&fixture.key)).unwrap(),
        "new-token"
    );
    let stale_at: Option<NaiveDateTime> =
        sqlx::query_scalar("SELECT context_token_stale_at FROM recipient_bindings WHERE id = ?")
            .bind(binding_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert!(stale_at.is_some());
}

#[tokio::test]
async fn context_token_expiry_clears_cipher_and_recipient_delete_cascades() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-token-clear").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "token-clear").await;
    let binding_id = fixture
        .add_binding(account, recipient, "expired-context")
        .await;
    let now = Utc::now();
    let old = now.naive_utc() - chrono::Duration::days(31);
    sqlx::query(
        "UPDATE recipient_bindings SET context_token_captured_at = ?, \
         context_token_stale_at = NULL WHERE id = ?",
    )
    .bind(old)
    .bind(binding_id)
    .execute(&fixture.pool)
    .await
    .unwrap();

    let cleared = fixture
        .token_store()
        .clear_expired(now, 1_000)
        .await
        .unwrap();
    assert!(cleared >= 1);
    let (context_token, context_hash, stale_at): (
        Option<String>,
        Option<String>,
        Option<NaiveDateTime>,
    ) = sqlx::query_as(
        "SELECT context_token, context_token_hash, context_token_stale_at \
         FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert!(context_token.is_none());
    assert!(context_hash.is_none());
    assert!(stale_at.is_some());

    sqlx::query("DELETE FROM recipients WHERE id = ?")
        .bind(recipient)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let remaining: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings WHERE id = ?")
            .bind(binding_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn different_bot_does_not_overwrite_existing_account() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-different").await;
    let bot_id = format!("bot-original-{}", fixture.prefix);
    let created = fixture
        .service()
        .apply_confirmed_login(
            owner,
            None,
            &Fixture::credentials(&bot_id, "original-token", "original-user"),
            false,
            Utc::now(),
        )
        .await
        .expect("首次登录应成功");

    let error = fixture
        .service()
        .apply_confirmed_login(
            owner,
            Some(created.delivery_account_id),
            &Fixture::credentials(
                &format!("bot-other-{}", fixture.prefix),
                "other-token",
                "other-user",
            ),
            false,
            Utc::now(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, WechatAccountError::DifferentBot));
    let account = fixture.account(created.delivery_account_id).await;
    assert_eq!(account.ilink_bot_id, bot_id);
    assert_eq!(
        decrypt_secret(&account.bot_token, Some(&fixture.key)).unwrap(),
        "original-token"
    );
}

#[tokio::test]
async fn owner_change_requires_confirmation_then_updates() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-before").await;
    let next_owner = fixture.user("owner-after").await;
    let bot_id = format!("bot-owner-{}", fixture.prefix);
    let created = fixture
        .service()
        .apply_confirmed_login(
            owner,
            None,
            &Fixture::credentials(&bot_id, "owner-token", "owner-user"),
            false,
            Utc::now(),
        )
        .await
        .expect("首次登录应成功");

    let error = fixture
        .service()
        .apply_confirmed_login(
            next_owner,
            Some(created.delivery_account_id),
            &Fixture::credentials(&bot_id, "owner-token", "owner-user"),
            false,
            Utc::now(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        WechatAccountError::OwnerChangeRequiresConfirmation
    ));
    assert_eq!(
        fixture
            .delivery_account(created.delivery_account_id)
            .await
            .owner_user_id,
        owner
    );

    fixture
        .service()
        .apply_confirmed_login(
            next_owner,
            Some(created.delivery_account_id),
            &Fixture::credentials(&bot_id, "owner-token", "owner-user"),
            true,
            Utc::now(),
        )
        .await
        .expect("确认后应更新所有者");
    assert_eq!(
        fixture
            .delivery_account(created.delivery_account_id)
            .await
            .owner_user_id,
        next_owner
    );
}

#[tokio::test]
async fn poller_cursor_persists_and_login_expiry_stops_account() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-poller-state").await;
    let account = fixture.add_wechat_account(owner, "poller-state").await;
    let polled_at = Utc::now().naive_utc();
    queries::wechat_ilink_accounts::update_cursor_success(
        &fixture.pool,
        account,
        "cursor-before-restart",
        polled_at,
    )
    .await
    .unwrap();

    let active = queries::wechat_ilink_accounts::list_active_for_polling(&fixture.pool, 10_000)
        .await
        .unwrap();
    let restored = active
        .iter()
        .find(|row| row.delivery_account_id == account)
        .expect("active 账号应返回游标");
    assert_eq!(
        restored.get_updates_buf.as_deref(),
        Some("cursor-before-restart")
    );
    assert_eq!(restored.poller_state, "running");
    assert!(restored.last_success_poll_at.is_some());

    queries::wechat_ilink_accounts::mark_login_expired(
        &fixture.pool,
        account,
        Utc::now().naive_utc(),
    )
    .await
    .unwrap();
    let expired = fixture.account(account).await;
    assert_eq!(expired.login_state, "login_expired");
    assert_eq!(expired.poller_state, "stopped");
    assert_eq!(expired.last_error_code.as_deref(), Some("-14"));
    let active = queries::wechat_ilink_accounts::list_active_for_polling(&fixture.pool, 10_000)
        .await
        .unwrap();
    assert!(active.iter().all(|row| row.delivery_account_id != account));
}

#[tokio::test]
async fn inbound_private_message_binds_then_refreshes_only_with_token() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-inbound-token").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "inbound-token").await;
    let issued = fixture
        .binding_service()
        .issue(owner, recipient, account, "wechat_ilink", Utc::now())
        .await
        .unwrap();
    let identity = format!("wx-inbound-{}", fixture.prefix);
    let service = fixture.inbound_service();
    let now = Utc::now();
    let first = InboundText {
        message_id: "message-bind".to_string(),
        from_user_id: UserId::new(&identity).unwrap(),
        original_created_at: now,
        context_token: Some(ContextToken::new("context-bind")),
        text: format!("绑定码 {}", issued.code.expose()),
    };
    assert!(matches!(
        service.handle(account, &first, now).await.unwrap(),
        InboundOutcome::Bound { .. }
    ));
    let (binding_id, context_cipher, context_hash, stale_at): (
        i64,
        String,
        Option<String>,
        Option<NaiveDateTime>,
    ) = sqlx::query_as(
        "SELECT id, context_token, context_token_hash, context_token_stale_at \
         FROM recipient_bindings WHERE delivery_account_id = ? AND platform_user_hash = ?",
    )
    .bind(account)
    .bind(hash_token(&identity))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        decrypt_secret(&context_cipher, Some(&fixture.key)).unwrap(),
        "context-bind"
    );
    assert_eq!(
        context_hash.as_deref(),
        Some(hash_token("context-bind").as_str())
    );
    assert!(stale_at.is_none());

    let refresh = InboundText {
        message_id: "message-refresh".to_string(),
        from_user_id: UserId::new(&identity).unwrap(),
        original_created_at: now,
        context_token: Some(ContextToken::new("context-refresh")),
        text: "普通私聊消息".to_string(),
    };
    assert_eq!(
        service.handle(account, &refresh, now).await.unwrap(),
        InboundOutcome::TokenRefreshed { binding_id }
    );
    let (context_cipher, context_hash): (String, Option<String>) = sqlx::query_as(
        "SELECT context_token, context_token_hash FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        decrypt_secret(&context_cipher, Some(&fixture.key)).unwrap(),
        "context-refresh"
    );
    assert_eq!(
        context_hash.as_deref(),
        Some(hash_token("context-refresh").as_str())
    );

    for message in [
        InboundText {
            message_id: "message-no-context".to_string(),
            from_user_id: UserId::new(&identity).unwrap(),
            original_created_at: now,
            context_token: None,
            text: "没有上下文".to_string(),
        },
        InboundText {
            message_id: "message-empty".to_string(),
            from_user_id: UserId::new(&identity).unwrap(),
            original_created_at: now,
            context_token: Some(ContextToken::new("context-unused")),
            text: "   ".to_string(),
        },
    ] {
        assert_eq!(
            service.handle(account, &message, now).await.unwrap(),
            InboundOutcome::Ignored
        );
    }
    let stored: String =
        sqlx::query_scalar("SELECT context_token FROM recipient_bindings WHERE id = ?")
            .bind(binding_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(
        decrypt_secret(&stored, Some(&fixture.key)).unwrap(),
        "context-refresh"
    );
    let status: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "bound");
}

#[tokio::test]
async fn binding_sessions_store_hashes_and_enforce_unused_quota() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-bind-quota").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "bind-quota").await;
    let service = fixture.binding_service();
    let now = Utc::now();
    let mut issued = Vec::new();
    for _ in 0..MAX_UNUSED_BIND_CODES {
        issued.push(
            service
                .issue(owner, recipient, account, "wechat_ilink", now)
                .await
                .expect("前 5 个绑定码应创建成功"),
        );
    }

    assert!(matches!(
        service
            .issue(owner, recipient, account, "wechat_ilink", now)
            .await
            .unwrap_err(),
        BindingStoreError::TooManyUnused
    ));
    let first = &issued[0];
    assert_eq!(first.code.expose().len(), BIND_CODE_LEN);
    assert_eq!(
        first.session.expires_at,
        first.session.created_at + chrono::Duration::seconds(BIND_CODE_TTL_SECONDS)
    );
    assert_eq!(first.session.code_hash, first.code.hash());
    assert_ne!(first.session.code_hash, first.code.expose());
    let stored_hash: String =
        sqlx::query_scalar("SELECT code_hash FROM recipient_bind_sessions WHERE id = ?")
            .bind(first.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(stored_hash, first.code.hash());
    assert_ne!(stored_hash, first.code.expose());
}

#[tokio::test]
async fn binding_code_is_one_time_and_concurrent_consumers_bind_once() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-bind-concurrent").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "bind-concurrent").await;
    let service = fixture.binding_service();
    let other = fixture.binding_service();
    let (logs, _guard) = capture_logs();
    let issued = service
        .issue(owner, recipient, account, "wechat_ilink", Utc::now())
        .await
        .expect("创建绑定码失败");
    let identity = format!("wx-identity-{}", fixture.prefix);
    let code = issued.code.clone();
    let (first, second) = tokio::join!(
        service.consume(
            account,
            "wechat_ilink",
            &code,
            &identity,
            Some("context-token"),
            Utc::now(),
        ),
        other.consume(
            account,
            "wechat_ilink",
            &code,
            &identity,
            Some("context-token"),
            Utc::now(),
        )
    );
    let outcomes = [first.unwrap(), second.unwrap()];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, BindingConsumeOutcome::Bound { .. }))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, BindingConsumeOutcome::AlreadyBound { .. }))
            .count(),
        1
    );
    let binding_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'wechat_ilink' AND platform_user_hash = ?",
    )
    .bind(account)
    .bind(hash_token(&identity))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(binding_count, 1);
    let binding_id = outcomes
        .iter()
        .find_map(|outcome| match outcome {
            BindingConsumeOutcome::Bound { binding_id, .. } => Some(*binding_id),
            _ => None,
        })
        .expect("应有一个绑定成功结果");
    let (platform_cipher, context_cipher): (String, Option<String>) = sqlx::query_as(
        "SELECT platform_user_id, context_token FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        decrypt_secret(&platform_cipher, Some(&fixture.key)).unwrap(),
        identity
    );
    assert_eq!(
        decrypt_secret(
            context_cipher.as_deref().expect("应保存 context_token"),
            Some(&fixture.key)
        )
        .unwrap(),
        "context-token"
    );

    let replay = service
        .consume(
            account,
            "wechat_ilink",
            &code,
            &identity,
            Some("context-token"),
            Utc::now(),
        )
        .await
        .unwrap();
    assert!(matches!(replay, BindingConsumeOutcome::AlreadyBound { .. }));
    let captured = logs.text();
    assert!(captured.contains("微信绑定码已生成"));
    assert!(captured.contains("微信接收人绑定完成"));
    for sensitive in [issued.code.expose(), identity.as_str(), "context-token"] {
        assert!(!captured.contains(sensitive), "{captured}");
    }
}

#[tokio::test]
async fn five_binding_failures_invalidate_the_session() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-bind-fail").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "bind-fail").await;
    let service = fixture.binding_service();
    let issued = service
        .issue(owner, recipient, account, "wechat_ilink", Utc::now())
        .await
        .unwrap();
    for _ in 0..4 {
        service
            .record_failure(issued.session.id, Utc::now())
            .await
            .unwrap();
    }
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(attempts, 4);

    service
        .record_failure(issued.session.id, Utc::now())
        .await
        .unwrap();
    assert!(matches!(
        service
            .consume(
                account,
                "wechat_ilink",
                &issued.code,
                &format!("identity-{}", fixture.prefix),
                Some("context"),
                Utc::now(),
            )
            .await
            .unwrap(),
        BindingConsumeOutcome::Unavailable
    ));
}

#[tokio::test]
async fn platform_identity_cannot_bind_two_recipients_on_same_account() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-bind-conflict").await;
    let first_recipient = fixture.add_named_recipient(owner, "first").await;
    let second_recipient = fixture.add_named_recipient(owner, "second").await;
    let account = fixture.add_wechat_account(owner, "bind-conflict").await;
    let service = fixture.binding_service();
    let identity = format!("wx-conflict-{}", fixture.prefix);
    let first = service
        .issue(owner, first_recipient, account, "wechat_ilink", Utc::now())
        .await
        .unwrap();
    assert!(matches!(
        service
            .consume(
                account,
                "wechat_ilink",
                &first.code,
                &identity,
                Some("context-1"),
                Utc::now(),
            )
            .await
            .unwrap(),
        BindingConsumeOutcome::Bound { .. }
    ));

    let second = service
        .issue(owner, second_recipient, account, "wechat_ilink", Utc::now())
        .await
        .unwrap();
    assert!(matches!(
        service
            .consume(
                account,
                "wechat_ilink",
                &second.code,
                &identity,
                Some("context-2"),
                Utc::now(),
            )
            .await
            .unwrap(),
        BindingConsumeOutcome::Unavailable
    ));
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'wechat_ilink' AND platform_user_hash = ?",
    )
    .bind(account)
    .bind(hash_token(&identity))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn wechat_binding_requires_context_token() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-bind-context").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "bind-context").await;
    let service = fixture.binding_service();
    let issued = service
        .issue(owner, recipient, account, "wechat_ilink", Utc::now())
        .await
        .unwrap();
    let identity = format!("identity-{}", fixture.prefix);
    let error = service
        .consume(
            account,
            "wechat_ilink",
            &issued.code,
            &identity,
            None,
            Utc::now(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, BindingStoreError::ContextTokenMissing));
    let rendered = format!("{error:?} {error}");
    assert!(!rendered.contains(&identity), "{rendered}");
    assert!(!rendered.contains(issued.code.expose()), "{rendered}");
}

#[tokio::test]
async fn pending_replays_active_messages_in_original_order_with_time_prefix() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-pending-order").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "pending-order").await;
    let qq_account = fixture.add_qq_account(owner, "pending-order-qq").await;
    let binding_id = fixture
        .add_binding(account, recipient, "context-pending-order")
        .await;
    let store = fixture.pending_store();
    let offset = FixedOffset::east_opt(8 * 3600).unwrap();
    let first_at = Utc.with_ymd_and_hms(2026, 1, 1, 1, 0, 0).unwrap();
    let second_at = Utc.with_ymd_and_hms(2026, 1, 1, 1, 1, 0).unwrap();
    let third_at = Utc.with_ymd_and_hms(2026, 1, 1, 1, 2, 0).unwrap();

    let first = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding_id, first_at.naive_utc())
        .await;
    let second = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding_id, second_at.naive_utc())
        .await;
    let third = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding_id, third_at.naive_utc())
        .await;

    fixture
        .add_delivery_target(
            second.delivery_id,
            owner,
            "qq",
            qq_account,
            recipient,
            None,
            "delivered",
            second_at.naive_utc(),
        )
        .await;

    assert!(matches!(
        store
            .stage_context_expired(
                first.target_id,
                "first",
                first_at + chrono::Duration::seconds(1)
            )
            .await
            .unwrap(),
        PendingStageResult::Staged { .. }
    ));
    assert_eq!(
        store
            .stage_context_expired(
                second.target_id,
                "second",
                second_at + chrono::Duration::seconds(1),
            )
            .await
            .unwrap(),
        PendingStageResult::SupersededByProvider
    );
    assert!(matches!(
        store
            .stage_context_expired(
                third.target_id,
                "third",
                third_at + chrono::Duration::seconds(1),
            )
            .await
            .unwrap(),
        PendingStageResult::Staged { .. }
    ));

    let mut sent = Vec::new();
    let report = store
        .replay_for_binding(
            binding_id,
            third_at + chrono::Duration::minutes(1),
            offset,
            |request| {
                sent.push((request.delivery_id, request.body));
                std::future::ready(PendingReplayOutcome::Delivered)
            },
        )
        .await
        .unwrap();

    assert_eq!(report.delivered, 2);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].0, first.delivery_id);
    assert_eq!(sent[1].0, third.delivery_id);
    assert_eq!(
        sent[0].1,
        "延迟送达（原始时间：2026-01-01 09:00:00）\nfirst"
    );
    assert_eq!(
        sent[1].1,
        "延迟送达（原始时间：2026-01-01 09:02:00）\nthird"
    );
    let statuses: Vec<(String,)> = sqlx::query_as(
        "SELECT status FROM wechat_pending_outbox WHERE delivery_id IN (?, ?) ORDER BY delivery_id",
    )
    .bind(first.delivery_id)
    .bind(third.delivery_id)
    .fetch_all(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        statuses,
        vec![("delivered".to_string(),), ("delivered".to_string(),)]
    );
    let superseded: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_pending_outbox WHERE delivery_id = ?",
    )
    .bind(second.delivery_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(superseded, 0);
}

#[tokio::test]
async fn pending_is_cancelled_when_other_provider_succeeds_after_staging() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-pending-superseded").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture
        .add_wechat_account(owner, "pending-superseded")
        .await;
    let qq_account = fixture.add_qq_account(owner, "pending-superseded-qq").await;
    let binding_id = fixture
        .add_binding(account, recipient, "context-pending-superseded")
        .await;
    let store = fixture.pending_store();
    let now = Utc.with_ymd_and_hms(2026, 1, 2, 1, 0, 0).unwrap();
    let first = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding_id, now.naive_utc())
        .await;
    let second = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding_id, now.naive_utc())
        .await;
    let PendingStageResult::Staged { id: first_pending } = store
        .stage_context_expired(first.target_id, "wait-explicit", now)
        .await
        .unwrap()
    else {
        panic!("第一条微信目标应先进入待补发");
    };
    let PendingStageResult::Staged { id: second_pending } = store
        .stage_context_expired(second.target_id, "wait-recheck", now)
        .await
        .unwrap()
    else {
        panic!("第二条微信目标应先进入待补发");
    };

    for delivery_id in [first.delivery_id, second.delivery_id] {
        fixture
            .add_delivery_target(
                delivery_id,
                owner,
                "qq",
                qq_account,
                recipient,
                None,
                "delivered",
                now.naive_utc(),
            )
            .await;
    }
    assert_eq!(
        store
            .cancel_after_provider_success(first.delivery_id, recipient, now)
            .await
            .unwrap(),
        1
    );
    let mut sent = Vec::new();
    let report = store
        .replay_for_binding(
            binding_id,
            now + chrono::Duration::seconds(1),
            FixedOffset::east_opt(8 * 3600).unwrap(),
            |request| {
                sent.push(request.pending_id);
                std::future::ready(PendingReplayOutcome::Delivered)
            },
        )
        .await
        .unwrap();

    assert!(sent.is_empty());
    assert_eq!(report.delivered, 0);
    let rows: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, status, cancel_reason FROM wechat_pending_outbox \
         WHERE id IN (?, ?) ORDER BY id",
    )
    .bind(first_pending)
    .bind(second_pending)
    .fetch_all(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(_, status, _)| status == "cancelled"));
    assert!(
        rows.iter()
            .all(|(_, _, reason)| reason.as_deref() == Some("superseded_by_provider"))
    );
}

#[tokio::test]
async fn pending_expiry_prevents_replay_and_manual_cancel_releases_claim() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-pending-expire").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "pending-expire").await;
    let binding_id = fixture
        .add_binding(account, recipient, "context-pending-expire")
        .await;
    let store = fixture.pending_store();
    let now = Utc.with_ymd_and_hms(2026, 1, 3, 1, 0, 0).unwrap();
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding_id, now.naive_utc())
        .await;
    let PendingStageResult::Staged { id: pending_id } = store
        .stage_context_expired(target.target_id, "expired", now)
        .await
        .unwrap()
    else {
        panic!("微信目标应先进入待补发");
    };
    sqlx::query("UPDATE wechat_pending_outbox SET expires_at = ? WHERE id = ?")
        .bind((now - chrono::Duration::seconds(1)).naive_utc())
        .bind(pending_id)
        .execute(&fixture.pool)
        .await
        .unwrap();

    let mut sent = Vec::new();
    let report = store
        .replay_for_binding(
            binding_id,
            now,
            FixedOffset::east_opt(8 * 3600).unwrap(),
            |request| {
                sent.push(request.pending_id);
                std::future::ready(PendingReplayOutcome::Delivered)
            },
        )
        .await
        .unwrap();
    assert!(sent.is_empty());
    assert_eq!(report, Default::default());
    let status: String =
        sqlx::query_scalar("SELECT status FROM wechat_pending_outbox WHERE id = ?")
            .bind(pending_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "expired");

    let target = fixture
        .add_wechat_delivery_target(
            owner,
            account,
            recipient,
            binding_id,
            (now + chrono::Duration::minutes(1)).naive_utc(),
        )
        .await;
    let PendingStageResult::Staged { id: pending_id } = store
        .stage_context_expired(
            target.target_id,
            "manual-cancel",
            now + chrono::Duration::minutes(1),
        )
        .await
        .unwrap()
    else {
        panic!("第二条微信目标应进入待补发");
    };
    assert_eq!(
        store
            .cancel(
                pending_id,
                PendingCancelReason::Manual,
                now + chrono::Duration::minutes(2),
            )
            .await
            .unwrap(),
        1
    );
    assert!(
        store
            .claim_next_for_binding(binding_id, now + chrono::Duration::minutes(3))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn pending_claim_is_atomic_for_one_binding() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-pending-claim").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "pending-claim").await;
    let binding_id = fixture
        .add_binding(account, recipient, "context-pending-claim")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 4, 1, 0, 0).unwrap();
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding_id, now.naive_utc())
        .await;
    let first = fixture.pending_store();
    let second = fixture.pending_store();
    first
        .stage_context_expired(target.target_id, "atomic", now)
        .await
        .unwrap();

    let (left, right) = tokio::join!(
        first.claim_next_for_binding(binding_id, now),
        second.claim_next_for_binding(binding_id, now)
    );
    let claimed = [left.unwrap(), right.unwrap()];
    assert_eq!(claimed.iter().filter(|row| row.is_some()).count(), 1);
}

#[tokio::test]
async fn near_expiry_reminder_is_appended_to_real_body_once_per_token() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-notice-near").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "notice-near").await;
    let binding = fixture
        .add_binding(account, recipient, "context-notice-near")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 5, 1, 0, 0).unwrap();
    sqlx::query("UPDATE recipient_bindings SET context_token_captured_at = ? WHERE id = ?")
        .bind((now - chrono::Duration::hours(21)).naive_utc())
        .bind(binding)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
        .await;
    let notices = fixture.notice_service();
    let before: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices WHERE recipient_id = ?",
    )
    .bind(recipient)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(before, 0);

    assert_eq!(
        notices
            .append_near_expiry(
                target.target_id,
                "告警正文",
                now - chrono::Duration::hours(2)
            )
            .await
            .unwrap(),
        "告警正文"
    );
    assert_eq!(
        notices
            .append_near_expiry(target.target_id, "告警正文", now)
            .await
            .unwrap(),
        format!("告警正文\n\n{WECHAT_NEAR_EXPIRY_NOTICE}")
    );
    assert_eq!(
        notices
            .append_near_expiry(target.target_id, "后续正文", now)
            .await
            .unwrap(),
        "后续正文"
    );

    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT notice_type, status, token_hash FROM delivery_notices \
         WHERE recipient_id = ? ORDER BY id",
    )
    .bind(recipient)
    .fetch_all(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "near_expiry");
    assert_eq!(rows[0].1, "attached");
    assert_eq!(
        rows[0].2.as_deref(),
        Some(hash_token("context-notice-near").as_str())
    );
}

#[tokio::test]
async fn dual_channel_near_expiry_reminder_uses_qq_body_only_once() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-notice-qq").await;
    let recipient = fixture.add_recipient(owner).await;
    let wechat_account = fixture.add_wechat_account(owner, "notice-qq-wechat").await;
    let qq_account = fixture.add_qq_account(owner, "notice-qq-qq").await;
    let binding = fixture
        .add_binding(wechat_account, recipient, "context-notice-qq")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 6, 1, 0, 0).unwrap();
    sqlx::query("UPDATE recipient_bindings SET context_token_captured_at = ? WHERE id = ?")
        .bind((now - chrono::Duration::hours(21)).naive_utc())
        .bind(binding)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let channel = fixture.add_channel(owner).await;
    fixture
        .add_channel_destination(channel, wechat_account)
        .await;
    let delivery = fixture.add_delivery(owner, now.naive_utc()).await;
    fixture.set_delivery_channel(delivery, channel).await;
    let wechat = fixture
        .add_delivery_target(
            delivery,
            owner,
            "wechat_ilink",
            wechat_account,
            recipient,
            Some(binding),
            "pending",
            now.naive_utc(),
        )
        .await;
    let qq = fixture
        .add_delivery_target(
            delivery,
            owner,
            "qq",
            qq_account,
            recipient,
            None,
            "pending",
            now.naive_utc(),
        )
        .await;
    let notices = fixture.notice_service();

    assert_eq!(
        notices
            .append_near_expiry(qq.target_id, "告警正文", now)
            .await
            .unwrap(),
        format!("告警正文\n\n{QQ_NEAR_EXPIRY_NOTICE}")
    );
    assert_eq!(
        notices
            .append_near_expiry(wechat.target_id, "告警正文", now)
            .await
            .unwrap(),
        "告警正文"
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices WHERE recipient_id = ?",
    )
    .bind(recipient)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn context_token_refresh_resets_send_count() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-quota-refresh").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "quota-refresh").await;
    let binding = fixture
        .add_binding(account, recipient, "context-quota-refresh")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 9, 2, 0, 0).unwrap();
    sqlx::query("UPDATE recipient_bindings SET context_token_send_count = 7 WHERE id = ?")
        .bind(binding)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let token = "context-quota-refresh-new";
    let cipher = encrypt_secret(token, Some(fixture.key.as_str()));

    queries::recipient_bindings::update_context_token(
        &fixture.pool,
        binding,
        &cipher,
        &hash_token(token),
        now.naive_utc(),
        now.naive_utc(),
    )
    .await
    .unwrap();

    let count: i32 =
        sqlx::query_scalar("SELECT context_token_send_count FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn quota_reminder_is_appended_on_ninth_successful_send() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-quota-reminder").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "quota-reminder").await;
    let binding = fixture
        .add_binding(account, recipient, "context-quota-reminder")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 9, 3, 0, 0).unwrap();
    sqlx::query("UPDATE recipient_bindings SET context_token_send_count = 8 WHERE id = ?")
        .bind(binding)
        .execute(&fixture.pool)
        .await
        .unwrap();

    let context = prepare_quota(&fixture.pool, binding)
        .await
        .unwrap()
        .expect("应读取额度上下文");
    assert!(context.reminder);
    assert_eq!(
        append_reminder_if_due("业务正文", &context),
        format!("业务正文\n\n{WECHAT_CONTEXT_QUOTA_NOTICE}")
    );
    assert!(WECHAT_CONTEXT_QUOTA_NOTICE.starts_with("> **"));
    assert!(WECHAT_CONTEXT_QUOTA_NOTICE.ends_with("**"));

    record_quota_success(&fixture.pool, &context, now)
        .await
        .unwrap();
    let count: i32 =
        sqlx::query_scalar("SELECT context_token_send_count FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 9);
    let notice: (String, String) = sqlx::query_as(
        "SELECT notice_type, status FROM delivery_notices \
         WHERE recipient_id = ? AND notice_type = 'context_quota'",
    )
    .bind(recipient)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(notice, ("context_quota".to_string(), "sent".to_string()));

    let after = prepare_quota(&fixture.pool, binding)
        .await
        .unwrap()
        .expect("应读取第 10 次发送前的额度上下文");
    assert!(!after.reminder);
    record_quota_success(&fixture.pool, &after, now)
        .await
        .unwrap();
    let notices: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices \
         WHERE recipient_id = ? AND notice_type = 'context_quota'",
    )
    .bind(recipient)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(notices, 1);

    sqlx::query("UPDATE recipient_bindings SET context_token_send_count = 3 WHERE id = ?")
        .bind(binding)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let custom = qbotmessager::services::wechat::prepare_with_policy(
        &fixture.pool,
        binding,
        qbotmessager::services::wechat::WechatQuotaPolicy {
            send_limit: 5,
            reminder_at: 4,
        },
    )
    .await
    .unwrap()
    .expect("应读取自定义额度上下文");
    assert!(custom.reminder);
}

#[tokio::test]
async fn three_pending_messages_consume_quota_without_recovery_confirmation() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-quota-pending").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "quota-pending").await;
    let binding = fixture
        .add_binding(account, recipient, "context-quota-pending")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 9, 4, 0, 0).unwrap();
    let pending = fixture.pending_store();
    let mut targets = Vec::new();
    for index in 0..3 {
        let target = fixture
            .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
            .await;
        pending
            .stage_context_expired(target.target_id, &format!("待补发 {index}"), now)
            .await
            .unwrap();
        targets.push(target);
    }
    assert_eq!(
        fixture
            .notice_service()
            .confirm_recovery(binding, now, |text| async move {
                let _ = text;
                Ok(())
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Pending
    );

    let report = pending
        .replay_for_binding(
            binding,
            now + chrono::Duration::seconds(1),
            FixedOffset::east_opt(8 * 3600).unwrap(),
            |_| std::future::ready(PendingReplayOutcome::Delivered),
        )
        .await
        .unwrap();
    assert_eq!(report.delivered, 3);
    let count: i32 =
        sqlx::query_scalar("SELECT context_token_send_count FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 3);
    let recovery_notices: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices \
         WHERE recipient_id = ? AND notice_type = 'recovery_confirmed'",
    )
    .bind(recipient)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(recovery_notices, 0);
}

#[tokio::test]
async fn recovery_confirmation_waits_for_pending_and_dedupes_per_token() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-notice-recovery").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "notice-recovery").await;
    let binding = fixture
        .add_binding(account, recipient, "context-notice-recovery")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 7, 1, 0, 0).unwrap();
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
        .await;
    let pending = fixture.pending_store();
    pending
        .stage_context_expired(target.target_id, "待恢复", now)
        .await
        .unwrap();
    let notices = fixture.notice_service();
    let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let sent_for_pending = sent.clone();
    assert_eq!(
        notices
            .confirm_recovery(binding, now, move |text| {
                let sent = sent_for_pending.clone();
                async move {
                    sent.lock().unwrap().push(text);
                    Ok(())
                }
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Pending
    );
    assert!(sent.lock().unwrap().is_empty());

    pending
        .replay_for_binding(
            binding,
            now + chrono::Duration::seconds(1),
            FixedOffset::east_opt(8 * 3600).unwrap(),
            |_| std::future::ready(PendingReplayOutcome::Delivered),
        )
        .await
        .unwrap();
    let sent_for_confirm = sent.clone();
    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(2), move |text| {
                let sent = sent_for_confirm.clone();
                async move {
                    sent.lock().unwrap().push(text);
                    Ok(())
                }
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Sent
    );
    assert_eq!(
        sent.lock().unwrap().as_slice(),
        [RECOVERY_CONFIRMATION.to_string()]
    );
    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(3), |_| {
                std::future::ready(Err(()))
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::AlreadyConfirmed
    );
    let status: String = sqlx::query_scalar(
        "SELECT status FROM delivery_notices WHERE recipient_id = ? \
         AND notice_type = 'recovery_confirmed'",
    )
    .bind(recipient)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "sent");
}

#[tokio::test]
async fn keepalive_notice_is_due_by_recipient_interval_and_deduped() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-notice-keepalive").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "notice-keepalive").await;
    let binding = fixture
        .add_binding(account, recipient, "context-notice-keepalive")
        .await;
    let captured_at = Utc.with_ymd_and_hms(2026, 1, 8, 1, 0, 0).unwrap();
    sqlx::query("UPDATE recipient_bindings SET context_token_captured_at = ? WHERE id = ?")
        .bind(captured_at.naive_utc())
        .bind(binding)
        .execute(&fixture.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE recipients SET keepalive_interval_seconds = 3600 WHERE id = ?")
        .bind(recipient)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let notices = fixture.notice_service();

    assert_eq!(
        notices
            .send_due_keepalive(captured_at + chrono::Duration::seconds(3599), 10, |_| {
                std::future::ready(Err(()))
            })
            .await
            .unwrap(),
        Default::default()
    );
    let report = notices
        .send_due_keepalive(captured_at + chrono::Duration::seconds(3600), 10, |claim| {
            assert_eq!(claim.recipient_id, recipient);
            assert_eq!(claim.delivery_account_id, account);
            assert_eq!(claim.body, KEEPALIVE_NOTICE);
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    assert_eq!(report.sent, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(
        notices
            .send_due_keepalive(captured_at + chrono::Duration::seconds(3601), 10, |_| {
                std::future::ready(Ok(()))
            })
            .await
            .unwrap(),
        Default::default()
    );
    let notice: (String, String) =
        sqlx::query_as("SELECT status, body FROM delivery_notices WHERE recipient_id = ?")
            .bind(recipient)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(notice.0, "sent");
    assert_eq!(notice.1, KEEPALIVE_NOTICE);
    let captured: NaiveDateTime =
        sqlx::query_scalar("SELECT context_token_captured_at FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(captured, captured_at.naive_utc());
}

#[tokio::test]
async fn poller_stall_triggers_p0_and_recovery_resolves() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-health-stall").await;
    let account = fixture.add_wechat_account(owner, "health-stall").await;
    let started = Utc.with_ymd_and_hms(2026, 1, 9, 1, 0, 0).unwrap();
    let mut health = PollerHealth::new(started, 5 * 60);
    assert!(
        health
            .on_failure(started + chrono::Duration::seconds(299))
            .is_none()
    );
    let stall = health
        .on_failure(started + chrono::Duration::seconds(300))
        .expect("5 分钟边界必须触发 P0");
    let store = WechatHealthStore::new(fixture.pool.clone());
    store.record(account, stall.clone()).await.unwrap();
    store.record(account, stall).await.unwrap();

    let row = fixture.account(account).await;
    assert_eq!(row.poller_state, "stalled");
    assert_eq!(row.last_error_code.as_deref(), Some("poller_stalled"));
    let alert =
        queries::system_alerts::find_by_dedupe_key(&fixture.pool, &poller_alert_key(account))
            .await
            .unwrap()
            .expect("必须写入 poller P0 告警");
    assert_eq!(alert.severity, "P0");
    assert_eq!(alert.alert_type, "wechat_poller_stalled");
    assert_eq!(alert.status, "firing");
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM system_alerts WHERE dedupe_key = ?",
    )
    .bind(poller_alert_key(account))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);

    for update in health.on_success(started + chrono::Duration::seconds(400)) {
        store.record(account, update).await.unwrap();
    }
    let row = fixture.account(account).await;
    assert_eq!(row.poller_state, "running");
    assert_eq!(
        row.last_success_poll_at,
        Some((started + chrono::Duration::seconds(400)).naive_utc())
    );
    let alert =
        queries::system_alerts::find_by_dedupe_key(&fixture.pool, &poller_alert_key(account))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(alert.status, "resolved");
    assert!(alert.resolved_at.is_some());

    store
        .record(
            account,
            PollerHealthUpdate::LoginExpired {
                at: started + chrono::Duration::seconds(500),
            },
        )
        .await
        .unwrap();
    let login =
        queries::system_alerts::find_by_dedupe_key(&fixture.pool, &login_alert_key(account))
            .await
            .unwrap()
            .expect("登录失效必须写入 P0");
    assert_eq!(login.severity, "P0");
    assert_eq!(login.status, "firing");
    let row = fixture.account(account).await;
    assert_eq!(row.login_state, "login_expired");
    assert_eq!(row.poller_state, "stopped");

    for update in health.on_success(started + chrono::Duration::seconds(600)) {
        store.record(account, update).await.unwrap();
    }
    let login =
        queries::system_alerts::find_by_dedupe_key(&fixture.pool, &login_alert_key(account))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(login.status, "resolved");
}
