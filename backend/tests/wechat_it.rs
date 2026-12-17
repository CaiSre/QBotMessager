//! 微信 iLink 协议与生产持久化集成测试。
//!
//! 套件使用独立数据库 `qbot_test_wechat`。当前覆盖账号归并的四个分支；
//! 后续 poller、绑定、token、pending、notice 与告警测试共用本套件夹具。

mod common;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration as StdDuration;

use actix_web::http::StatusCode;
use actix_web::http::header;
use actix_web::test::{self, TestRequest};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use qbotmessager::auth::sessions;
use qbotmessager::config::{Config, RetentionPolicy};
use qbotmessager::crypto::{decrypt_secret, encrypt_secret, hash_token};
use qbotmessager::db::models::{ROLE_USER, STATUS_ACTIVE};
use qbotmessager::db::queries;
use qbotmessager::services::retention;
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::services::wechat::WechatQuotaPolicy;
use qbotmessager::services::wechat::account::{
    LoginAccountOutcome, WechatAccountError, WechatAccountService,
};
use qbotmessager::services::wechat::binding::{
    BIND_CODE_LEN, BIND_CODE_TTL_SECONDS, BindCode, MAX_UNUSED_BIND_CODES,
};
use qbotmessager::services::wechat::binding_store::{
    BindingConsumeOutcome, BindingStoreError, WechatBindingService,
};
use qbotmessager::services::wechat::client::{
    ApiBase, BotToken, InboundMessage, UpdatesBatch, UserId, WechatError, WechatErrorKind,
};
use qbotmessager::services::wechat::health_store::{
    WechatHealthStore, login_alert_key, poller_alert_key,
};
use qbotmessager::services::wechat::inbound::{InboundOutcome, WechatInboundService};
use qbotmessager::services::wechat::login::LoginCredentials;
use qbotmessager::services::wechat::notice_store::{
    NoticeError, NoticeSendOutcome, RecoveryNoticeOutcome, WechatNoticeService,
};
use qbotmessager::services::wechat::pending_store::{
    PendingReplayOutcome, PendingStageResult, WechatPendingStore,
};
use qbotmessager::services::wechat::poller::{
    InboundText, Poller, PollerBackend, PollerConfig, PollerExit, PollerHealth, PollerHealthUpdate,
};
use qbotmessager::services::wechat::runtime::{CancellationToken, PollerAccount};
use qbotmessager::services::wechat::token::{
    ContextToken, KEEPALIVE_NOTICE, PendingCancelReason, RECOVERY_CONFIRMATION,
    WECHAT_PRE_EXPIRY_NOTICE, append_reminder,
};
use qbotmessager::state::AppState;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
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

    fn pending_store(&self) -> WechatPendingStore {
        WechatPendingStore::new(self.pool.clone(), Some(self.key.clone()))
    }

    fn notice_service(&self) -> WechatNoticeService {
        WechatNoticeService::new(self.pool.clone())
    }

    async fn set_binding_captured_at(&self, binding_id: i64, at: chrono::DateTime<Utc>) {
        sqlx::query("UPDATE recipient_bindings SET context_token_captured_at = ? WHERE id = ?")
            .bind(at.naive_utc())
            .bind(binding_id)
            .execute(&self.pool)
            .await
            .expect("更新 context_token 捕获时间失败");
    }

    async fn set_binding_send_count(&self, binding_id: i64, count: i32) {
        sqlx::query("UPDATE recipient_bindings SET context_token_send_count = ? WHERE id = ?")
            .bind(count)
            .bind(binding_id)
            .execute(&self.pool)
            .await
            .expect("更新 context_token 出站计数失败");
    }

    async fn set_binding_keepalive(&self, binding_id: i64, enabled: bool) {
        sqlx::query("UPDATE recipient_bindings SET keepalive_enabled = ? WHERE id = ?")
            .bind(enabled)
            .bind(binding_id)
            .execute(&self.pool)
            .await
            .expect("更新保活开关失败");
    }

    async fn set_binding_recovery_pending(&self, binding_id: i64, pending: bool) {
        sqlx::query("UPDATE recipient_bindings SET context_recovery_pending = ? WHERE id = ?")
            .bind(pending)
            .bind(binding_id)
            .execute(&self.pool)
            .await
            .expect("更新恢复待确认标记失败");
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
          platform_target, target_hash, target_label, status, attempts, error_message, \
          duration_ms, completed_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'recipient', ?, ?, '接收人', 'failed', 1, '微信发送失败', \
                 12, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(recipient)
    .bind(binding_id)
    .bind(encrypt_secret(&user_id, Some(&fixture.key)))
    .bind(hash_token(&user_id))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("插入投递 target 失败")
    .last_insert_id() as i64;

    let result: (String, String, String) = sqlx::query_as(
        "SELECT t.target_label, COALESCE(d.content_text, ''), COALESCE(t.error_message, '') \
         FROM delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id \
         WHERE t.id = ?",
    )
    .bind(target_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("读取投递结果失败");
    assert_eq!(
        result,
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
    let previous_poll = Utc
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .unwrap()
        .naive_utc();
    sqlx::query(
        "UPDATE wechat_ilink_accounts SET get_updates_buf = 'cursor-old', \
         last_success_poll_at = ?, last_error_code = 'network', \
         last_error_message = '旧错误', poller_state = 'running' \
         WHERE delivery_account_id = ?",
    )
    .bind(previous_poll)
    .bind(created.delivery_account_id)
    .execute(&fixture.pool)
    .await
    .unwrap();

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
    assert!(account.get_updates_buf.is_none());
    assert!(account.last_success_poll_at.is_none());
    assert!(account.last_error_code.is_none());
    assert!(account.last_error_message.is_none());
    assert_eq!(account.poller_state, "stopped");
    assert_eq!(account.login_state, "active");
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

    let staled = queries::recipient_bindings::mark_context_stale_for_account(
        &fixture.pool,
        account,
        now.naive_utc(),
    )
    .await
    .unwrap();
    assert_eq!(staled, 1);
    let (context_token, stale_at): (Option<String>, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT context_token, context_token_stale_at FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert!(context_token.is_some());
    assert!(stale_at.is_some());

    let old = now.naive_utc() - chrono::Duration::days(31);
    let recent_stale = now.naive_utc() - chrono::Duration::days(1);
    sqlx::query(
        "UPDATE recipient_bindings SET context_token_captured_at = ?, \
         context_token_stale_at = ? WHERE id = ?",
    )
    .bind(old)
    .bind(recent_stale)
    .bind(binding_id)
    .execute(&fixture.pool)
    .await
    .unwrap();

    let report =
        retention::cleanup_once(&fixture.pool, &RetentionPolicy::default(), now.naive_utc())
            .await
            .unwrap();
    assert!(report.stale_context_tokens >= 1);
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
async fn inbound_message_uses_original_time_and_logs_ignored_reasons() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-inbound-original").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "inbound-original").await;
    let issued = fixture
        .binding_service()
        .issue(owner, recipient, account, "wechat_ilink", Utc::now())
        .await
        .unwrap();
    let identity = format!("wx-independent-{}", fixture.prefix);
    let service = fixture.inbound_service();
    let now = Utc::now();
    let first_time = Utc
        .timestamp_opt(now.timestamp() - 900, 0)
        .single()
        .unwrap();
    let first = InboundText {
        message_id: "message-original-bind".to_string(),
        from_user_id: UserId::new(&identity).unwrap(),
        original_created_at: first_time,
        context_token: Some(ContextToken::new("context-original-bind")),
        text: format!("绑定码 {}", issued.code.expose()),
    };
    assert!(matches!(
        service.handle(account, &first, now).await.unwrap(),
        InboundOutcome::Bound { .. }
    ));
    let (binding_id, captured): (i64, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT id, context_token_captured_at FROM recipient_bindings \
         WHERE delivery_account_id = ? AND platform_user_hash = ?",
    )
    .bind(account)
    .bind(hash_token(&identity))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        captured,
        Some(first_time.naive_utc()),
        "新绑定应以入站消息原始时间作为上下文捕获时间"
    );

    let second_time = Utc
        .timestamp_opt(first_time.timestamp() + 600, 0)
        .single()
        .unwrap();
    let refresh = InboundText {
        message_id: "message-original-refresh".to_string(),
        from_user_id: UserId::new(&identity).unwrap(),
        original_created_at: second_time,
        context_token: Some(ContextToken::new("context-original-refresh")),
        text: "普通私聊消息".to_string(),
    };
    assert_eq!(
        service.handle(account, &refresh, now).await.unwrap(),
        InboundOutcome::TokenRefreshed { binding_id }
    );
    let captured: Option<NaiveDateTime> =
        sqlx::query_scalar("SELECT context_token_captured_at FROM recipient_bindings WHERE id = ?")
            .bind(binding_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(
        captured,
        Some(second_time.naive_utc()),
        "刷新上下文应持久化最新入站消息的原始时间"
    );

    let (logs, _log_guard) = capture_logs();
    for message in [
        InboundText {
            message_id: "message-missing-context".to_string(),
            from_user_id: UserId::new(&identity).unwrap(),
            original_created_at: second_time,
            context_token: None,
            text: "普通私聊秘密正文".to_string(),
        },
        InboundText {
            message_id: "   ".to_string(),
            from_user_id: UserId::new(&identity).unwrap(),
            original_created_at: second_time,
            context_token: Some(ContextToken::new("context-ignored-secret")),
            text: "普通私聊消息".to_string(),
        },
    ] {
        assert_eq!(
            service.handle(account, &message, now).await.unwrap(),
            InboundOutcome::Ignored
        );
    }
    let captured_logs = logs.text();
    assert!(
        captured_logs.contains("missing_context_token"),
        "{captured_logs}"
    );
    assert!(
        captured_logs.contains("missing_message_id"),
        "{captured_logs}"
    );
    for sensitive in [
        identity.as_str(),
        "普通私聊秘密正文",
        "context-ignored-secret",
        "context-original-refresh",
    ] {
        assert!(!captured_logs.contains(sensitive), "{captured_logs}");
    }
    let stored: String =
        sqlx::query_scalar("SELECT context_token FROM recipient_bindings WHERE id = ?")
            .bind(binding_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(
        decrypt_secret(&stored, Some(&fixture.key)).unwrap(),
        "context-original-refresh"
    );
}

type PollerTestFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, WechatError>> + Send + 'a>>;

struct ScriptedPollerBackend {
    inbound: WechatInboundService,
    account_id: i64,
    updates: Mutex<VecDeque<Result<UpdatesBatch, WechatError>>>,
    persisted: Mutex<Vec<String>>,
}

impl PollerBackend for ScriptedPollerBackend {
    fn get_updates<'a>(&'a self, _cursor: &'a str) -> PollerTestFuture<'a, UpdatesBatch> {
        Box::pin(async move {
            self.updates.lock().unwrap().pop_front().unwrap_or_else(|| {
                Err(WechatError {
                    kind: WechatErrorKind::LoginExpired,
                    code: Some(-14),
                    retryable: false,
                    http_status: None,
                    message: "login expired".to_string(),
                })
            })
        })
    }

    fn handle_private_text<'a>(&'a self, text: &'a InboundText) -> PollerTestFuture<'a, ()> {
        Box::pin(async move {
            self.inbound
                .handle(self.account_id, text, Utc::now())
                .await
                .map_err(|_| WechatError {
                    kind: WechatErrorKind::Server,
                    code: None,
                    retryable: true,
                    http_status: None,
                    message: "inbound storage error".to_string(),
                })?;
            Ok(())
        })
    }

    fn persist_cursor<'a>(
        &'a self,
        cursor: &'a str,
        _polled_at: DateTime<Utc>,
    ) -> PollerTestFuture<'a, ()> {
        Box::pin(async move {
            self.persisted.lock().unwrap().push(cursor.to_string());
            Ok(())
        })
    }

    fn report_health<'a>(&'a self, _update: PollerHealthUpdate) -> PollerTestFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn poller_dedupes_message_id_and_logs_missing_context_token() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-inbound-poller").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "inbound-poller").await;
    let binding = fixture
        .add_binding(account, recipient, "context-poller-original")
        .await;
    let identity = format!("{}-user", fixture.prefix);
    let now = Utc::now();
    let first_time = Utc
        .timestamp_opt(now.timestamp() - 600, 0)
        .single()
        .unwrap();
    let duplicate_time = Utc
        .timestamp_opt(now.timestamp() - 300, 0)
        .single()
        .unwrap();
    let message = |id: &str, token: Option<&str>, time: DateTime<Utc>, text: &str| InboundMessage {
        message_id: Some(id.to_string()),
        from_user_id: Some(UserId::new(&identity).unwrap()),
        group_id: None,
        message_type: Some(1),
        create_time_ms: Some(time.timestamp_millis()),
        context_token: token.map(ContextToken::new),
        text: Some(text.to_string()),
    };
    let backend = ScriptedPollerBackend {
        inbound: fixture.inbound_service(),
        account_id: account,
        updates: Mutex::new(VecDeque::from([
            Ok(UpdatesBatch {
                cursor: Some("cursor-1".to_string()),
                messages: vec![message(
                    "message-dedupe",
                    Some("context-poller-first"),
                    first_time,
                    "普通私聊消息",
                )],
                longpolling_timeout_ms: None,
            }),
            Ok(UpdatesBatch {
                cursor: Some("cursor-2".to_string()),
                messages: vec![message(
                    "message-dedupe",
                    Some("context-poller-duplicate"),
                    duplicate_time,
                    "普通私聊消息",
                )],
                longpolling_timeout_ms: None,
            }),
            Ok(UpdatesBatch {
                cursor: Some("cursor-3".to_string()),
                messages: vec![message(
                    "message-missing-context",
                    None,
                    duplicate_time,
                    "普通私聊消息",
                )],
                longpolling_timeout_ms: None,
            }),
        ])),
        persisted: Mutex::new(Vec::new()),
    };
    let poller = Poller::new(
        account,
        String::new(),
        PollerConfig {
            initial_backoff: StdDuration::from_millis(1),
            max_backoff: StdDuration::from_millis(2),
            stall_seconds: 300,
            dedupe_capacity: 16,
        },
    );
    let (logs, _log_guard) = capture_logs();
    let exit = poller.run(&backend, CancellationToken::new()).await;
    assert_eq!(exit, PollerExit::LoginExpired);
    assert_eq!(
        backend.persisted.lock().unwrap().as_slice(),
        ["cursor-1", "cursor-2", "cursor-3"]
    );
    let captured_logs = logs.text();
    assert!(
        captured_logs.contains("missing_context_token"),
        "{captured_logs}"
    );
    assert!(!captured_logs.contains(&identity), "{captured_logs}");
    let (cipher, captured): (String, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT context_token, context_token_captured_at FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        decrypt_secret(&cipher, Some(&fixture.key)).unwrap(),
        "context-poller-first",
        "重复消息 ID 不得再次刷新 context_token"
    );
    assert_eq!(captured, Some(first_time.naive_utc()));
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
async fn consume_rejects_invalid_wechat_user_id_and_trims_valid_one() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-bind-userid").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "bind-userid").await;
    let service = fixture.binding_service();
    let issued = service
        .issue(owner, recipient, account, "wechat_ilink", Utc::now())
        .await
        .expect("创建绑定码失败");
    let overlong = "x".repeat(257);
    for invalid in ["", "   ", "bad\nuser", overlong.as_str()] {
        let outcome = service
            .consume(
                account,
                "wechat_ilink",
                &issued.code,
                invalid,
                Some("context-token"),
                Utc::now(),
            )
            .await
            .expect("消费非法微信用户 ID 失败");
        assert_eq!(
            outcome,
            BindingConsumeOutcome::Unavailable,
            "非法 UserId 应统一返回不可用：{invalid:?}"
        );
    }
    let binding_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'wechat_ilink'",
    )
    .bind(account)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(binding_count, 0, "非法 UserId 不得落库");
    let session_status: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(session_status, "pending");

    let identity = format!("wx-userid-{}", fixture.prefix);
    let outcome = service
        .consume(
            account,
            "wechat_ilink",
            &issued.code,
            &format!("  {identity}  "),
            Some("context-token"),
            Utc::now(),
        )
        .await
        .expect("消费合法微信用户 ID 失败");
    let BindingConsumeOutcome::Bound { binding_id, .. } = outcome else {
        panic!("合法 UserId 应完成绑定");
    };
    let cipher: String =
        sqlx::query_scalar("SELECT platform_user_id FROM recipient_bindings WHERE id = ?")
            .bind(binding_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(
        decrypt_secret(&cipher, Some(&fixture.key)).unwrap(),
        identity,
        "保存前应去除首尾空白"
    );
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
    let wrong = BindCode::from_message("00000000").unwrap();
    for _ in 0..4 {
        assert!(matches!(
            service
                .consume(
                    account,
                    "wechat_ilink",
                    &wrong,
                    &format!("identity-wrong-{}", fixture.prefix),
                    Some("context"),
                    Utc::now(),
                )
                .await
                .unwrap(),
            BindingConsumeOutcome::Unavailable
        ));
    }
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(attempts, 4);

    assert!(matches!(
        service
            .consume(
                account,
                "wechat_ilink",
                &wrong,
                &format!("identity-wrong-{}", fixture.prefix),
                Some("context"),
                Utc::now(),
            )
            .await
            .unwrap(),
        BindingConsumeOutcome::Unavailable
    ));
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "invalidated");
    assert_eq!(attempts, 5);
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
        BindingConsumeOutcome::Conflict
    ));
    let session_status: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE code_hash = ?")
            .bind(second.code.hash())
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(session_status, "conflict");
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
async fn pre_expiry_claim_is_atomic_per_binding_and_token_and_recovers_lease() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-notice-atomic").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "notice-atomic").await;
    let binding = fixture
        .add_binding(account, recipient, "context-notice-atomic")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 5, 1, 0, 0).unwrap();
    fixture
        .set_binding_captured_at(binding, now - chrono::Duration::hours(21))
        .await;
    let left = fixture.notice_service();
    let right = fixture.notice_service();
    let policy = WechatQuotaPolicy::default();

    let (left_claim, right_claim) = tokio::join!(
        left.claim_pre_expiry(binding, policy, None, None, true, now),
        right.claim_pre_expiry(binding, policy, None, None, true, now)
    );
    let claims: Vec<_> = [left_claim.unwrap(), right_claim.unwrap()]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(claims.len(), 1);
    let claim = &claims[0];
    assert_eq!(claim.body, WECHAT_PRE_EXPIRY_NOTICE);

    let notice: (String, String, String, String) = sqlx::query_as(
        "SELECT notice_type, status, dedupe_key, token_hash FROM delivery_notices WHERE id = ?",
    )
    .bind(claim.notice_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    let token_hash = hash_token("context-notice-atomic");
    assert_eq!(notice.0, "pre_expiry");
    assert_eq!(notice.1, "claimed");
    assert_eq!(notice.2, format!("{binding}:pre_expiry:{token_hash}"));
    assert_eq!(notice.3, token_hash);

    sqlx::query("UPDATE delivery_notices SET lease_until = ? WHERE id = ?")
        .bind((now - chrono::Duration::seconds(1)).naive_utc())
        .bind(claim.notice_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let reclaimed = right
        .claim_pre_expiry(binding, policy, None, None, true, now)
        .await
        .unwrap()
        .expect("过期租约应可重新领取");
    assert_eq!(reclaimed.notice_id, claim.notice_id);
    let attempts: i32 = sqlx::query_scalar("SELECT attempts FROM delivery_notices WHERE id = ?")
        .bind(claim.notice_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 2);

    left.complete_pre_expiry(&reclaimed, now).await.unwrap();
    assert!(
        left.claim_pre_expiry(
            binding,
            policy,
            None,
            None,
            true,
            now + chrono::Duration::seconds(1),
        )
        .await
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
async fn wechat_contract_defaults_and_notice_lease_round_trip() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-schema-contract").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "schema-contract").await;
    let binding = fixture
        .add_binding(account, recipient, "context-schema-contract")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 4, 3, 0, 0).unwrap();

    let stored = queries::recipient_bindings::find_by_id(&fixture.pool, binding)
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.keepalive_enabled);
    assert!(!stored.context_recovery_pending);

    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
        .await;
    let target_row = queries::delivery_leg_targets::find_by_id(&fixture.pool, target.target_id)
        .await
        .unwrap()
        .unwrap();
    assert!(target_row.cancel_reason.is_none());

    assert_eq!(
        queries::recipient_bindings::set_keepalive_enabled(
            &fixture.pool,
            recipient,
            account,
            true,
            now.naive_utc(),
        )
        .await
        .unwrap(),
        1
    );
    let hash = hash_token("context-schema-contract");
    assert_eq!(
        queries::recipient_bindings::mark_context_recovery_pending(
            &fixture.pool,
            binding,
            &hash,
            now.naive_utc(),
        )
        .await
        .unwrap(),
        1
    );
    let stored = queries::recipient_bindings::find_by_id(&fixture.pool, binding)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.keepalive_enabled);
    assert!(stored.context_recovery_pending);

    let dedupe_key = format!("{binding}:pre_expiry:{hash}");
    let notice = queries::delivery_notices::NewNotice {
        owner_user_id: owner,
        recipient_id: Some(recipient),
        delivery_id: Some(target.delivery_id),
        channel_id: None,
        recipient_binding_id: Some(binding),
        notice_type: "pre_expiry",
        dedupe_key: &dedupe_key,
        token_hash: Some(&hash),
        status: "pending",
        title: "测试提醒",
        body: "测试提醒正文",
        now: now.naive_utc(),
    };
    let notice_id = queries::delivery_notices::claim(&fixture.pool, &notice)
        .await
        .unwrap()
        .unwrap();
    let stored = queries::delivery_notices::find_by_dedupe_key(&fixture.pool, &dedupe_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.attempts, 0);
    assert!(stored.lease_until.is_none());

    let lease_until = now.naive_utc() + chrono::Duration::seconds(300);
    let reclaimed =
        queries::delivery_notices::claim_with_lease(&fixture.pool, &notice, lease_until)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(reclaimed, notice_id);
    let stored = queries::delivery_notices::find_by_dedupe_key(&fixture.pool, &dedupe_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.attempts, 1);
    assert_eq!(stored.lease_until, Some(lease_until));

    assert_eq!(
        queries::delivery_notices::release_claim(
            &fixture.pool,
            notice_id,
            "可重试失败",
            now.naive_utc(),
        )
        .await
        .unwrap(),
        1
    );
    let stored = queries::delivery_notices::find_by_dedupe_key(&fixture.pool, &dedupe_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.status, "pending");
    assert!(stored.lease_until.is_none());
    assert_eq!(
        queries::recipient_bindings::clear_context_recovery_pending(
            &fixture.pool,
            binding,
            &hash,
            now.naive_utc(),
        )
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn pre_expiry_quota_and_time_share_one_claim_and_success_count() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-notice-quota").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "notice-quota").await;
    let binding = fixture
        .add_binding(account, recipient, "context-notice-quota")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 9, 3, 0, 0).unwrap();
    fixture.set_binding_captured_at(binding, now).await;
    fixture.set_binding_send_count(binding, 8).await;
    let notices = fixture.notice_service();
    let policy = WechatQuotaPolicy {
        send_limit: 10,
        reminder_at: 9,
    };

    assert!(
        notices
            .claim_pre_expiry(binding, policy, None, None, false, now)
            .await
            .unwrap()
            .is_none()
    );
    let claim = notices
        .claim_pre_expiry(binding, policy, None, None, true, now)
        .await
        .unwrap()
        .expect("第 9 条成功出站前应触发统一提醒");
    assert_eq!(claim.body, WECHAT_PRE_EXPIRY_NOTICE);
    assert_eq!(
        append_reminder("业务正文", claim.body),
        format!("业务正文\n\n{WECHAT_PRE_EXPIRY_NOTICE}")
    );
    assert!(
        notices
            .claim_pre_expiry(binding, policy, None, None, true, now)
            .await
            .unwrap()
            .is_none()
    );

    notices.complete_pre_expiry(&claim, now).await.unwrap();
    notices
        .record_success(binding, &claim.token_hash, now)
        .await
        .unwrap();
    let count: i32 =
        sqlx::query_scalar("SELECT context_token_send_count FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 9);

    fixture
        .set_binding_captured_at(binding, now - chrono::Duration::hours(21))
        .await;
    assert!(
        notices
            .claim_pre_expiry(binding, policy, None, None, false, now)
            .await
            .unwrap()
            .is_none(),
        "同一 token 的时间窗口与额度应共享同一个资格"
    );
}

