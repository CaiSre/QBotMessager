//! 微信 iLink 协议与生产持久化集成测试。
//!
//! 套件使用独立数据库 `qbot_test_wechat`。当前覆盖账号归并的四个分支；
//! 后续 poller、绑定、token、pending、notice 与告警测试共用本套件夹具。

mod common;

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
use qbotmessager::services::wechat::client::{ApiBase, BotToken, UserId};
use qbotmessager::services::wechat::login::LoginCredentials;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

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
        let now = Utc::now().naive_utc();
        sqlx::query(
            "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
             VALUES (?, ?, TRUE, ?, ?)",
        )
        .bind(owner_user_id)
        .bind(format!("{}-recipient", self.prefix))
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .expect("创建接收人失败")
        .last_insert_id() as i64
    }

    fn service(&self) -> WechatAccountService {
        WechatAccountService::new(self.pool.clone(), Some(self.key.clone()))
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
