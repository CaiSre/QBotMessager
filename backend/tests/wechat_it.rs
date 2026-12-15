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
use chrono::{NaiveDateTime, Utc};
use qbotmessager::crypto::{decrypt_secret, hash_token};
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
use qbotmessager::services::wechat::inbound::{InboundOutcome, WechatInboundService};
use qbotmessager::services::wechat::login::LoginCredentials;
use qbotmessager::services::wechat::poller::InboundText;
use qbotmessager::services::wechat::token::ContextToken;
use qbotmessager::services::wechat::token_store::WechatTokenStore;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use tracing_subscriber::fmt::MakeWriter;

static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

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
async fn same_bot_updates_in_place_and_stales_old_contexts() {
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