#[tokio::test]
async fn keepalive_skips_locally_expired_candidates_before_limit() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-keepalive-expired-window").await;
    let now = Utc.with_ymd_and_hms(2026, 1, 8, 6, 0, 0).unwrap();

    let expired_recipient = fixture
        .add_named_recipient(owner, "keepalive-expired")
        .await;
    let expired_account = fixture.add_wechat_account(owner, "keepalive-expired").await;
    let expired_binding = fixture
        .add_binding(
            expired_account,
            expired_recipient,
            "context-keepalive-expired",
        )
        .await;
    fixture
        .set_binding_captured_at(expired_binding, now - chrono::Duration::hours(25))
        .await;
    fixture.set_binding_keepalive(expired_binding, true).await;

    let active_recipient = fixture.add_named_recipient(owner, "keepalive-active").await;
    let active_account = fixture.add_wechat_account(owner, "keepalive-active").await;
    let active_binding = fixture
        .add_binding(active_account, active_recipient, "context-keepalive-active")
        .await;
    fixture
        .set_binding_captured_at(active_binding, now - chrono::Duration::hours(21))
        .await;
    fixture.set_binding_keepalive(active_binding, true).await;

    let sent = Arc::new(Mutex::new(Vec::new()));
    let sent_for_send = sent.clone();
    let report = fixture
        .notice_service()
        .send_due_keepalive(now, 1, WechatQuotaPolicy::default(), move |claim| {
            let sent = sent_for_send.clone();
            async move {
                sent.lock().unwrap().push(claim.recipient_binding_id);
                NoticeSendOutcome::Delivered
            }
        })
        .await
        .unwrap();
    assert_eq!(report.sent, 1);
    assert_eq!(sent.lock().unwrap().as_slice(), [active_binding]);
    let expired_notices: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices \
         WHERE recipient_binding_id = ?",
    )
    .bind(expired_binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(expired_notices, 0);
}

#[tokio::test]
async fn context_token_refresh_resets_send_count_and_new_token_gets_new_claim() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-quota-refresh").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "quota-refresh").await;
    let binding = fixture
        .add_binding(account, recipient, "context-quota-refresh")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 9, 2, 0, 0).unwrap();
    fixture.set_binding_send_count(binding, 7).await;
    fixture.set_binding_keepalive(binding, true).await;
    fixture
        .set_binding_captured_at(binding, now - chrono::Duration::hours(21))
        .await;
    let notices = fixture.notice_service();
    let policy = WechatQuotaPolicy::default();
    let old_claim = notices
        .claim_pre_expiry(binding, policy, None, None, true, now)
        .await
        .unwrap()
        .expect("旧 token 应可领取提醒");
    notices.complete_pre_expiry(&old_claim, now).await.unwrap();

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

    let row: (i32, bool, bool) = sqlx::query_as(
        "SELECT context_token_send_count, context_recovery_pending, keepalive_enabled \
         FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(row, (0, false, true));

    fixture
        .set_binding_captured_at(binding, now - chrono::Duration::hours(21))
        .await;
    let new_claim = notices
        .claim_pre_expiry(binding, policy, None, None, true, now)
        .await
        .unwrap()
        .expect("新 token 版本应拥有独立的 pre_expiry 资格");
    assert_ne!(new_claim.token_hash, old_claim.token_hash);
}

#[tokio::test]
async fn keepalive_is_opt_in_and_window_based_per_binding() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-notice-keepalive").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "notice-keepalive").await;
    let binding = fixture
        .add_binding(account, recipient, "context-notice-keepalive")
        .await;
    let captured_at = Utc.with_ymd_and_hms(2026, 1, 8, 1, 0, 0).unwrap();
    fixture.set_binding_captured_at(binding, captured_at).await;
    let notices = fixture.notice_service();
    let policy = WechatQuotaPolicy::default();
    let due = captured_at + chrono::Duration::hours(21);

    assert_eq!(
        notices
            .send_due_keepalive(due, 10, policy, |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        Default::default()
    );
    fixture.set_binding_keepalive(binding, true).await;
    assert_eq!(
        notices
            .send_due_keepalive(
                captured_at + chrono::Duration::hours(20) - chrono::Duration::seconds(1),
                10,
                policy,
                |_| std::future::ready(NoticeSendOutcome::Delivered),
            )
            .await
            .unwrap(),
        Default::default()
    );

    let sent = Arc::new(Mutex::new(Vec::new()));
    let sent_for_send = sent.clone();
    let report = notices
        .send_due_keepalive(due, 10, policy, move |claim| {
            let sent = sent_for_send.clone();
            async move {
                assert_eq!(claim.recipient_id, recipient);
                assert_eq!(claim.recipient_binding_id, binding);
                assert_eq!(claim.delivery_account_id, account);
                assert_eq!(claim.body, KEEPALIVE_NOTICE);
                sent.lock().unwrap().push(claim.body);
                NoticeSendOutcome::Delivered
            }
        })
        .await
        .unwrap();
    assert_eq!(report.sent, 1);
    assert_eq!(report.retryable, 0);
    assert_eq!(report.failed, 0);
    assert_eq!(
        notices
            .send_due_keepalive(due + chrono::Duration::seconds(1), 10, policy, |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        Default::default()
    );

    let notice: (String, String, i32) = sqlx::query_as(
        "SELECT n.status, n.body, rb.context_token_send_count \
         FROM delivery_notices n JOIN recipient_bindings rb \
           ON rb.id = n.recipient_binding_id \
         WHERE n.recipient_binding_id = ? AND n.notice_type = 'pre_expiry'",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(notice.0, "sent");
    assert_eq!(notice.1, KEEPALIVE_NOTICE);
    assert_eq!(notice.2, 1);
    let captured: NaiveDateTime =
        sqlx::query_scalar("SELECT context_token_captured_at FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(captured, captured_at.naive_utc());

    let new_token = "context-keepalive-new";
    let cipher = encrypt_secret(new_token, Some(fixture.key.as_str()));
    queries::recipient_bindings::update_context_token(
        &fixture.pool,
        binding,
        &cipher,
        &hash_token(new_token),
        due.naive_utc(),
        due.naive_utc(),
    )
    .await
    .unwrap();
    let new_due = due + chrono::Duration::hours(20);
    let report = notices
        .send_due_keepalive(new_due, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(report.sent, 1);

    let third_token = "context-keepalive-disabled";
    let cipher = encrypt_secret(third_token, Some(fixture.key.as_str()));
    queries::recipient_bindings::update_context_token(
        &fixture.pool,
        binding,
        &cipher,
        &hash_token(third_token),
        new_due.naive_utc(),
        new_due.naive_utc(),
    )
    .await
    .unwrap();
    fixture.set_binding_keepalive(binding, false).await;
    assert_eq!(
        notices
            .send_due_keepalive(new_due + chrono::Duration::hours(21), 10, policy, |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            },)
            .await
            .unwrap(),
        Default::default()
    );
}

#[tokio::test]
async fn keepalive_retryable_releases_claim_and_context_expired_stops_loop() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-keepalive-failure").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "keepalive-failure").await;
    let binding = fixture
        .add_binding(account, recipient, "context-keepalive-failure")
        .await;
    let captured_at = Utc.with_ymd_and_hms(2026, 1, 8, 2, 0, 0).unwrap();
    fixture.set_binding_captured_at(binding, captured_at).await;
    fixture.set_binding_keepalive(binding, true).await;
    let notices = fixture.notice_service();
    let policy = WechatQuotaPolicy::default();
    let due = captured_at + chrono::Duration::hours(21);

    let retryable = notices
        .send_due_keepalive(due, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Retryable)
        })
        .await
        .unwrap();
    assert_eq!(retryable.retryable, 1);
    let row: (String, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT status, lease_until FROM delivery_notices WHERE recipient_binding_id = ?",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(row.0, "pending");
    assert!(row.1.is_none());

    let delivered = notices
        .send_due_keepalive(due + chrono::Duration::seconds(5), 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(delivered.sent, 1);
    let count: i32 =
        sqlx::query_scalar("SELECT context_token_send_count FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 1);

    let expired_token = "context-keepalive-expired";
    let cipher = encrypt_secret(expired_token, Some(fixture.key.as_str()));
    queries::recipient_bindings::update_context_token(
        &fixture.pool,
        binding,
        &cipher,
        &hash_token(expired_token),
        due.naive_utc(),
        due.naive_utc(),
    )
    .await
    .unwrap();
    let expired_due = due + chrono::Duration::hours(21);
    let expired = notices
        .send_due_keepalive(expired_due, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::ContextExpired)
        })
        .await
        .unwrap();
    assert_eq!(expired.failed, 1);
    let row: (String, bool) = sqlx::query_as(
        "SELECT n.status, rb.context_recovery_pending \
         FROM delivery_notices n JOIN recipient_bindings rb \
           ON rb.id = n.recipient_binding_id \
         WHERE n.recipient_binding_id = ? ORDER BY n.id DESC LIMIT 1",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(row, ("failed".to_string(), true));
    assert_eq!(
        notices
            .send_due_keepalive(
                expired_due + chrono::Duration::seconds(1),
                10,
                policy,
                |_| { std::future::ready(NoticeSendOutcome::Delivered) }
            )
            .await
            .unwrap(),
        Default::default()
    );
}

#[tokio::test]
async fn real_message_and_keepalive_compete_for_one_pre_expiry_claim() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-notice-compete").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "notice-compete").await;
    let binding = fixture
        .add_binding(account, recipient, "context-notice-compete")
        .await;
    let captured_at = Utc.with_ymd_and_hms(2026, 1, 10, 1, 0, 0).unwrap();
    let now = captured_at + chrono::Duration::hours(21);
    fixture.set_binding_captured_at(binding, captured_at).await;
    fixture.set_binding_keepalive(binding, true).await;
    fixture.set_binding_send_count(binding, 8).await;
    let notices = fixture.notice_service();
    let policy = WechatQuotaPolicy {
        send_limit: 10,
        reminder_at: 9,
    };

    let real_claim = notices
        .claim_pre_expiry(binding, policy, None, None, true, now)
        .await
        .unwrap()
        .expect("真实消息应先领取唯一资格");
    let report = notices
        .send_due_keepalive(now, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(report, Default::default());
    notices.complete_pre_expiry(&real_claim, now).await.unwrap();
    notices
        .record_success(binding, &real_claim.token_hash, now)
        .await
        .unwrap();

    let new_token = "context-notice-compete-new";
    let cipher = encrypt_secret(new_token, Some(fixture.key.as_str()));
    queries::recipient_bindings::update_context_token(
        &fixture.pool,
        binding,
        &cipher,
        &hash_token(new_token),
        captured_at.naive_utc(),
        now.naive_utc(),
    )
    .await
    .unwrap();
    fixture.set_binding_send_count(binding, 8).await;
    let keepalive = notices
        .send_due_keepalive(now, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(keepalive.sent, 1);
    let count: i32 =
        sqlx::query_scalar("SELECT context_token_send_count FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 9);
    assert!(
        notices
            .claim_pre_expiry(binding, policy, None, None, true, now)
            .await
            .unwrap()
            .is_none(),
        "保活消息成为阈值消息后不得再生成第二种提醒"
    );

    let competing_token = "context-notice-compete-concurrent";
    let cipher = encrypt_secret(competing_token, Some(fixture.key.as_str()));
    queries::recipient_bindings::update_context_token(
        &fixture.pool,
        binding,
        &cipher,
        &hash_token(competing_token),
        captured_at.naive_utc(),
        now.naive_utc(),
    )
    .await
    .unwrap();
    fixture.set_binding_send_count(binding, 8).await;
    let real = fixture.notice_service();
    let scheduled = fixture.notice_service();
    let (real_claim, keepalive) = tokio::join!(
        real.claim_pre_expiry(binding, policy, None, None, true, now),
        scheduled.send_due_keepalive(now, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Delivered)
        })
    );
    let real_won = real_claim.unwrap().is_some();
    let keepalive = keepalive.unwrap();
    assert_eq!(usize::from(real_won) + keepalive.sent, 1);
}

#[tokio::test]
async fn pending_replay_retryable_releases_pre_expiry_and_retries_once() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-pending-notice").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "pending-notice").await;
    let binding = fixture
        .add_binding(account, recipient, "context-pending-notice")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 11, 1, 0, 0).unwrap();
    fixture
        .set_binding_captured_at(binding, now - chrono::Duration::hours(21))
        .await;
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
        .await;
    let pending = fixture.pending_store();
    pending
        .stage_context_expired(target.target_id, "待补发正文", now)
        .await
        .unwrap();
    let offset = FixedOffset::east_opt(8 * 3600).unwrap();
    let sent = Arc::new(Mutex::new(Vec::new()));

    let sent_for_retry = sent.clone();
    let first = pending
        .replay_for_binding(binding, now, offset, move |request| {
            sent_for_retry.lock().unwrap().push(request.body);
            std::future::ready(PendingReplayOutcome::Retryable)
        })
        .await
        .unwrap();
    assert_eq!(first.failed, 1);
    let state: (String, String, i32) = sqlx::query_as(
        "SELECT p.status, n.status, rb.context_token_send_count \
         FROM wechat_pending_outbox p \
         JOIN recipient_bindings rb ON rb.id = p.recipient_binding_id \
         JOIN delivery_notices n ON n.recipient_binding_id = rb.id \
         WHERE p.id = ?",
    )
    .bind(
        sqlx::query_scalar::<_, i64>(
            "SELECT id FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
        )
        .bind(target.target_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap(),
    )
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(state.0, "pending");
    assert_eq!(state.1, "pending");
    assert_eq!(state.2, 0);

    let sent_for_success = sent.clone();
    let second = pending
        .replay_for_binding(
            binding,
            now + chrono::Duration::seconds(5),
            offset,
            move |request| {
                sent_for_success.lock().unwrap().push(request.body);
                std::future::ready(PendingReplayOutcome::Delivered)
            },
        )
        .await
        .unwrap();
    assert_eq!(second.delivered, 1);
    let texts = sent.lock().unwrap().clone();
    assert_eq!(texts.len(), 2);
    assert_eq!(
        texts[1],
        format!(
            "延迟送达（原始时间：2026-01-11 09:00:00）\n待补发正文\n\n{WECHAT_PRE_EXPIRY_NOTICE}"
        )
    );
    let notice_status: String =
        sqlx::query_scalar("SELECT status FROM delivery_notices WHERE recipient_binding_id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(notice_status, "sent");
    let count: i32 =
        sqlx::query_scalar("SELECT context_token_send_count FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn pending_replay_context_expired_stops_batch_and_marks_recovery() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-pending-expired").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "pending-expired").await;
    let binding = fixture
        .add_binding(account, recipient, "context-pending-expired")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 12, 1, 0, 0).unwrap();
    fixture
        .set_binding_captured_at(binding, now - chrono::Duration::hours(21))
        .await;
    let pending = fixture.pending_store();
    for index in 0..2 {
        let target = fixture
            .add_wechat_delivery_target(
                owner,
                account,
                recipient,
                binding,
                (now + chrono::Duration::seconds(index)).naive_utc(),
            )
            .await;
        pending
            .stage_context_expired(target.target_id, &format!("待补发 {index}"), now)
            .await
            .unwrap();
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    let calls_for_send = calls.clone();
    let report = pending
        .replay_for_binding(
            binding,
            now,
            FixedOffset::east_opt(8 * 3600).unwrap(),
            move |request| {
                calls_for_send.lock().unwrap().push(request.pending_id);
                std::future::ready(PendingReplayOutcome::ContextExpired)
            },
        )
        .await
        .unwrap();
    assert_eq!(report.context_expired, 1);
    assert_eq!(report.failed, 0);
    assert_eq!(calls.lock().unwrap().len(), 1);
    let pending_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_pending_outbox \
         WHERE recipient_binding_id = ? AND status = 'pending'",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(pending_count, 2);
    let state: (bool, String, i32) = sqlx::query_as(
        "SELECT rb.context_recovery_pending, n.status, rb.context_token_send_count \
         FROM recipient_bindings rb \
         JOIN delivery_notices n ON n.recipient_binding_id = rb.id \
         WHERE rb.id = ? ORDER BY n.id DESC LIMIT 1",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(state, (true, "failed".to_string(), 0));
}

#[tokio::test]
async fn stale_context_failure_does_not_mark_refreshed_token() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-stale-recovery-mark").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture
        .add_wechat_account(owner, "stale-recovery-mark")
        .await;
    let binding = fixture
        .add_binding(account, recipient, "context-stale-mark")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 11, 1, 0, 0).unwrap();
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
        .await;
    let pending = fixture.pending_store();
    pending
        .stage_context_expired(target.target_id, "待补发", now)
        .await
        .unwrap();

    let refreshed_token = "context-stale-refreshed";
    let pool = fixture.pool.clone();
    let key = fixture.key.clone();
    let report = pending
        .replay_for_binding(
            binding,
            now,
            FixedOffset::east_opt(8 * 3600).unwrap(),
            move |_| {
                let pool = pool.clone();
                let key = key.clone();
                async move {
                    let cipher = encrypt_secret(refreshed_token, Some(key.as_str()));
                    queries::recipient_bindings::update_context_token(
                        &pool,
                        binding,
                        &cipher,
                        &hash_token(refreshed_token),
                        now.naive_utc(),
                        now.naive_utc(),
                    )
                    .await
                    .unwrap();
                    PendingReplayOutcome::ContextExpired
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(report.context_expired, 1);
    let stored = queries::recipient_bindings::find_by_id(&fixture.pool, binding)
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.context_recovery_pending);
}

#[tokio::test]
async fn stale_recovery_confirmation_does_not_clear_refreshed_token() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-stale-recovery-clear").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture
        .add_wechat_account(owner, "stale-recovery-clear")
        .await;
    let binding = fixture
        .add_binding(account, recipient, "context-stale-clear")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 12, 1, 0, 0).unwrap();
    fixture.set_binding_recovery_pending(binding, true).await;

    let refreshed_token = "context-stale-clear-next";
    let pool = fixture.pool.clone();
    let key = fixture.key.clone();
    let notices = fixture.notice_service();
    assert_eq!(
        notices
            .confirm_recovery(binding, now, move |_| {
                let pool = pool.clone();
                let key = key.clone();
                async move {
                    let cipher = encrypt_secret(refreshed_token, Some(key.as_str()));
                    queries::recipient_bindings::update_context_token(
                        &pool,
                        binding,
                        &cipher,
                        &hash_token(refreshed_token),
                        now.naive_utc(),
                        now.naive_utc(),
                    )
                    .await
                    .unwrap();
                    NoticeSendOutcome::Delivered
                }
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Sent
    );
    let stored = queries::recipient_bindings::find_by_id(&fixture.pool, binding)
        .await
        .unwrap()
        .unwrap();
    assert!(stored.context_recovery_pending);
    assert_eq!(stored.context_token_send_count, 0);

    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(5), |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Sent
    );
    let stored = queries::recipient_bindings::find_by_id(&fixture.pool, binding)
        .await
        .unwrap()
        .unwrap();
    assert!(!stored.context_recovery_pending);
    assert_eq!(stored.context_token_send_count, 1);
}

#[tokio::test]
async fn recovery_confirmation_requires_marked_expiry_and_no_pending_messages() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-recovery-state").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "recovery-state").await;
    let binding = fixture
        .add_binding(account, recipient, "context-recovery-state")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 13, 1, 0, 0).unwrap();
    fixture.set_binding_captured_at(binding, now).await;
    let notices = fixture.notice_service();

    assert_eq!(
        notices
            .confirm_recovery(binding, now, |_| async {
                panic!("健康上下文不得触发恢复确认");
                #[allow(unreachable_code)]
                NoticeSendOutcome::Delivered
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::NotRequired
    );

    fixture.set_binding_recovery_pending(binding, true).await;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let sent_for_send = sent.clone();
    assert_eq!(
        notices
            .confirm_recovery(binding, now, move |text| {
                let sent = sent_for_send.clone();
                async move {
                    sent.lock().unwrap().push(text);
                    NoticeSendOutcome::Delivered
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
    let row: (bool, i32) = sqlx::query_as(
        "SELECT context_recovery_pending, context_token_send_count \
         FROM recipient_bindings WHERE id = ?",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(row, (false, 1));
    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(1), |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::NotRequired
    );

    fixture.set_binding_recovery_pending(binding, true).await;
    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(2), |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::AlreadyConfirmed
    );
}

#[tokio::test]
async fn recovery_confirmation_waits_for_pending_replay_without_extra_message() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-recovery-pending").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "recovery-pending").await;
    let binding = fixture
        .add_binding(account, recipient, "context-recovery-pending")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 14, 1, 0, 0).unwrap();
    fixture.set_binding_captured_at(binding, now).await;
    fixture.set_binding_recovery_pending(binding, true).await;
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
        .await;
    let pending = fixture.pending_store();
    pending
        .stage_context_expired(target.target_id, "待恢复", now)
        .await
        .unwrap();
    let notices = fixture.notice_service();

    assert_eq!(
        notices
            .confirm_recovery(binding, now, |_| async {
                panic!("有待补发时不得独立发送恢复确认");
                #[allow(unreachable_code)]
                NoticeSendOutcome::Delivered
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
    assert_eq!(report.delivered, 1);
    let recovery_notices: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'recovery_confirmed'",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(recovery_notices, 0);

    notices
        .clear_recovery_pending(
            binding,
            &hash_token("context-recovery-pending"),
            now + chrono::Duration::seconds(2),
        )
        .await
        .unwrap();
    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(2), |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::NotRequired
    );
}

#[tokio::test]
async fn recovery_confirmation_retryable_failure_can_retry_and_context_expired_stops() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-recovery-retry").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "recovery-retry").await;
    let binding = fixture
        .add_binding(account, recipient, "context-recovery-retry")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 1, 15, 1, 0, 0).unwrap();
    fixture.set_binding_captured_at(binding, now).await;
    fixture.set_binding_recovery_pending(binding, true).await;
    let notices = fixture.notice_service();

    assert_eq!(
        notices
            .confirm_recovery(binding, now, |_| {
                std::future::ready(NoticeSendOutcome::Retryable)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Retryable
    );
    let row: (String, bool, i32) = sqlx::query_as(
        "SELECT n.status, rb.context_recovery_pending, rb.context_token_send_count \
         FROM recipient_bindings rb \
         JOIN delivery_notices n ON n.recipient_binding_id = rb.id \
         WHERE rb.id = ? AND n.notice_type = 'recovery_confirmed'",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(row, ("pending".to_string(), true, 0));

    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(5), |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Sent
    );
    let count: i32 =
        sqlx::query_scalar("SELECT context_token_send_count FROM recipient_bindings WHERE id = ?")
            .bind(binding)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(count, 1);

    let expired_token = "context-recovery-expired";
    let cipher = encrypt_secret(expired_token, Some(fixture.key.as_str()));
    queries::recipient_bindings::update_context_token(
        &fixture.pool,
        binding,
        &cipher,
        &hash_token(expired_token),
        now.naive_utc(),
        now.naive_utc(),
    )
    .await
    .unwrap();
    fixture.set_binding_recovery_pending(binding, true).await;
    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(6), |_| {
                std::future::ready(NoticeSendOutcome::ContextExpired)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::ContextExpired
    );
    let row: (String, bool, i32) = sqlx::query_as(
        "SELECT n.status, rb.context_recovery_pending, rb.context_token_send_count \
         FROM recipient_bindings rb \
         JOIN delivery_notices n ON n.recipient_binding_id = rb.id \
         WHERE rb.id = ? AND n.notice_type = 'recovery_confirmed' \
         ORDER BY n.id DESC LIMIT 1",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(row, ("failed".to_string(), true, 0));
    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(7), |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::AlreadyConfirmed
    );

    let recovered_token = "context-recovery-recovered";
    let cipher = encrypt_secret(recovered_token, Some(fixture.key.as_str()));
    queries::recipient_bindings::update_context_token(
        &fixture.pool,
        binding,
        &cipher,
        &hash_token(recovered_token),
        now.naive_utc(),
        now.naive_utc(),
    )
    .await
    .unwrap();
    assert_eq!(
        notices
            .confirm_recovery(binding, now + chrono::Duration::seconds(8), |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Sent
    );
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
    assert_eq!(
        alert.last_notified_at,
        Some((started + chrono::Duration::seconds(300)).naive_utc())
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM system_alerts WHERE dedupe_key = ?",
    )
    .bind(poller_alert_key(account))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);

    store
        .record(
            account,
            PollerHealthUpdate::Stall {
                since: started,
                at: started + chrono::Duration::seconds(350),
            },
        )
        .await
        .unwrap();
    let alert =
        queries::system_alerts::find_by_dedupe_key(&fixture.pool, &poller_alert_key(account))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(alert.status, "firing");
    assert_eq!(
        alert.last_notified_at,
        Some((started + chrono::Duration::seconds(300)).naive_utc()),
        "持续 firing 不得重复通知 P0"
    );
    assert_eq!(
        alert.last_seen_at,
        (started + chrono::Duration::seconds(350)).naive_utc()
    );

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
    assert_eq!(
        alert.last_notified_at,
        Some((started + chrono::Duration::seconds(400)).naive_utc()),
        "P0 恢复必须通知一次"
    );

    store
        .record(
            account,
            PollerHealthUpdate::Success {
                at: started + chrono::Duration::seconds(450),
            },
        )
        .await
        .unwrap();
    let alert =
        queries::system_alerts::find_by_dedupe_key(&fixture.pool, &poller_alert_key(account))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        alert.last_notified_at,
        Some((started + chrono::Duration::seconds(400)).naive_utc()),
        "重复成功轮询不得重复发送恢复通知"
    );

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
    assert_eq!(
        login.last_notified_at,
        Some((started + chrono::Duration::seconds(500)).naive_utc())
    );
    let row = fixture.account(account).await;
    assert_eq!(row.login_state, "login_expired");
    assert_eq!(row.poller_state, "stopped");

    store
        .record(
            account,
            PollerHealthUpdate::LoginExpired {
                at: started + chrono::Duration::seconds(550),
            },
        )
        .await
        .unwrap();
    let login =
        queries::system_alerts::find_by_dedupe_key(&fixture.pool, &login_alert_key(account))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(login.status, "firing");
    assert_eq!(
        login.last_notified_at,
        Some((started + chrono::Duration::seconds(500)).naive_utc()),
        "持续登录失效不得重复通知 P0"
    );
    let login_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM system_alerts WHERE dedupe_key = ?",
    )
    .bind(login_alert_key(account))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(login_count, 1);

    for update in health.on_success(started + chrono::Duration::seconds(600)) {
        store.record(account, update).await.unwrap();
    }
    let login =
        queries::system_alerts::find_by_dedupe_key(&fixture.pool, &login_alert_key(account))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(login.status, "resolved");
    assert_eq!(
        login.last_notified_at,
        Some((started + chrono::Duration::seconds(600)).naive_utc())
    );
}

#[tokio::test]
async fn channel_version_setting_reaches_client_settings() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let now = Utc::now().naive_utc();
    sqlx::query(
        "INSERT INTO system_settings (`key`, `value`, created_at, updated_at) \
         VALUES ('wechat_ilink_channel_version', '2.5.1', ?, ?) \
         ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = VALUES(updated_at)",
    )
    .bind(now)
    .bind(now)
    .execute(&fixture.pool)
    .await
    .expect("写入渠道版本设置失败");

    let mut runtime =
        qbotmessager::services::runtime_settings::RuntimeSettings::new(Some(fixture.key.clone()));
    runtime
        .load(&fixture.pool, &[])
        .await
        .expect("加载运行期设置失败");
    assert_eq!(runtime.wechat_ilink_channel_version(), "2.5.1");
    let client_settings = qbotmessager::services::wechat::ClientSettings::from_setting(
        runtime.wechat_ilink_channel_version(),
    );
    let version = client_settings.channel_version();
    assert_eq!(
        version,
        qbotmessager::services::wechat::ChannelVersion::parse("2.5.1").unwrap()
    );
    assert_eq!(version.encoded(), "132353");

    sqlx::query("DELETE FROM system_settings WHERE `key` = 'wechat_ilink_channel_version'")
        .execute(&fixture.pool)
        .await
        .expect("清理渠道版本设置失败");
}

#[tokio::test]
async fn inbound_unknown_binding_code_counts_failures_on_account_sessions() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-inbound-unknown").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "inbound-unknown").await;
    let now = Utc::now();
    let issued = fixture
        .binding_service()
        .issue(owner, recipient, account, "wechat_ilink", now)
        .await
        .unwrap();
    let wrong = if issued.code.expose() == "87654321" {
        "87654320"
    } else {
        "87654321"
    };
    let identity = format!("wx-unknown-{}", fixture.prefix);
    let service = fixture.inbound_service();
    let (logs, _logs_guard) = capture_logs();
    for index in 0..5 {
        let message = InboundText {
            message_id: format!("unknown-{index}"),
            from_user_id: UserId::new(&identity).unwrap(),
            original_created_at: now,
            context_token: Some(ContextToken::new("context-unknown")),
            text: format!("绑定码 {wrong}"),
        };
        assert_eq!(
            service.handle(account, &message, now).await.unwrap(),
            InboundOutcome::Ignored
        );
    }
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "invalidated");
    assert_eq!(attempts, 5);
    let rendered = logs.text();
    assert!(rendered.contains("binding_unavailable"));
    assert!(!rendered.contains(wrong));
    assert!(!rendered.contains(&identity));
}

#[tokio::test]
async fn inbound_cross_account_code_counts_failures_on_code_session() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner_one = fixture.user("owner-cross-one").await;
    let account_one = fixture.add_wechat_account(owner_one, "cross-one").await;
    let owner_two = fixture.user("owner-cross-two").await;
    let recipient_two = fixture.add_recipient(owner_two).await;
    let account_two = fixture.add_wechat_account(owner_two, "cross-two").await;
    let now = Utc::now();
    let issued = fixture
        .binding_service()
        .issue(owner_two, recipient_two, account_two, "wechat_ilink", now)
        .await
        .unwrap();
    let identity = format!("wx-cross-{}", fixture.prefix);
    let service = fixture.inbound_service();
    for index in 0..5 {
        let message = InboundText {
            message_id: format!("cross-{index}"),
            from_user_id: UserId::new(&identity).unwrap(),
            original_created_at: now,
            context_token: Some(ContextToken::new("context-cross")),
            text: format!("绑定码 {}", issued.code.expose()),
        };
        assert_eq!(
            service.handle(account_one, &message, now).await.unwrap(),
            InboundOutcome::Ignored
        );
    }
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM recipient_bind_sessions WHERE id = ?")
            .bind(issued.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "invalidated");
    assert_eq!(attempts, 5);
    let bindings: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'wechat_ilink' AND platform_user_hash = ?",
    )
    .bind(account_two)
    .bind(hash_token(&identity))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(bindings, 0);
}

#[tokio::test]
async fn inbound_bound_user_conflict_marks_session_and_keeps_existing_binding() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-inbound-conflict").await;
    let first_recipient = fixture.add_named_recipient(owner, "first").await;
    let second_recipient = fixture.add_named_recipient(owner, "second").await;
    let account = fixture.add_wechat_account(owner, "inbound-conflict").await;
    let now = Utc::now();
    let binding_service = fixture.binding_service();
    let first = binding_service
        .issue(owner, first_recipient, account, "wechat_ilink", now)
        .await
        .unwrap();
    let second = binding_service
        .issue(owner, second_recipient, account, "wechat_ilink", now)
        .await
        .unwrap();
    let identity = format!("wx-inbound-conflict-{}", fixture.prefix);
    let service = fixture.inbound_service();
    let bind = InboundText {
        message_id: "conflict-bind".to_string(),
        from_user_id: UserId::new(&identity).unwrap(),
        original_created_at: now,
        context_token: Some(ContextToken::new("context-first")),
        text: format!("绑定码 {}", first.code.expose()),
    };
    assert!(matches!(
        service.handle(account, &bind, now).await.unwrap(),
        InboundOutcome::Bound { .. }
    ));

    let (logs, _logs_guard) = capture_logs();
    let conflict = InboundText {
        message_id: "conflict-second".to_string(),
        from_user_id: UserId::new(&identity).unwrap(),
        original_created_at: now,
        context_token: Some(ContextToken::new("context-second")),
        text: format!("绑定码 {}", second.code.expose()),
    };
    assert_eq!(
        service.handle(account, &conflict, now).await.unwrap(),
        InboundOutcome::Conflict
    );
    let second_status: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE id = ?")
            .bind(second.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(second_status, "conflict");
    let first_status: String =
        sqlx::query_scalar("SELECT status FROM recipient_bind_sessions WHERE id = ?")
            .bind(first.session.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(first_status, "bound");
    let (recipient_id, context_cipher): (i64, String) = sqlx::query_as(
        "SELECT recipient_id, context_token FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = 'wechat_ilink' AND platform_user_hash = ?",
    )
    .bind(account)
    .bind(hash_token(&identity))
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(recipient_id, first_recipient);
    assert_eq!(
        decrypt_secret(&context_cipher, Some(&fixture.key)).unwrap(),
        "context-second"
    );
    let rendered = logs.text();
    assert!(rendered.contains("binding_unavailable"));
    assert!(!rendered.contains(second.code.expose()));
    assert!(!rendered.contains(&identity));
}

#[tokio::test]
async fn keepalive_gates_recovery_pending_and_quota_boundary() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-keepalive-gates").await;
    let captured_at = Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap();
    let due = captured_at + chrono::Duration::hours(21);
    let policy = WechatQuotaPolicy::default();
    let notices = fixture.notice_service();

    let recipient_a = fixture.add_named_recipient(owner, "gate-a").await;
    let account_a = fixture.add_wechat_account(owner, "gate-a").await;
    let binding_a = fixture
        .add_binding(account_a, recipient_a, "context-gate-a")
        .await;
    fixture
        .set_binding_captured_at(binding_a, captured_at)
        .await;
    fixture.set_binding_keepalive(binding_a, true).await;
    notices
        .mark_recovery_pending(
            binding_a,
            &hash_token("context-gate-a"),
            due - chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
    assert!(
        notices
            .claim_pre_expiry(binding_a, policy, None, None, true, due)
            .await
            .unwrap()
            .is_none(),
        "恢复待确认时不得领取提前提醒资格"
    );
    assert_eq!(
        notices
            .send_due_keepalive(due, 10, policy, |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        Default::default()
    );

    let recipient_b = fixture.add_named_recipient(owner, "gate-b").await;
    let account_b = fixture.add_wechat_account(owner, "gate-b").await;
    let binding_b = fixture
        .add_binding(account_b, recipient_b, "context-gate-b")
        .await;
    fixture
        .set_binding_captured_at(binding_b, captured_at)
        .await;
    fixture.set_binding_keepalive(binding_b, true).await;
    fixture.set_binding_send_count(binding_b, 8).await;
    let boundary_allowed = notices
        .send_due_keepalive(due, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(boundary_allowed.sent, 1);

    let recipient_c = fixture.add_named_recipient(owner, "gate-c").await;
    let account_c = fixture.add_wechat_account(owner, "gate-c").await;
    let binding_c = fixture
        .add_binding(account_c, recipient_c, "context-gate-c")
        .await;
    fixture
        .set_binding_captured_at(binding_c, captured_at)
        .await;
    fixture.set_binding_keepalive(binding_c, true).await;
    fixture.set_binding_send_count(binding_c, 9).await;
    assert!(
        notices
            .claim_pre_expiry(binding_c, policy, None, None, false, due)
            .await
            .unwrap()
            .is_none(),
        "send_count 达到提醒阈值时保活不得领取资格"
    );
    assert_eq!(
        notices
            .send_due_keepalive(due, 10, policy, |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        Default::default()
    );
    let notice_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices \
         WHERE recipient_binding_id IN (?, ?, ?) AND notice_type = 'pre_expiry'",
    )
    .bind(binding_a)
    .bind(binding_b)
    .bind(binding_c)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(notice_count, 1);
}

#[tokio::test]
async fn keepalive_retry_backoff_is_bounded_and_window_end_clears_pending() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-keepalive-backoff").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture.add_wechat_account(owner, "keepalive-backoff").await;
    let binding = fixture
        .add_binding(account, recipient, "context-keepalive-backoff")
        .await;
    let captured_at = Utc.with_ymd_and_hms(2026, 2, 2, 0, 0, 0).unwrap();
    let due = captured_at + chrono::Duration::hours(21);
    fixture.set_binding_captured_at(binding, captured_at).await;
    fixture.set_binding_keepalive(binding, true).await;
    let notices = fixture.notice_service();
    let policy = WechatQuotaPolicy::default();

    let first = notices
        .send_due_keepalive(due, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Retryable)
        })
        .await
        .unwrap();
    assert_eq!(first.retryable, 1);
    let (status, attempts, next_retry_at, lease_until): (
        String,
        i32,
        Option<NaiveDateTime>,
        Option<NaiveDateTime>,
    ) = sqlx::query_as(
        "SELECT status, attempts, next_retry_at, lease_until FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry'",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(attempts, 1);
    assert_eq!(
        next_retry_at,
        Some((due + chrono::Duration::seconds(5)).naive_utc())
    );
    assert!(lease_until.is_none());

    let too_early = notices
        .send_due_keepalive(due + chrono::Duration::seconds(1), 10, policy, |_| {
            panic!("退避期间不得重新领取保活提醒");
            #[allow(unreachable_code)]
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(too_early, Default::default());

    let second = notices
        .send_due_keepalive(due + chrono::Duration::seconds(5), 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Retryable)
        })
        .await
        .unwrap();
    assert_eq!(second.retryable, 1);
    let third = notices
        .send_due_keepalive(due + chrono::Duration::seconds(10), 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Retryable)
        })
        .await
        .unwrap();
    assert_eq!(third.retryable, 1);
    let (status, attempts, error_message, next_retry_at): (
        String,
        i32,
        Option<String>,
        Option<NaiveDateTime>,
    ) = sqlx::query_as(
        "SELECT status, attempts, error_message, next_retry_at FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry'",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(attempts, 3);
    assert!(
        error_message
            .as_deref()
            .is_some_and(|message| message.contains("重试次数已用尽"))
    );
    assert!(next_retry_at.is_none());
    assert_eq!(
        notices
            .send_due_keepalive(due + chrono::Duration::seconds(15), 10, policy, |_| {
                panic!("重试次数耗尽后不得再次领取");
                #[allow(unreachable_code)]
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        Default::default()
    );

    let stale_recipient = fixture.add_named_recipient(owner, "stale-window").await;
    let stale_account = fixture.add_wechat_account(owner, "stale-window").await;
    let stale_binding = fixture
        .add_binding(stale_account, stale_recipient, "context-stale-window")
        .await;
    let stale_captured = Utc.with_ymd_and_hms(2026, 2, 3, 0, 0, 0).unwrap();
    let stale_due = stale_captured + chrono::Duration::hours(21);
    fixture
        .set_binding_captured_at(stale_binding, stale_captured)
        .await;
    fixture.set_binding_keepalive(stale_binding, true).await;
    notices
        .send_due_keepalive(stale_due, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::Retryable)
        })
        .await
        .unwrap();
    assert!(
        notices
            .expire_stale_pre_expiry(stale_captured + chrono::Duration::hours(24))
            .await
            .unwrap()
            >= 1
    );
    let (status, error_message): (String, Option<String>) = sqlx::query_as(
        "SELECT status, error_message FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry'",
    )
    .bind(stale_binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(error_message.as_deref(), Some("提前提醒窗口已结束"));
    assert_eq!(
        notices
            .send_due_keepalive(stale_due + chrono::Duration::hours(3), 10, policy, |_| {
                panic!("窗口结束后不得发送保活");
                #[allow(unreachable_code)]
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        Default::default()
    );
}

#[tokio::test]
async fn login_expired_is_recorded_for_keepalive_recovery_and_pending_paths() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-login-expired-paths").await;
    let policy = WechatQuotaPolicy::default();
    let notices = fixture.notice_service();

    // 保活路径
    let keepalive_recipient = fixture.add_named_recipient(owner, "ka").await;
    let keepalive_account = fixture.add_wechat_account(owner, "ka").await;
    let keepalive_binding = fixture
        .add_binding(keepalive_account, keepalive_recipient, "context-login-ka")
        .await;
    let captured = Utc.with_ymd_and_hms(2026, 2, 4, 0, 0, 0).unwrap();
    let due = captured + chrono::Duration::hours(21);
    fixture
        .set_binding_captured_at(keepalive_binding, captured)
        .await;
    fixture.set_binding_keepalive(keepalive_binding, true).await;
    let report = notices
        .send_due_keepalive(due, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::LoginExpired)
        })
        .await
        .unwrap();
    assert_eq!(report.failed, 1);
    assert_eq!(report.login_expired, 1);
    assert_eq!(
        fixture.account(keepalive_account).await.login_state,
        "login_expired"
    );
    let (status, error): (String, Option<String>) = sqlx::query_as(
        "SELECT status, error_message FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry'",
    )
    .bind(keepalive_binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert!(
        error
            .as_deref()
            .is_some_and(|value| value.contains("登录失效"))
    );

    // 恢复确认路径
    let recovery_recipient = fixture.add_named_recipient(owner, "rec").await;
    let recovery_account = fixture.add_wechat_account(owner, "rec").await;
    let recovery_binding = fixture
        .add_binding(recovery_account, recovery_recipient, "context-login-rec")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 2, 5, 0, 0, 0).unwrap();
    fixture.set_binding_captured_at(recovery_binding, now).await;
    fixture
        .set_binding_recovery_pending(recovery_binding, true)
        .await;
    assert_eq!(
        notices
            .confirm_recovery(recovery_binding, now, |_| {
                std::future::ready(NoticeSendOutcome::LoginExpired)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::LoginExpired
    );
    assert_eq!(
        fixture.account(recovery_account).await.login_state,
        "login_expired"
    );
    let (status, error): (String, Option<String>) = sqlx::query_as(
        "SELECT status, error_message FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'recovery_confirmed'",
    )
    .bind(recovery_binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert!(
        error
            .as_deref()
            .is_some_and(|value| value.contains("登录失效"))
    );

    // 待补发路径
    let pending_recipient = fixture.add_named_recipient(owner, "pend").await;
    let pending_account = fixture.add_wechat_account(owner, "pend").await;
    let pending_binding = fixture
        .add_binding(pending_account, pending_recipient, "context-login-pend")
        .await;
    let pending_now = Utc.with_ymd_and_hms(2026, 2, 6, 0, 0, 0).unwrap();
    fixture
        .set_binding_captured_at(pending_binding, pending_now - chrono::Duration::hours(21))
        .await;
    let target = fixture
        .add_wechat_delivery_target(
            owner,
            pending_account,
            pending_recipient,
            pending_binding,
            pending_now.naive_utc(),
        )
        .await;
    let pending = fixture.pending_store();
    pending
        .stage_context_expired(target.target_id, "待补发登录失效", pending_now)
        .await
        .unwrap();
    let replay = pending
        .replay_for_binding(
            pending_binding,
            pending_now,
            FixedOffset::east_opt(8 * 3600).unwrap(),
            |_| std::future::ready(PendingReplayOutcome::LoginExpired),
        )
        .await
        .unwrap();
    assert_eq!(replay.failed, 1);
    assert_eq!(replay.login_expired, 1);
    assert_eq!(
        fixture.account(pending_account).await.login_state,
        "login_expired"
    );
    let pending_status: String = sqlx::query_scalar(
        "SELECT status FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(target.target_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(pending_status, "pending");
    let (status, error): (String, Option<String>) = sqlx::query_as(
        "SELECT status, error_message FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry'",
    )
    .bind(pending_binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert!(
        error
            .as_deref()
            .is_some_and(|value| value.contains("登录失效"))
    );
}

#[tokio::test]
async fn keepalive_toctou_rechecks_target_after_candidates_are_claimed() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-keepalive-toctou").await;
    let captured = Utc.with_ymd_and_hms(2026, 2, 7, 0, 0, 0).unwrap();
    let due = captured + chrono::Duration::hours(21);
    let policy = WechatQuotaPolicy::default();

    let first_recipient = fixture.add_named_recipient(owner, "toctou-first").await;
    let first_account = fixture.add_wechat_account(owner, "toctou-first").await;
    let first_binding = fixture
        .add_binding(first_account, first_recipient, "context-toctou-first")
        .await;
    fixture
        .set_binding_captured_at(first_binding, captured)
        .await;
    fixture.set_binding_keepalive(first_binding, true).await;

    let second_recipient = fixture.add_named_recipient(owner, "toctou-second").await;
    let second_account = fixture.add_wechat_account(owner, "toctou-second").await;
    let second_binding = fixture
        .add_binding(second_account, second_recipient, "context-toctou-second")
        .await;
    fixture
        .set_binding_captured_at(second_binding, captured)
        .await;
    fixture.set_binding_keepalive(second_binding, true).await;

    let third_recipient = fixture.add_named_recipient(owner, "toctou-third").await;
    let third_account = fixture.add_wechat_account(owner, "toctou-third").await;
    let third_binding = fixture
        .add_binding(third_account, third_recipient, "context-toctou-third")
        .await;
    fixture
        .set_binding_captured_at(third_binding, captured)
        .await;
    fixture.set_binding_keepalive(third_binding, true).await;

    let notices = fixture.notice_service();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let pool = fixture.pool.clone();
    let calls_for_send = calls.clone();
    let report = notices
        .send_due_keepalive(due, 10, policy, move |claim| {
            calls_for_send.lock().unwrap().push(claim.notice_id);
            let pool = pool.clone();
            async move {
                sqlx::query("UPDATE recipients SET enabled = FALSE WHERE id = ?")
                    .bind(second_recipient)
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "UPDATE delivery_accounts a \
                     JOIN recipient_bindings rb ON rb.delivery_account_id = a.id \
                     SET a.enabled = FALSE WHERE rb.id = ?",
                )
                .bind(third_binding)
                .execute(&pool)
                .await
                .unwrap();
                NoticeSendOutcome::Delivered
            }
        })
        .await
        .unwrap();
    assert_eq!(report.sent, 1);
    assert_eq!(report.failed, 2);
    assert_eq!(calls.lock().unwrap().len(), 1);
    for binding_id in [second_binding, third_binding] {
        let (status, error): (String, Option<String>) = sqlx::query_as(
            "SELECT status, error_message FROM delivery_notices \
             WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry'",
        )
        .bind(binding_id)
        .fetch_one(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some("保活目标已不可用"));
    }
}

#[tokio::test]
async fn pending_and_recovery_skip_disabled_recipient_or_account_before_send() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-send-gates").await;
    let now = Utc.with_ymd_and_hms(2026, 2, 8, 2, 0, 0).unwrap();
    let offset = FixedOffset::east_opt(8 * 3600).unwrap();

    let recipient = fixture
        .add_named_recipient(owner, "send-gate-pending")
        .await;
    let account = fixture.add_wechat_account(owner, "send-gate-pending").await;
    let binding = fixture
        .add_binding(account, recipient, "context-send-gate-pending")
        .await;
    fixture.set_binding_captured_at(binding, now).await;
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
        .await;
    let pending = fixture.pending_store();
    pending
        .stage_context_expired(target.target_id, "停用不补发", now)
        .await
        .unwrap();

    let sent = Arc::new(Mutex::new(0usize));
    sqlx::query("UPDATE recipients SET enabled = FALSE WHERE id = ?")
        .bind(recipient)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let sent_for_send = sent.clone();
    let report = pending
        .replay_for_binding(binding, now, offset, move |_| {
            *sent_for_send.lock().unwrap() += 1;
            std::future::ready(PendingReplayOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(report.failed, 1);
    assert_eq!(*sent.lock().unwrap(), 0);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(target.target_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "pending", "停用接收人时待补发不得被发送");

    sqlx::query("UPDATE recipients SET enabled = TRUE WHERE id = ?")
        .bind(recipient)
        .execute(&fixture.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE delivery_accounts SET enabled = FALSE WHERE id = ?")
        .bind(account)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let sent_for_send = sent.clone();
    let report = pending
        .replay_for_binding(binding, now, offset, move |_| {
            *sent_for_send.lock().unwrap() += 1;
            std::future::ready(PendingReplayOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(report.failed, 1);
    assert_eq!(*sent.lock().unwrap(), 0);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(target.target_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "pending", "停用账号时待补发不得被发送");

    sqlx::query("UPDATE delivery_accounts SET enabled = TRUE WHERE id = ?")
        .bind(account)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let sent_for_send = sent.clone();
    let outcome = pending
        .replay_for_binding(binding, now, offset, move |_| {
            *sent_for_send.lock().unwrap() += 1;
            std::future::ready(PendingReplayOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(outcome.delivered, 1);
    assert_eq!(*sent.lock().unwrap(), 1);

    fixture.set_binding_recovery_pending(binding, true).await;
    let notices = fixture.notice_service();
    sqlx::query("UPDATE recipients SET enabled = FALSE WHERE id = ?")
        .bind(recipient)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let sent_for_send = sent.clone();
    let error = notices
        .confirm_recovery(binding, now, move |_| {
            *sent_for_send.lock().unwrap() += 1;
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap_err();
    assert!(matches!(error, NoticeError::Unavailable), "{error:?}");
    assert_eq!(*sent.lock().unwrap(), 1);
    let pending_notices: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'recovery_confirmed'",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(pending_notices, 0);

    sqlx::query("UPDATE recipients SET enabled = TRUE WHERE id = ?")
        .bind(recipient)
        .execute(&fixture.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE delivery_accounts SET enabled = FALSE WHERE id = ?")
        .bind(account)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let sent_for_send = sent.clone();
    let error = notices
        .confirm_recovery(binding, now, move |_| {
            *sent_for_send.lock().unwrap() += 1;
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap_err();
    assert!(matches!(error, NoticeError::Unavailable), "{error:?}");
    assert_eq!(*sent.lock().unwrap(), 1, "停用账号时恢复确认不得发送");

    sqlx::query("UPDATE delivery_accounts SET enabled = TRUE WHERE id = ?")
        .bind(account)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let sent_for_send = sent.clone();
    let outcome = notices
        .confirm_recovery(binding, now, move |_| {
            *sent_for_send.lock().unwrap() += 1;
            std::future::ready(NoticeSendOutcome::Delivered)
        })
        .await
        .unwrap();
    assert_eq!(outcome, RecoveryNoticeOutcome::Sent);
    assert_eq!(*sent.lock().unwrap(), 2);
}

#[tokio::test]
async fn pending_and_recovery_retries_are_scheduled_without_next_inbound() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-retry-schedule").await;
    let now = Utc.with_ymd_and_hms(2026, 2, 8, 1, 0, 0).unwrap();
    let offset = FixedOffset::east_opt(8 * 3600).unwrap();

    let pending_recipient = fixture.add_named_recipient(owner, "pending-schedule").await;
    let pending_account = fixture.add_wechat_account(owner, "pending-schedule").await;
    let pending_binding = fixture
        .add_binding(
            pending_account,
            pending_recipient,
            "context-pending-schedule",
        )
        .await;
    fixture.set_binding_captured_at(pending_binding, now).await;
    let target = fixture
        .add_wechat_delivery_target(
            owner,
            pending_account,
            pending_recipient,
            pending_binding,
            now.naive_utc(),
        )
        .await;
    let pending = fixture.pending_store();
    pending
        .stage_context_expired(target.target_id, "退避重试", now)
        .await
        .unwrap();
    let first = pending
        .replay_for_binding(pending_binding, now, offset, |_| {
            std::future::ready(PendingReplayOutcome::Retryable)
        })
        .await
        .unwrap();
    assert_eq!(first.failed, 1);
    let (pending_id, next_retry_at, attempts): (i64, Option<NaiveDateTime>, i32) = sqlx::query_as(
        "SELECT id, next_retry_at, replay_attempts FROM wechat_pending_outbox \
             WHERE delivery_leg_target_id = ?",
    )
    .bind(target.target_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        next_retry_at,
        Some((now + chrono::Duration::seconds(5)).naive_utc())
    );
    assert_eq!(attempts, 1);
    let before_due = queries::wechat_pending::list_due_retry_binding_ids(
        &fixture.pool,
        (now + chrono::Duration::seconds(4)).naive_utc(),
        10,
    )
    .await
    .unwrap();
    assert!(!before_due.contains(&pending_binding));
    let at_due = queries::wechat_pending::list_due_retry_binding_ids(
        &fixture.pool,
        (now + chrono::Duration::seconds(5)).naive_utc(),
        10,
    )
    .await
    .unwrap();
    assert!(at_due.contains(&pending_binding));
    let delivered = pending
        .replay_for_binding(
            pending_binding,
            now + chrono::Duration::seconds(5),
            offset,
            |_| std::future::ready(PendingReplayOutcome::Delivered),
        )
        .await
        .unwrap();
    assert_eq!(delivered.delivered, 1);
    let status: String =
        sqlx::query_scalar("SELECT status FROM wechat_pending_outbox WHERE id = ?")
            .bind(pending_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "delivered");

    let exhausted_recipient = fixture
        .add_named_recipient(owner, "pending-exhausted")
        .await;
    let exhausted_account = fixture.add_wechat_account(owner, "pending-exhausted").await;
    let exhausted_binding = fixture
        .add_binding(
            exhausted_account,
            exhausted_recipient,
            "context-pending-exhausted",
        )
        .await;
    fixture
        .set_binding_captured_at(exhausted_binding, now)
        .await;
    let exhausted_target = fixture
        .add_wechat_delivery_target(
            owner,
            exhausted_account,
            exhausted_recipient,
            exhausted_binding,
            now.naive_utc(),
        )
        .await;
    pending
        .stage_context_expired(exhausted_target.target_id, "耗尽重试", now)
        .await
        .unwrap();
    for index in 0..3 {
        let at = now + chrono::Duration::seconds(index * 5);
        pending
            .replay_for_binding(exhausted_binding, at, offset, |_| {
                std::future::ready(PendingReplayOutcome::Retryable)
            })
            .await
            .unwrap();
    }
    let (status, replay_attempts, next_retry_at, expires_at): (
        String,
        i32,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT status, replay_attempts, next_retry_at, expires_at \
         FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(exhausted_target.target_id)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(replay_attempts, 3);
    assert_eq!(next_retry_at, Some(expires_at));
    let exhausted_due = queries::wechat_pending::list_due_retry_binding_ids(
        &fixture.pool,
        (now + chrono::Duration::seconds(15)).naive_utc(),
        10,
    )
    .await
    .unwrap();
    assert!(!exhausted_due.contains(&exhausted_binding));

    let recovery_recipient = fixture
        .add_named_recipient(owner, "recovery-schedule")
        .await;
    let recovery_account = fixture.add_wechat_account(owner, "recovery-schedule").await;
    let recovery_binding = fixture
        .add_binding(
            recovery_account,
            recovery_recipient,
            "context-recovery-schedule",
        )
        .await;
    fixture.set_binding_captured_at(recovery_binding, now).await;
    fixture
        .set_binding_recovery_pending(recovery_binding, true)
        .await;
    let notices = fixture.notice_service();
    assert_eq!(
        notices
            .confirm_recovery(recovery_binding, now, |_| {
                std::future::ready(NoticeSendOutcome::Retryable)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Retryable
    );
    let (next_retry_at, attempts): (Option<NaiveDateTime>, i32) = sqlx::query_as(
        "SELECT next_retry_at, attempts FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'recovery_confirmed'",
    )
    .bind(recovery_binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(
        next_retry_at,
        Some((now + chrono::Duration::seconds(5)).naive_utc())
    );
    assert_eq!(attempts, 1);
    let recovery_before: Vec<i64> = queries::delivery_notices::list_due_recovery_binding_ids(
        &fixture.pool,
        (now + chrono::Duration::seconds(4)).naive_utc(),
        10,
    )
    .await
    .unwrap();
    assert!(!recovery_before.contains(&recovery_binding));
    let recovery_due: Vec<i64> = queries::delivery_notices::list_due_recovery_binding_ids(
        &fixture.pool,
        (now + chrono::Duration::seconds(5)).naive_utc(),
        10,
    )
    .await
    .unwrap();
    assert!(recovery_due.contains(&recovery_binding));
    assert_eq!(
        notices
            .confirm_recovery(recovery_binding, now + chrono::Duration::seconds(5), |_| {
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Sent
    );
    assert!(
        !queries::recipient_bindings::find_by_id(&fixture.pool, recovery_binding)
            .await
            .unwrap()
            .unwrap()
            .context_recovery_pending
    );

    let exhausted_recovery_recipient = fixture
        .add_named_recipient(owner, "recovery-exhausted")
        .await;
    let exhausted_recovery_account = fixture
        .add_wechat_account(owner, "recovery-exhausted")
        .await;
    let exhausted_recovery_binding = fixture
        .add_binding(
            exhausted_recovery_account,
            exhausted_recovery_recipient,
            "context-recovery-exhausted",
        )
        .await;
    fixture
        .set_binding_captured_at(exhausted_recovery_binding, now)
        .await;
    fixture
        .set_binding_recovery_pending(exhausted_recovery_binding, true)
        .await;
    for index in 0..2 {
        assert_eq!(
            notices
                .confirm_recovery(
                    exhausted_recovery_binding,
                    now + chrono::Duration::seconds(index * 5),
                    |_| { std::future::ready(NoticeSendOutcome::Retryable) }
                )
                .await
                .unwrap(),
            RecoveryNoticeOutcome::Retryable
        );
    }
    assert_eq!(
        notices
            .confirm_recovery(
                exhausted_recovery_binding,
                now + chrono::Duration::seconds(10),
                |_| { std::future::ready(NoticeSendOutcome::Retryable) }
            )
            .await
            .unwrap(),
        RecoveryNoticeOutcome::Failed
    );
    let (status, error): (String, Option<String>) = sqlx::query_as(
        "SELECT status, error_message FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'recovery_confirmed'",
    )
    .bind(exhausted_recovery_binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert!(
        error
            .as_deref()
            .is_some_and(|value| value.contains("重试次数已用尽"))
    );
}

#[tokio::test]
async fn context_expired_keepalive_is_terminal_and_does_not_stack_notices() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-context-expired-terminal").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture
        .add_wechat_account(owner, "context-expired-terminal")
        .await;
    let binding = fixture
        .add_binding(account, recipient, "context-expired-terminal")
        .await;
    let captured = Utc.with_ymd_and_hms(2026, 2, 9, 0, 0, 0).unwrap();
    let due = captured + chrono::Duration::hours(21);
    fixture.set_binding_captured_at(binding, captured).await;
    fixture.set_binding_keepalive(binding, true).await;
    let notices = fixture.notice_service();
    let policy = WechatQuotaPolicy::default();

    let report = notices
        .send_due_keepalive(due, 10, policy, |_| {
            std::future::ready(NoticeSendOutcome::ContextExpired)
        })
        .await
        .unwrap();
    assert_eq!(report.failed, 1);
    assert!(
        queries::recipient_bindings::find_by_id(&fixture.pool, binding)
            .await
            .unwrap()
            .unwrap()
            .context_recovery_pending
    );
    let count_pre_expiry = |pool: MySqlPool, binding_id: i64| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_notices \
             WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry'",
        )
        .bind(binding_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(count_pre_expiry(fixture.pool.clone(), binding).await, 1);
    let (status, error): (String, Option<String>) = sqlx::query_as(
        "SELECT status, error_message FROM delivery_notices \
         WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry'",
    )
    .bind(binding)
    .fetch_one(&fixture.pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(error.as_deref(), Some("保活提醒遇到上下文过期"));
    assert_eq!(
        notices
            .send_due_keepalive(due + chrono::Duration::minutes(1), 10, policy, |_| {
                panic!("上下文过期后不得继续保活");
                #[allow(unreachable_code)]
                std::future::ready(NoticeSendOutcome::Delivered)
            })
            .await
            .unwrap(),
        Default::default()
    );
    assert!(
        notices
            .claim_pre_expiry(
                binding,
                policy,
                None,
                None,
                true,
                due + chrono::Duration::minutes(1)
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(count_pre_expiry(fixture.pool.clone(), binding).await, 1);
}

#[tokio::test]
async fn replaying_pending_is_released_after_lease_and_expired_by_due_cleanup() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-pending-replaying-expire").await;
    let recipient = fixture.add_recipient(owner).await;
    let account = fixture
        .add_wechat_account(owner, "pending-replaying-expire")
        .await;
    let binding = fixture
        .add_binding(account, recipient, "context-replaying-expire")
        .await;
    let now = Utc.with_ymd_and_hms(2026, 2, 10, 1, 0, 0).unwrap();
    let target = fixture
        .add_wechat_delivery_target(owner, account, recipient, binding, now.naive_utc())
        .await;
    sqlx::query("UPDATE delivery_leg_targets SET error_code = '-2' WHERE id = ?")
        .bind(target.target_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    let store = fixture.pending_store();
    store
        .stage_context_expired(target.target_id, "领取后崩溃", now)
        .await
        .unwrap();
    let claimed = store
        .claim_next_for_binding(binding, now)
        .await
        .unwrap()
        .expect("待补发应被领取");
    let status: String =
        sqlx::query_scalar("SELECT status FROM wechat_pending_outbox WHERE id = ?")
            .bind(claimed.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "replaying");

    let early = store
        .expire_due(now + chrono::Duration::seconds(1))
        .await
        .unwrap();
    assert!(early.is_empty());
    let status: String =
        sqlx::query_scalar("SELECT status FROM wechat_pending_outbox WHERE id = ?")
            .bind(claimed.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "replaying", "租约未过期不得回收 replaying");

    let lease = qbotmessager::services::wechat::pending_store::REPLAY_LEASE_SECONDS;
    let released = store
        .expire_due(now + chrono::Duration::seconds(lease + 1))
        .await
        .unwrap();
    assert!(released.is_empty());
    let (status, next_retry_at): (String, Option<NaiveDateTime>) =
        sqlx::query_as("SELECT status, next_retry_at FROM wechat_pending_outbox WHERE id = ?")
            .bind(claimed.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    assert!(next_retry_at.is_none());

    let expired = store
        .expire_due(now + chrono::Duration::hours(2))
        .await
        .unwrap();
    assert!(expired.contains(&target.delivery_id));
    let status: String =
        sqlx::query_scalar("SELECT status FROM wechat_pending_outbox WHERE id = ?")
            .bind(claimed.id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(status, "expired");
    let (target_status, error_message): (String, Option<String>) =
        sqlx::query_as("SELECT status, error_message FROM delivery_leg_targets WHERE id = ?")
            .bind(target.target_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert_eq!(target_status, "expired");
    assert_eq!(error_message.as_deref(), Some("待补发窗口已结束"));
}

// ------------------------------------------------------------------ 微信登录 API 生产路径

struct MockWechatLoginState {
    qr: VecDeque<Value>,
    status: VecDeque<Value>,
    requests: Vec<String>,
}

/// 本地 HTTPS iLink 登录 mock。
///
/// 生产路径固定访问 `https://ilinkai.weixin.qq.com`，测试客户端通过 reqwest
/// `resolve` 把该域名指向本地回环端口并接受自签名证书；域名白名单与端口校验
/// 在服务端仍按生产规则执行。
struct MockWechatLogin {
    address: SocketAddr,
    state: Arc<Mutex<MockWechatLoginState>>,
    stop: Arc<AtomicBool>,
}

impl MockWechatLogin {
    fn start() -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert = pem_der(include_str!("fixtures/wechat_login_tls_cert.pem"));
        let key = pem_der(include_str!("fixtures/wechat_login_tls_key.pem"));
        let config = Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(cert)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
                )
                .expect("构造 TLS mock 配置失败"),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("绑定 TLS mock 端口失败");
        listener
            .set_nonblocking(true)
            .expect("设置 TLS mock 非阻塞失败");
        let address = listener.local_addr().expect("读取 TLS mock 地址失败");
        let state = Arc::new(Mutex::new(MockWechatLoginState {
            qr: VecDeque::new(),
            status: VecDeque::new(),
            requests: Vec::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = state.clone();
        let thread_stop = stop.clone();
        thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        serve_mock_login(stream, config.clone(), thread_state.clone())
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(StdDuration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            address,
            state,
            stop,
        }
    }

    fn push_qr(&self, value: Value) {
        self.state.lock().unwrap().qr.push_back(value);
    }

    fn push_status(&self, value: Value) {
        self.state.lock().unwrap().status.push_back(value);
    }

    fn requests(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.clone()
    }
}

impl Drop for MockWechatLogin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn pem_der(pem: &str) -> Vec<u8> {
    let content: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .map(str::trim)
        .collect();
    STANDARD.decode(content).expect("PEM 解码失败")
}

fn serve_mock_login(
    stream: TcpStream,
    config: Arc<rustls::ServerConfig>,
    state: Arc<Mutex<MockWechatLoginState>>,
) {
    let _ = stream.set_read_timeout(Some(StdDuration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(StdDuration::from_secs(5)));
    let Ok(connection) = rustls::ServerConnection::new(config) else {
        return;
    };
    let mut tls = rustls::StreamOwned::new(connection, stream);
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        match tls.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let path = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/")
        .to_string();
    let content_length = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .next()
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        match tls.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    let response = {
        let mut inner = state.lock().unwrap();
        inner.requests.push(path.clone());
        if path.starts_with("/ilink/bot/get_bot_qrcode") {
            inner.qr.pop_front().unwrap_or_else(|| json!({"ret": 500}))
        } else if path.starts_with("/ilink/bot/get_qrcode_status") {
            inner
                .status
                .pop_front()
                .unwrap_or_else(|| json!({"status": "wait"}))
        } else {
            json!({"ret": 404})
        }
    };
    let body = serde_json::to_vec(&response).expect("序列化 mock 响应失败");
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = tls.write_all(head.as_bytes());
    let _ = tls.write_all(&body);
    let _ = tls.flush();
    tls.conn.send_close_notify();
}

async fn login_api_state(
    fixture: &Fixture,
    mock_address: SocketAddr,
    owner: i64,
) -> (Arc<AppState>, String) {
    let client = reqwest::Client::builder()
        .timeout(StdDuration::from_secs(10))
        .connect_timeout(StdDuration::from_secs(5))
        .resolve("ilinkai.weixin.qq.com", mock_address)
        .tls_danger_accept_invalid_certs(true)
        .build()
        .expect("构造 TLS mock 客户端失败");
    let config = Config {
        mysql_url: database_url(),
        app_secret_key: Some(fixture.key.clone()),
        app_name: "QBotMessager".to_string(),
        cookie_name: "sid".to_string(),
        bootstrap_admin_email: String::new(),
        bootstrap_admin_password: String::new(),
        qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
        db_pool_size: 10,
        db_max_overflow: 20,
        db_pool_timeout: 10,
        push_queue_max: 20,
        push_queue_max_per_user: 20,
        app_mode: Default::default(),
        worker_shards: 1,
        worker_shard_indices: vec![0],
        retention: Default::default(),
        trust_proxy: false,
        trusted_proxies: Vec::new(),
        static_dir: PathBuf::from("./web/out"),
        http_port: 3000,
        worker_health_addr: None,
        actix_workers: 2,
    };
    let runtime = RuntimeSettings::new(Some(fixture.key.clone()));
    let mut state = AppState::new(
        fixture.pool.clone(),
        Arc::new(config),
        runtime,
        client.clone(),
        None,
    );
    state.wechat_http = client;
    let user = queries::users::find_by_id(&fixture.pool, owner)
        .await
        .expect("查询测试用户失败")
        .expect("测试用户不存在");
    let token = sessions::create_session(&fixture.pool, &user, 72, None, None)
        .await
        .expect("创建测试会话失败");
    (Arc::new(state), token)
}

macro_rules! login_api_app {
    ($state:expr) => {
        actix_web::test::init_service(
            actix_web::App::new()
                .app_data(actix_web::web::Data::from($state))
                .configure(qbotmessager::api::configure),
        )
        .await
    };
}

macro_rules! login_api_send {
    ($app:expr, $request:expr) => {{
        let response = test::call_service(&$app, $request.to_request()).await;
        let status = response.status();
        let body = test::read_body(response).await;
        let value: Value = serde_json::from_slice(&body).unwrap_or_else(|_| {
            panic!(
                "响应不是 JSON（{status}）：{}",
                String::from_utf8_lossy(&body)
            )
        });
        (status, value)
    }};
}

fn auth_request(method: actix_web::http::Method, uri: String, token: &str) -> TestRequest {
    TestRequest::default()
        .method(method)
        .uri(&uri)
        .insert_header((header::COOKIE, format!("sid={token}")))
}

fn qr_response(qrcode: &str) -> Value {
    json!({
        "qrcode": qrcode,
        "qrcode_img_content": format!("https://example.invalid/qr/{qrcode}"),
    })
}

fn confirmed_status(bot_id: &str, token: &str, user_id: &str) -> Value {
    json!({
        "status": "confirmed",
        "bot_token": token,
        "ilink_bot_id": bot_id,
        "baseurl": "https://ilinkai.weixin.qq.com",
        "ilink_user_id": user_id,
    })
}

#[tokio::test]
async fn api_wechat_login_same_bot_updates_account_stops_old_poller_and_clears_cursor() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-api-same").await;
    let mock = MockWechatLogin::start();
    let (state, session_token) = login_api_state(&fixture, mock.address, owner).await;
    let bot_id = format!("bot-api-same-{}", fixture.prefix);
    let account = fixture
        .service()
        .apply_confirmed_login(
            owner,
            None,
            &Fixture::credentials(&bot_id, "api-old-token", "api-old-user"),
            false,
            Utc::now(),
        )
        .await
        .expect("创建微信账号失败")
        .delivery_account_id;
    let recipient = fixture.add_recipient(owner).await;
    let binding_id = fixture
        .add_binding(account, recipient, "api-old-context")
        .await;
    let previous_poll = Utc
        .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .unwrap()
        .naive_utc();
    sqlx::query(
        "UPDATE wechat_ilink_accounts SET get_updates_buf = 'cursor-api-old', \
         last_success_poll_at = ?, poller_state = 'running' WHERE delivery_account_id = ?",
    )
    .bind(previous_poll)
    .bind(account)
    .execute(&fixture.pool)
    .await
    .unwrap();

    let cancelled = Arc::new(AtomicBool::new(false));
    let started = Arc::new(tokio::sync::Notify::new());
    let cancelled_runner = cancelled.clone();
    let started_runner = started.clone();
    let report = state
        .wechat
        .sync_accounts(
            vec![PollerAccount {
                id: account,
                revision: 1,
            }],
            move |_account, token| {
                let cancelled = cancelled_runner.clone();
                let started = started_runner.clone();
                async move {
                    started.notify_one();
                    token.cancelled().await;
                    cancelled.store(true, Ordering::SeqCst);
                }
            },
        )
        .await;
    assert_eq!(report.started, 1);
    tokio::time::timeout(StdDuration::from_secs(2), started.notified())
        .await
        .expect("旧 poller 应已启动");

    mock.push_qr(qr_response("api-qr-same"));
    mock.push_status(confirmed_status(&bot_id, "api-new-token", "api-new-user"));
    let app = login_api_app!(state.clone());

    let start = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::POST,
            format!("/api/delivery-accounts/{account}/wechat-login"),
            &session_token,
        )
    );
    assert_eq!(start.0, StatusCode::CREATED, "{}", start.1);
    assert_eq!(start.1["status"], "wait");
    assert_eq!(start.1["qrcode"], "api-qr-same");
    assert_eq!(
        start.1["qrcode_url"],
        "https://example.invalid/qr/api-qr-same"
    );
    let session_id = start.1["id"].as_i64().expect("响应应包含 session id");

    let poll = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::GET,
            format!("/api/wechat-login-sessions/{session_id}"),
            &session_token,
        )
    );
    assert_eq!(poll.0, StatusCode::OK, "{}", poll.1);
    assert_eq!(poll.1["status"], "confirmed");
    assert_eq!(poll.1["delivery_account_id"], account);

    assert!(
        cancelled.load(Ordering::SeqCst),
        "同 bot 重新登录后必须立即停止旧 poller"
    );
    assert_eq!(state.wechat.running_accounts().await, 0);

    let updated = fixture.account(account).await;
    assert_eq!(updated.login_state, "active");
    assert_eq!(
        decrypt_secret(&updated.bot_token, Some(&fixture.key)).unwrap(),
        "api-new-token"
    );
    assert_eq!(
        decrypt_secret(
            updated.ilink_user_id.as_deref().expect("应有扫码者"),
            Some(&fixture.key)
        )
        .unwrap(),
        "api-new-user"
    );
    assert!(updated.get_updates_buf.is_none(), "重新登录必须清理旧游标");
    assert!(updated.last_success_poll_at.is_none());
    assert_eq!(updated.poller_state, "stopped");

    let stale_at: Option<NaiveDateTime> =
        sqlx::query_scalar("SELECT context_token_stale_at FROM recipient_bindings WHERE id = ?")
            .bind(binding_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert!(stale_at.is_some(), "旧 context_token 必须标记 stale");

    let session = queries::wechat_login_sessions::find_by_id(&fixture.pool, session_id)
        .await
        .unwrap()
        .expect("登录会话应存在");
    assert_eq!(session.status, "confirmed");
    assert_eq!(session.delivery_account_id, Some(account));
    assert_eq!(session.ilink_bot_id.as_deref(), Some(bot_id.as_str()));
    assert_eq!(
        decrypt_secret(
            session.bot_token.as_deref().expect("会话应保存 token"),
            Some(&fixture.key)
        )
        .unwrap(),
        "api-new-token"
    );
    assert_eq!(
        decrypt_secret(
            session.ilink_user_id.as_deref().expect("会话应保存扫码者"),
            Some(&fixture.key)
        )
        .unwrap(),
        "api-new-user"
    );
    assert!(session.confirmed_at.is_some());

    let requests = mock.requests();
    assert!(
        requests
            .iter()
            .any(|path| path.starts_with("/ilink/bot/get_bot_qrcode")),
        "{requests:?}"
    );
    assert!(
        requests.iter().any(|path| {
            path.starts_with("/ilink/bot/get_qrcode_status") && path.contains("qrcode=api-qr-same")
        }),
        "{requests:?}"
    );
}

#[tokio::test]
async fn api_wechat_login_different_bot_is_rejected_without_overwriting_account() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-api-different").await;
    let mock = MockWechatLogin::start();
    let (state, session_token) = login_api_state(&fixture, mock.address, owner).await;
    let original_bot = format!("bot-api-original-{}", fixture.prefix);
    let account = fixture
        .service()
        .apply_confirmed_login(
            owner,
            None,
            &Fixture::credentials(&original_bot, "api-original-token", "api-original-user"),
            false,
            Utc::now(),
        )
        .await
        .expect("创建微信账号失败")
        .delivery_account_id;
    let recipient = fixture.add_recipient(owner).await;
    let binding_id = fixture
        .add_binding(account, recipient, "api-original-context")
        .await;

    mock.push_qr(qr_response("api-qr-different"));
    mock.push_status(confirmed_status(
        &format!("bot-api-other-{}", fixture.prefix),
        "api-other-token",
        "api-other-user",
    ));
    let app = login_api_app!(state.clone());

    let start = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::POST,
            format!("/api/delivery-accounts/{account}/wechat-login"),
            &session_token,
        )
    );
    assert_eq!(start.0, StatusCode::CREATED, "{}", start.1);
    let session_id = start.1["id"].as_i64().unwrap();

    let poll = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::GET,
            format!("/api/wechat-login-sessions/{session_id}"),
            &session_token,
        )
    );
    assert_eq!(poll.0, StatusCode::OK, "{}", poll.1);
    assert_eq!(poll.1["status"], "error");
    let message = poll.1["message"].as_str().unwrap_or_default();
    assert!(message.contains("未覆盖原账号"), "{message}");

    let account_row = fixture.account(account).await;
    assert_eq!(account_row.ilink_bot_id, original_bot);
    assert_eq!(
        decrypt_secret(&account_row.bot_token, Some(&fixture.key)).unwrap(),
        "api-original-token"
    );
    let session = queries::wechat_login_sessions::find_by_id(&fixture.pool, session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.status, "error");
    assert_eq!(
        session.last_error_code.as_deref(),
        Some("bot_already_linked")
    );
    let stale_at: Option<NaiveDateTime> =
        sqlx::query_scalar("SELECT context_token_stale_at FROM recipient_bindings WHERE id = ?")
            .bind(binding_id)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
    assert!(stale_at.is_none(), "被拒绝的不同 bot 登录不得标记旧绑定");
}

#[tokio::test]
async fn api_wechat_login_owner_change_requires_confirmation() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-api-before").await;
    let next_owner = fixture.user("owner-api-after").await;
    let mock = MockWechatLogin::start();
    let (state, session_token) = login_api_state(&fixture, mock.address, owner).await;
    let bot_id = format!("bot-api-owner-{}", fixture.prefix);
    let account = fixture
        .service()
        .apply_confirmed_login(
            owner,
            None,
            &Fixture::credentials(&bot_id, "api-owner-token", "api-owner-user"),
            false,
            Utc::now(),
        )
        .await
        .expect("创建微信账号失败")
        .delivery_account_id;

    mock.push_qr(qr_response("api-qr-owner"));
    let app = login_api_app!(state.clone());
    let start = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::POST,
            format!("/api/delivery-accounts/{account}/wechat-login"),
            &session_token,
        )
    );
    assert_eq!(start.0, StatusCode::CREATED, "{}", start.1);
    let session_id = start.1["id"].as_i64().unwrap();

    sqlx::query("UPDATE delivery_accounts SET owner_user_id = ? WHERE id = ?")
        .bind(next_owner)
        .bind(account)
        .execute(&fixture.pool)
        .await
        .unwrap();
    mock.push_status(confirmed_status(
        &bot_id,
        "api-owner-new-token",
        "api-owner-new-user",
    ));

    let poll = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::GET,
            format!("/api/wechat-login-sessions/{session_id}"),
            &session_token,
        )
    );
    assert_eq!(poll.0, StatusCode::OK, "{}", poll.1);
    assert_eq!(poll.1["status"], "need_owner_confirm");
    let message = poll.1["message"].as_str().unwrap_or_default();
    assert!(message.contains("需要二次确认"), "{message}");

    let account_row = fixture.delivery_account(account).await;
    assert_eq!(account_row.owner_user_id, next_owner);
    let wechat = fixture.account(account).await;
    assert_eq!(
        decrypt_secret(&wechat.bot_token, Some(&fixture.key)).unwrap(),
        "api-owner-token"
    );
    let session = queries::wechat_login_sessions::find_by_id(&fixture.pool, session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.status, "need_owner_confirm");
    assert_eq!(
        session.last_error_code.as_deref(),
        Some("owner_change_requires_confirmation")
    );
    assert!(session.confirmed_at.is_none());

    let confirm = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::POST,
            format!("/api/wechat-login-sessions/{session_id}/confirm-owner-change"),
            &session_token,
        )
    );
    assert_eq!(confirm.0, StatusCode::OK, "{}", confirm.1);
    assert_eq!(confirm.1["status"], "confirmed");
    let account_row = fixture.delivery_account(account).await;
    assert_eq!(account_row.owner_user_id, owner);
    let wechat = fixture.account(account).await;
    assert_eq!(
        decrypt_secret(&wechat.bot_token, Some(&fixture.key)).unwrap(),
        "api-owner-new-token"
    );
    let session = queries::wechat_login_sessions::find_by_id(&fixture.pool, session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.status, "confirmed");
    assert!(session.confirmed_at.is_some());
    assert_eq!(session.last_error_code, None);

    let repeated = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::POST,
            format!("/api/wechat-login-sessions/{session_id}/confirm-owner-change"),
            &session_token,
        )
    );
    assert_eq!(repeated.0, StatusCode::OK, "{}", repeated.1);
    assert_eq!(repeated.1["status"], "confirmed");
}

#[tokio::test]
async fn api_wechat_login_binded_redirect_without_token_is_not_active() {
    let _guard = TEST_LOCK.lock().await;
    let fixture = Fixture::new().await;
    let owner = fixture.user("owner-api-binded").await;
    let mock = MockWechatLogin::start();
    let (state, session_token) = login_api_state(&fixture, mock.address, owner).await;
    let bot_id = format!("bot-api-binded-{}", fixture.prefix);
    let account = fixture
        .service()
        .apply_confirmed_login(
            owner,
            None,
            &Fixture::credentials(&bot_id, "api-binded-token", "api-binded-user"),
            false,
            Utc::now(),
        )
        .await
        .expect("创建微信账号失败")
        .delivery_account_id;
    sqlx::query(
        "UPDATE wechat_ilink_accounts SET login_state = 'login_expired', \
         poller_state = 'stopped', get_updates_buf = 'cursor-binded-old' \
         WHERE delivery_account_id = ?",
    )
    .bind(account)
    .execute(&fixture.pool)
    .await
    .unwrap();

    mock.push_qr(qr_response("api-qr-binded"));
    mock.push_status(json!({"status": "binded_redirect"}));
    let app = login_api_app!(state.clone());

    let start = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::POST,
            format!("/api/delivery-accounts/{account}/wechat-login"),
            &session_token,
        )
    );
    assert_eq!(start.0, StatusCode::CREATED, "{}", start.1);
    let session_id = start.1["id"].as_i64().unwrap();

    let poll = login_api_send!(
        app,
        auth_request(
            actix_web::http::Method::GET,
            format!("/api/wechat-login-sessions/{session_id}"),
            &session_token,
        )
    );
    assert_eq!(poll.0, StatusCode::OK, "{}", poll.1);
    assert_eq!(poll.1["status"], "binded_redirect");
    let message = poll.1["message"].as_str().unwrap_or_default();
    assert!(message.contains("不会标记为正常"), "{message}");

    let account_row = fixture.account(account).await;
    assert_eq!(
        account_row.login_state, "login_expired",
        "无新 token 的 binded_redirect 不得把账号置为 active"
    );
    assert_eq!(
        decrypt_secret(&account_row.bot_token, Some(&fixture.key)).unwrap(),
        "api-binded-token"
    );
    assert_eq!(
        account_row.get_updates_buf.as_deref(),
        Some("cursor-binded-old")
    );
    let session = queries::wechat_login_sessions::find_by_id(&fixture.pool, session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.status, "binded_redirect");
    assert_eq!(session.last_error_code.as_deref(), Some("missing_token"));
}
