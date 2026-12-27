//! 数据保留集成测试。
//!
//! 使用真实 MySQL 验证各表按保留天数删除、投递正文与 payload 单独清空，
//! 以及未过期/最近数据不受影响。

mod common;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration as StdDuration;

use chrono::{Duration, NaiveDateTime, Timelike, Utc};
use qbotmessager::config::{Config, RetentionPolicy};
use qbotmessager::services::delivery::domain::Provider;
use qbotmessager::services::delivery::job::{DeliveryLegJob, RenderedLegContent};
use qbotmessager::services::delivery::queue_ops;
use qbotmessager::services::queue::{
    self, PushQueue, PushTopologyError, QueueError, RegistrationRecoveryError, SentGuard,
    leg_dedupe_key,
};
use qbotmessager::services::retention;
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::state::AppState;
use qbotmessager::worker;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use tracing_subscriber::fmt::MakeWriter;

static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
static CLEANUP_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:testpw@127.0.0.1:13306/qbot_test_retention".to_string()
        });
    common::with_database(&url, "qbot_test_retention")
}

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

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

fn parse_log_field(logs: &str, key: &str) -> u64 {
    let marker = format!("{key}=");
    for token in logs.split_whitespace() {
        if let Some(raw) = token.strip_prefix(&marker) {
            let digits: String = raw.chars().take_while(|ch| ch.is_ascii_digit()).collect();
            if !digits.is_empty() {
                return digits
                    .parse()
                    .unwrap_or_else(|err| panic!("日志字段 {key} 解析失败：{err}，原文={logs}"));
            }
        }
    }
    panic!("日志缺少字段 {key}：{logs}");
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

async fn count(pool: &MySqlPool, sql: &'static str, value: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(value)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|err| panic!("统计失败：{err}"))
}

#[tokio::test]
async fn cleanup_respects_retention_days_and_clears_delivery_payloads() {
    let _guard = CLEANUP_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let email = format!("retention-{suffix}@example.com");
    let audit_target = format!("audit-{suffix}");
    let request_old = format!("delivery-old-{suffix}");
    let request_recent = format!("delivery-recent-{suffix}");
    let request_fresh = format!("delivery-fresh-{suffix}");

    let user_id = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(&email)
    .bind(format!("retention-{suffix}"))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入测试用户失败")
    .last_insert_id();

    let token_old = format!("{suffix}old");
    let token_revoked = format!("{suffix}revoked");
    let token_active = format!("{suffix}active");
    for (token, expires_at, revoked_at) in [
        (&token_old, now - Duration::days(40), None),
        (
            &token_revoked,
            now + Duration::days(1),
            Some(now - Duration::days(40)),
        ),
        (&token_active, now + Duration::days(1), None),
    ] {
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, expires_at, revoked_at, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(token)
        .bind(user_id)
        .bind(expires_at)
        .bind(revoked_at)
        .bind(now - Duration::days(40))
        .execute(&pool)
        .await
        .expect("插入会话失败");
    }

    sqlx::query(
        "INSERT INTO email_verification_codes \
         (email, purpose, code_hash, expires_at, attempts, created_at) \
         VALUES (?, 'register', 'old', ?, 0, ?), (?, 'register', 'new', ?, 0, ?)",
    )
    .bind(&email)
    .bind(now - Duration::days(10))
    .bind(now - Duration::days(10))
    .bind(&email)
    .bind(now + Duration::days(1))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入验证码失败");

    sqlx::query(
        "INSERT INTO email_code_guards (email, purpose, updated_at) \
         VALUES (?, 'register', ?), (?, 'reset_password', ?)",
    )
    .bind(&email)
    .bind(now - Duration::days(10))
    .bind(&email)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入发码守卫失败");

    sqlx::query(
        "INSERT INTO admin_audit_logs (actor_user_id, action, target_id, created_at) \
         VALUES (?, 'test.old', ?, ?), (?, 'test.new', ?, ?)",
    )
    .bind(user_id)
    .bind(&audit_target)
    .bind(now - Duration::days(200))
    .bind(user_id)
    .bind(&audit_target)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入审计日志失败");

    for (request_id, created_at, content_text, content_markdown) in [
        (&request_old, now - Duration::days(100), "old-secret", None),
        (
            &request_recent,
            now - Duration::days(10),
            "recent-secret",
            Some("recent-markdown-secret"),
        ),
        (
            &request_fresh,
            now - Duration::days(1),
            "fresh-secret",
            Some("fresh-markdown-secret"),
        ),
    ] {
        sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, channel_id, request_id, mode, hook_type, push_source, \
              source_msgtype, content_text, content_markdown, content_len, status, total_targets, \
              created_at, updated_at) \
             VALUES (?, NULL, ?, 'single', 'github', 'test', 'push', ?, ?, ?, 'delivered', 0, ?, ?)",
        )
        .bind(user_id)
        .bind(request_id)
        .bind(content_text)
        .bind(content_markdown)
        .bind(content_text.len() as i32)
        .bind(created_at)
        .bind(created_at)
        .execute(&pool)
        .await
        .expect("插入投递记录失败");
    }

    let policy = RetentionPolicy::default();
    let report = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("执行保留清理失败");

    assert!(report.sessions >= 2, "{report:?}");
    assert!(report.email_codes >= 1, "{report:?}");
    assert!(report.email_guards >= 1, "{report:?}");
    assert!(report.audit_logs >= 1, "{report:?}");
    assert!(report.deliveries >= 1, "{report:?}");
    assert!(report.delivery_payloads_cleared >= 1, "{report:?}");

    for (token, expected) in [(&token_old, 0), (&token_revoked, 0), (&token_active, 1)] {
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM sessions WHERE token_hash = ?",
                token
            )
            .await,
            expected,
            "会话 {token} 保留结果不符"
        );
    }

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM email_verification_codes WHERE email = ?",
            &email
        )
        .await,
        1,
        "只应保留最近的验证码"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM email_code_guards WHERE email = ?",
            &email
        )
        .await,
        1,
        "只应保留最近使用的发码守卫"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM admin_audit_logs WHERE target_id = ?",
            &audit_target
        )
        .await,
        1,
        "只应保留最近的管理审计日志"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM deliveries WHERE request_id = ?",
            &request_old
        )
        .await,
        0,
        "超过保留期的投递明细应删除"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM deliveries WHERE request_id = ? \
             AND content_text IS NULL AND content_markdown IS NULL",
            &request_recent
        )
        .await,
        1,
        "保留期内但超过正文保留期的投递应清空纯文本与 Markdown 正文"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM deliveries WHERE request_id = ? \
             AND content_text = 'fresh-secret' AND content_markdown = 'fresh-markdown-secret'",
            &request_fresh
        )
        .await,
        1,
        "正文保留期内的投递不应清空"
    );

    // 清理幂等：第二次没有可删行，也不影响剩余数据。
    let again = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("重复执行保留清理失败");
    assert_eq!(again.sessions, 0);
    assert_eq!(again.email_codes, 0);
    assert_eq!(again.email_guards, 0);
    assert_eq!(again.audit_logs, 0);
    assert_eq!(again.deliveries, 0);
    assert_eq!(again.delivery_payloads_cleared, 0);
}

#[tokio::test]
async fn cleanup_covers_deliveries_and_system_alerts_sessions_and_stale_tokens() {
    let _guard = CLEANUP_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user_id = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("retention-delivery-{suffix}@example.com"))
    .bind(format!("retention-delivery-{suffix}"))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入测试用户失败")
    .last_insert_id() as i64;

    let account_id = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', TRUE, ?, ?)",
    )
    .bind(user_id)
    .bind(format!("retention-account-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入投递账号失败")
    .last_insert_id() as i64;

    let recipient_id = sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?)",
    )
    .bind(user_id)
    .bind(format!("retention-recipient-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入接收人失败")
    .last_insert_id() as i64;
    let fresh_recipient_id = sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?)",
    )
    .bind(user_id)
    .bind(format!("retention-recipient-fresh-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入第二个接收人失败")
    .last_insert_id() as i64;

    let mut delivery_ids = Vec::new();
    for (label, created_at) in [
        ("old", now - Duration::days(100)),
        ("recent", now - Duration::days(10)),
        ("fresh", now - Duration::days(1)),
    ] {
        let delivery_id = sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
              payload, content_text, content_len, status, total_targets, created_at, updated_at) \
             VALUES (?, ?, 'single', 'github', 'retention', 'push', ?, ?, ?, 'delivered', 1, ?, ?)",
        )
        .bind(user_id)
        .bind(format!("retention-{label}-{suffix}"))
        .bind(serde_json::json!({"body": format!("payload-{label}")}))
        .bind(format!("content-{label}"))
        .bind(12_i32)
        .bind(created_at)
        .bind(created_at)
        .execute(&pool)
        .await
        .expect("插入 delivery 失败")
        .last_insert_id() as i64;
        delivery_ids.push((label, delivery_id, created_at));
    }

    let old_delivery_id = delivery_ids[0].1;
    let old_leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, leg_role, status, target_count, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', 'parallel', 'succeeded', 1, ?, ?)",
    )
    .bind(old_delivery_id)
    .bind(user_id)
    .bind(now - Duration::days(100))
    .bind(now - Duration::days(100))
    .execute(&pool)
    .await
    .expect("插入 delivery leg 失败")
    .last_insert_id() as i64;
    for (label, created_at) in [
        ("notice-old", now - Duration::days(40)),
        ("notice-recent", now - Duration::days(10)),
    ] {
        sqlx::query(
            "INSERT INTO delivery_notices \
             (owner_user_id, notice_type, dedupe_key, status, title, created_at, updated_at) \
             VALUES (?, 'keepalive', ?, 'sent', '保留测试', ?, ?)",
        )
        .bind(user_id)
        .bind(format!("{label}-{suffix}"))
        .bind(created_at)
        .bind(created_at)
        .execute(&pool)
        .await
        .expect("插入 delivery notice 失败");
    }

    for (key, status, resolved_at) in [
        (
            "alert-resolved-old",
            "resolved",
            Some(now - Duration::days(40)),
        ),
        (
            "alert-resolved-recent",
            "resolved",
            Some(now - Duration::days(10)),
        ),
        ("alert-firing-old", "firing", None),
    ] {
        sqlx::query(
            "INSERT INTO system_alerts \
             (severity, alert_type, dedupe_key, status, title, body, first_seen_at, last_seen_at, \
              resolved_at, created_at, updated_at) \
             VALUES ('P1', 'retention_test', ?, ?, '保留测试', 'body', ?, ?, ?, ?, ?)",
        )
        .bind(format!("{key}-{suffix}"))
        .bind(status)
        .bind(now - Duration::days(50))
        .bind(now - Duration::days(40))
        .bind(resolved_at)
        .bind(now - Duration::days(50))
        .bind(now - Duration::days(40))
        .execute(&pool)
        .await
        .expect("插入 system alert 失败");
    }

    for (label, status, target_status, completed_at) in [
        (
            "pending-completed-old",
            "replayed",
            "delivered",
            now - Duration::days(10),
        ),
        (
            "pending-completed-recent",
            "expired",
            "expired",
            now - Duration::days(1),
        ),
        (
            "pending-active-old",
            "active",
            "pending",
            now - Duration::days(20),
        ),
    ] {
        let target_id = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
              created_at, updated_at) \
             VALUES (?, ?, 'recipient', ?, ?, ?, ?, ?)",
        )
        .bind(old_delivery_id)
        .bind(old_leg_id)
        .bind(format!("{label}-{suffix}"))
        .bind(label)
        .bind(target_status)
        .bind(now - Duration::days(20))
        .bind(completed_at)
        .execute(&pool)
        .await
        .expect("插入 delivery target 失败")
        .last_insert_id();
        sqlx::query(
            "INSERT INTO wechat_pending_outbox \
             (delivery_id, delivery_leg_id, delivery_leg_target_id, content, original_created_at, \
              expires_at, status, completed_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'enc1:placeholder', ?, ?, ?, ?, ?, ?)",
        )
        .bind(old_delivery_id)
        .bind(old_leg_id)
        .bind(target_id)
        .bind(now - Duration::days(20))
        .bind(now + Duration::days(1))
        .bind(status)
        .bind(completed_at)
        .bind(now - Duration::days(20))
        .bind(completed_at)
        .execute(&pool)
        .await
        .expect("插入待补发记录失败");
    }

    for (label, status, expires_at, updated_at) in [
        (
            "login-expired",
            "pending",
            now - Duration::days(2),
            now - Duration::days(2),
        ),
        (
            "login-cancelled",
            "cancelled",
            now + Duration::days(1),
            now - Duration::days(2),
        ),
        ("login-active", "pending", now + Duration::days(1), now),
    ] {
        sqlx::query(
            "INSERT INTO wechat_login_sessions \
             (owner_user_id, qrcode, status, refresh_count, created_at, updated_at, expires_at) \
             VALUES (?, ?, ?, 0, ?, ?, ?)",
        )
        .bind(user_id)
        .bind(format!("{label}-{suffix}"))
        .bind(status)
        .bind(now - Duration::days(2))
        .bind(updated_at)
        .bind(expires_at)
        .execute(&pool)
        .await
        .expect("插入微信登录会话失败");
    }

    for (label, status, expires_at, updated_at) in [
        (
            "bind-expired",
            "pending",
            now - Duration::days(2),
            now - Duration::days(2),
        ),
        (
            "bind-cancelled",
            "cancelled",
            now + Duration::days(1),
            now - Duration::days(2),
        ),
        ("bind-active", "pending", now + Duration::days(1), now),
    ] {
        sqlx::query(
            "INSERT INTO recipient_bind_sessions \
             (code_hash, created_by, recipient_id, delivery_account_id, provider, status, \
              attempts, created_at, updated_at, expires_at) \
             VALUES (?, ?, ?, ?, 'wechat_ilink', ?, 0, ?, ?, ?)",
        )
        .bind(format!("{label}-{suffix}"))
        .bind(user_id)
        .bind(recipient_id)
        .bind(account_id)
        .bind(status)
        .bind(now - Duration::days(2))
        .bind(updated_at)
        .bind(expires_at)
        .execute(&pool)
        .await
        .expect("插入绑定会话失败");
    }

    for (label, binding_recipient_id, captured_at) in [
        ("stale", recipient_id, now - Duration::days(40)),
        ("fresh", fresh_recipient_id, now - Duration::days(1)),
    ] {
        sqlx::query(
            "INSERT INTO recipient_bindings \
             (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
              context_token, context_token_hash, context_token_captured_at, created_at, updated_at) \
             VALUES (?, ?, 'wechat_ilink', 'enc1:user', ?, 'enc1:context', ?, ?, ?, ?)",
        )
        .bind(binding_recipient_id)
        .bind(account_id)
        .bind(format!("hash-{label}-{suffix}"))
        .bind(format!("context-hash-{label}-{suffix}"))
        .bind(captured_at)
        .bind(captured_at)
        .bind(captured_at)
        .execute(&pool)
        .await
        .expect("插入接收人绑定失败");
    }

    let report = retention::cleanup_once(&pool, &RetentionPolicy::default(), now)
        .await
        .expect("执行扩展保留清理失败");

    assert!(report.deliveries >= 1, "{report:?}");
    assert!(report.delivery_payloads_cleared >= 1, "{report:?}");
    assert!(report.delivery_notices >= 1, "{report:?}");
    assert!(report.system_alerts >= 1, "{report:?}");
    assert!(report.wechat_pending >= 1, "{report:?}");
    assert_eq!(report.wechat_login_sessions, 2, "{report:?}");
    assert_eq!(report.recipient_bind_sessions, 2, "{report:?}");
    assert_eq!(report.stale_context_tokens, 1, "{report:?}");

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM deliveries WHERE request_id = ?",
            &format!("retention-old-{suffix}")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM deliveries \
             WHERE request_id = ? AND payload IS NULL AND content_text IS NULL",
            &format!("retention-recent-{suffix}")
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM deliveries \
             WHERE request_id = ? AND payload IS NOT NULL AND content_text IS NOT NULL",
            &format!("retention-fresh-{suffix}")
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM delivery_notices WHERE dedupe_key = ?",
            &format!("notice-old-{suffix}")
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM delivery_notices WHERE dedupe_key = ?",
            &format!("notice-recent-{suffix}")
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM system_alerts WHERE dedupe_key = ?",
            &format!("alert-resolved-old-{suffix}")
        )
        .await,
        0
    );
    for key in ["alert-resolved-recent", "alert-firing-old"] {
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM system_alerts WHERE dedupe_key = ?",
                &format!("{key}-{suffix}")
            )
            .await,
            1
        );
    }
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM wechat_login_sessions WHERE qrcode = ?",
            &format!("login-active-{suffix}")
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bind_sessions WHERE code_hash = ?",
            &format!("bind-active-{suffix}")
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings \
             WHERE platform_user_hash = ? AND context_token IS NULL AND context_token_hash IS NULL \
             AND context_token_stale_at IS NOT NULL",
            &format!("hash-stale-{suffix}")
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings \
             WHERE platform_user_hash = ? AND context_token IS NOT NULL AND context_token_hash IS NOT NULL",
            &format!("hash-fresh-{suffix}")
        )
        .await,
        1
    );
}

#[tokio::test]
async fn zero_days_disable_configurable_cleanup_but_keep_fixed_windows() {
    let _guard = CLEANUP_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user_id = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("retention-zero-{suffix}@example.com"))
    .bind(format!("retention-zero-{suffix}"))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入测试用户失败")
    .last_insert_id() as i64;
    let account_id = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', TRUE, ?, ?)",
    )
    .bind(user_id)
    .bind(format!("retention-zero-account-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入投递账号失败")
    .last_insert_id() as i64;
    let recipient_id = sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?)",
    )
    .bind(user_id)
    .bind(format!("retention-zero-recipient-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入接收人失败")
    .last_insert_id() as i64;

    sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          payload, content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', 'retention', 'push', '{}', 'old', 3, 'failed', 0, ?, ?)",
    )
    .bind(user_id)
    .bind(format!("retention-zero-old-delivery-{suffix}"))
    .bind(now - Duration::days(100))
    .bind(now - Duration::days(100))
    .execute(&pool)
    .await
    .expect("插入 delivery 失败");
    sqlx::query(
        "INSERT INTO system_alerts \
         (severity, alert_type, dedupe_key, status, title, body, first_seen_at, last_seen_at, \
          resolved_at, created_at, updated_at) \
         VALUES ('P1', 'retention_zero', ?, 'resolved', '保留', 'body', ?, ?, ?, ?, ?)",
    )
    .bind(format!("alert-zero-{suffix}"))
    .bind(now - Duration::days(50))
    .bind(now - Duration::days(40))
    .bind(now - Duration::days(40))
    .bind(now - Duration::days(50))
    .bind(now - Duration::days(40))
    .execute(&pool)
    .await
    .expect("插入 system alert 失败");
    sqlx::query(
        "INSERT INTO wechat_login_sessions \
         (owner_user_id, qrcode, status, refresh_count, created_at, updated_at, expires_at) \
         VALUES (?, ?, 'pending', 0, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(format!("login-zero-{suffix}"))
    .bind(now - Duration::days(2))
    .bind(now - Duration::days(2))
    .bind(now - Duration::days(2))
    .execute(&pool)
    .await
    .expect("插入过期登录会话失败");
    sqlx::query(
        "INSERT INTO recipient_bindings \
         (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
          context_token, context_token_hash, context_token_captured_at, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', 'enc1:user', ?, 'enc1:context', ?, ?, ?, ?)",
    )
    .bind(recipient_id)
    .bind(account_id)
    .bind(format!("hash-zero-{suffix}"))
    .bind(format!("context-hash-zero-{suffix}"))
    .bind(now - Duration::days(40))
    .bind(now - Duration::days(40))
    .bind(now - Duration::days(40))
    .execute(&pool)
    .await
    .expect("插入 stale 绑定失败");

    let policy = RetentionPolicy {
        sessions_days: 0,
        email_codes_days: 0,
        email_guards_days: 0,
        audit_days: 0,
        push_logs_days: 0,
        push_preview_days: 0,
        delivery_notice_days: 0,
        system_alert_days: 0,
        wechat_pending_days: 0,
        interval_hours: 24,
    };
    let report = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("执行全关清理失败");

    assert_eq!(report.deliveries, 0, "{report:?}");
    assert_eq!(report.delivery_payloads_cleared, 0, "{report:?}");
    assert_eq!(report.delivery_notices, 0, "{report:?}");
    assert_eq!(report.system_alerts, 0, "{report:?}");
    assert_eq!(report.wechat_pending, 0, "{report:?}");
    assert_eq!(report.wechat_login_sessions, 1, "{report:?}");
    assert_eq!(report.stale_context_tokens, 1, "{report:?}");
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM deliveries WHERE request_id = ?",
            &format!("retention-zero-old-delivery-{suffix}")
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM system_alerts WHERE dedupe_key = ?",
            &format!("alert-zero-{suffix}")
        )
        .await,
        1
    );
}

#[tokio::test]
async fn cleanup_clears_markdown_only_delivery_and_reports_all_fields() {
    let _cleanup = CLEANUP_MUTEX.lock().await;
    let _topology = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = (Utc::now().naive_utc() + Duration::days(10000))
        .with_nanosecond(0)
        .expect("未来清理时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let policy = RetentionPolicy::default();

    // 先排空历史用例残留；若仍有可清理行说明隔离假设不成立。
    let _ = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("排空保留测试残留失败");
    let baseline = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("读取清理基线失败");
    assert!(baseline.is_empty(), "基线应为空，实际 {baseline:?}");

    let owner = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("retention-report-{suffix}@example.com"))
    .bind(format!("retention-report-{suffix}"))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入报告测试用户失败")
    .last_insert_id() as i64;
    let account = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', TRUE, ?, ?)",
    )
    .bind(owner)
    .bind(format!("retention-report-account-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入报告测试账号失败")
    .last_insert_id() as i64;
    let mut recipients = Vec::new();
    for index in 0..2 {
        let id = sqlx::query(
            "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
             VALUES (?, ?, TRUE, ?, ?)",
        )
        .bind(owner)
        .bind(format!("retention-report-recipient-{suffix}-{index}"))
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入报告测试接收人失败")
        .last_insert_id() as i64;
        recipients.push(id);
    }

    // sessions：1 条已过期（删除），另留 1 条有效会话。
    for (token, expires_at) in [
        (
            format!("report-session-old-{suffix}"),
            now - Duration::days(40),
        ),
        (
            format!("report-session-live-{suffix}"),
            now + Duration::days(1),
        ),
    ] {
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, expires_at, revoked_at, created_at) \
             VALUES (?, ?, ?, NULL, ?)",
        )
        .bind(&token)
        .bind(owner)
        .bind(expires_at)
        .bind(now - Duration::days(40))
        .execute(&pool)
        .await
        .expect("插入报告测试会话失败");
    }
    sqlx::query(
        "INSERT INTO email_verification_codes \
         (email, purpose, code_hash, expires_at, attempts, created_at) \
         VALUES (?, 'register', 'report-old-code', ?, 0, ?)",
    )
    .bind(format!("retention-report-{suffix}@example.com"))
    .bind(now - Duration::days(10))
    .bind(now - Duration::days(10))
    .execute(&pool)
    .await
    .expect("插入报告测试验证码失败");
    sqlx::query(
        "INSERT INTO email_code_guards (email, purpose, updated_at) VALUES (?, 'register', ?)",
    )
    .bind(format!("retention-report-{suffix}@example.com"))
    .bind(now - Duration::days(10))
    .execute(&pool)
    .await
    .expect("插入报告测试发码守卫失败");
    sqlx::query(
        "INSERT INTO admin_audit_logs (actor_user_id, action, target_id, created_at) \
         VALUES (?, 'test.report', ?, ?)",
    )
    .bind(owner)
    .bind(format!("report-audit-{suffix}"))
    .bind(now - Duration::days(200))
    .execute(&pool)
    .await
    .expect("插入报告测试审计日志失败");

    // 1 条超过明细保留期（删除，且不带正文避免计入正文清空数）。
    let old_delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_markdown, content_len, status, total_targets, created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', 'retention', 'push', NULL, NULL, 0, 'delivered', 0, ?, ?)",
    )
    .bind(owner)
    .bind(format!("report-old-{suffix}"))
    .bind(now - Duration::days(100))
    .bind(now - Duration::days(100))
    .execute(&pool)
    .await
    .expect("插入报告测试旧 delivery 失败")
    .last_insert_id() as i64;
    let old_leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, leg_role, status, target_count, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', 'primary', 'succeeded', 1, ?, ?)",
    )
    .bind(old_delivery_id)
    .bind(owner)
    .bind(now - Duration::days(100))
    .bind(now - Duration::days(100))
    .execute(&pool)
    .await
    .expect("插入报告测试旧 leg 失败")
    .last_insert_id() as i64;
    let old_target_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '报告目标', 'delivered', ?, ?)",
    )
    .bind(old_delivery_id)
    .bind(old_leg_id)
    .bind(format!("report-target-{suffix}"))
    .bind(now - Duration::days(100))
    .bind(now - Duration::days(100))
    .execute(&pool)
    .await
    .expect("插入报告测试旧 target 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, content, original_created_at, \
          expires_at, status, completed_at, created_at, updated_at) \
         VALUES (?, ?, ?, 'enc1:report-pending', ?, ?, 'replayed', ?, ?, ?)",
    )
    .bind(old_delivery_id)
    .bind(old_leg_id)
    .bind(old_target_id)
    .bind(now - Duration::days(20))
    .bind(now + Duration::days(1))
    .bind(now - Duration::days(10))
    .bind(now - Duration::days(20))
    .bind(now - Duration::days(10))
    .execute(&pool)
    .await
    .expect("插入报告测试待补发失败");

    // 仅 Markdown 非空的 delivery：超过正文保留期但仍在明细保留期，只清空正文。
    let markdown_request = format!("report-md-{suffix}");
    let markdown_delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          payload, content_text, content_markdown, content_len, status, total_targets, \
          created_at, updated_at) \
         VALUES (?, ?, 'single', 'github', 'retention', 'push', NULL, NULL, 'only-markdown', 13, \
                 'delivered', 0, ?, ?)",
    )
    .bind(owner)
    .bind(&markdown_request)
    .bind(now - Duration::days(10))
    .bind(now - Duration::days(10))
    .execute(&pool)
    .await
    .expect("插入仅 Markdown delivery 失败")
    .last_insert_id() as i64;

    sqlx::query(
        "INSERT INTO delivery_notices \
         (owner_user_id, notice_type, dedupe_key, status, title, created_at, updated_at) \
         VALUES (?, 'keepalive', ?, 'sent', '报告通知', ?, ?)",
    )
    .bind(owner)
    .bind(format!("report-notice-{suffix}"))
    .bind(now - Duration::days(40))
    .bind(now - Duration::days(40))
    .execute(&pool)
    .await
    .expect("插入报告测试通知失败");
    for (suffix_name, status, resolved_at) in [
        ("resolved", "resolved", Some(now - Duration::days(40))),
        ("firing", "firing", None),
    ] {
        sqlx::query(
            "INSERT INTO system_alerts \
             (severity, alert_type, dedupe_key, status, title, body, first_seen_at, last_seen_at, \
              resolved_at, created_at, updated_at) \
             VALUES ('P1', 'report_test', ?, ?, '报告告警', 'body', ?, ?, ?, ?, ?)",
        )
        .bind(format!("report-alert-{suffix_name}-{suffix}"))
        .bind(status)
        .bind(now - Duration::days(50))
        .bind(now - Duration::days(40))
        .bind(resolved_at)
        .bind(now - Duration::days(50))
        .bind(now - Duration::days(40))
        .execute(&pool)
        .await
        .expect("插入报告测试告警失败");
    }

    for (label, status, expires_at) in [
        ("login-old", "pending", now - Duration::days(2)),
        ("login-live", "pending", now + Duration::days(1)),
    ] {
        sqlx::query(
            "INSERT INTO wechat_login_sessions \
             (owner_user_id, qrcode, status, refresh_count, created_at, updated_at, expires_at) \
             VALUES (?, ?, ?, 0, ?, ?, ?)",
        )
        .bind(owner)
        .bind(format!("report-{label}-{suffix}"))
        .bind(status)
        .bind(now - Duration::days(2))
        .bind(now - Duration::days(2))
        .bind(expires_at)
        .execute(&pool)
        .await
        .expect("插入报告测试登录会话失败");
    }
    for (label, status, expires_at) in [
        ("bind-old", "pending", now - Duration::days(2)),
        ("bind-live", "pending", now + Duration::days(1)),
    ] {
        sqlx::query(
            "INSERT INTO recipient_bind_sessions \
             (code_hash, created_by, recipient_id, delivery_account_id, provider, status, \
              attempts, created_at, updated_at, expires_at) \
             VALUES (?, ?, ?, ?, 'wechat_ilink', ?, 0, ?, ?, ?)",
        )
        .bind(format!("report-{label}-{suffix}"))
        .bind(owner)
        .bind(recipients[0])
        .bind(account)
        .bind(status)
        .bind(now - Duration::days(2))
        .bind(now - Duration::days(2))
        .bind(expires_at)
        .execute(&pool)
        .await
        .expect("插入报告测试绑定会话失败");
    }
    for (index, recipient_id, captured_at) in [
        (0, recipients[0], now - Duration::days(40)),
        (1, recipients[1], now - Duration::days(1)),
    ] {
        sqlx::query(
            "INSERT INTO recipient_bindings \
             (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
              context_token, context_token_hash, context_token_captured_at, created_at, updated_at) \
             VALUES (?, ?, 'wechat_ilink', 'enc1:user', ?, 'enc1:context', ?, ?, ?, ?)",
        )
        .bind(recipient_id)
        .bind(account)
        .bind(format!("report-binding-hash-{suffix}-{index}"))
        .bind(format!("report-context-hash-{suffix}-{index}"))
        .bind(captured_at)
        .bind(captured_at)
        .bind(captured_at)
        .execute(&pool)
        .await
        .expect("插入报告测试绑定失败");
    }

    let report = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("执行完整报告清理失败");
    assert_eq!(
        report,
        retention::RetentionReport {
            sessions: 1,
            email_codes: 1,
            email_guards: 1,
            audit_logs: 1,
            deliveries: 1,
            delivery_payloads_cleared: 1,
            delivery_notices: 1,
            system_alerts: 1,
            wechat_pending: 1,
            wechat_login_sessions: 1,
            recipient_bind_sessions: 1,
            stale_context_tokens: 1,
        }
    );
    assert_eq!(report.total(), 12);

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM deliveries WHERE request_id = ?",
            &format!("report-old-{suffix}")
        )
        .await,
        0
    );
    let markdown_row: (Option<serde_json::Value>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT payload, content_text, content_markdown FROM deliveries WHERE id = ?",
    )
    .bind(markdown_delivery_id)
    .fetch_one(&pool)
    .await
    .expect("读取仅 Markdown delivery 失败");
    assert_eq!(
        markdown_row,
        (None, None, None),
        "仅 Markdown 非空的 delivery 也必须清空 content_markdown"
    );
    let markdown_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries WHERE id = ?")
            .bind(markdown_delivery_id)
            .fetch_one(&pool)
            .await
            .expect("统计仅 Markdown delivery 行数失败");
    assert_eq!(markdown_count, 1, "仅清理正文时必须保留 delivery 明细行");
}

#[tokio::test]
async fn cleanup_processes_batches_over_thousand_and_converges() {
    let _cleanup = CLEANUP_MUTEX.lock().await;
    let _topology = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = (Utc::now().naive_utc() + Duration::days(12000))
        .with_nanosecond(0)
        .expect("批次清理时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let policy = RetentionPolicy::default();
    let _ = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("排空批次测试残留失败");
    let baseline = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("读取批次清理基线失败");
    assert!(baseline.is_empty(), "批次基线应为空：{baseline:?}");

    let owner = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("retention-batch-{suffix}@example.com"))
    .bind(format!("retention-batch-{suffix}"))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入批次测试用户失败")
    .last_insert_id() as i64;
    let account = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', TRUE, ?, ?)",
    )
    .bind(owner)
    .bind(format!("retention-batch-account-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入批次测试账号失败")
    .last_insert_id() as i64;
    let session_recipient = sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?)",
    )
    .bind(owner)
    .bind(format!("retention-batch-session-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入批次测试会话接收人失败")
    .last_insert_id() as i64;
    let stale_prefix = format!("retention-batch-stale-{suffix}-");
    let stale_created = now - Duration::days(40);

    const ROWS: usize = retention::BATCH_SIZE as usize + 1;
    const CHUNK: usize = 200;

    // 1001 条过期登录会话。
    for chunk_start in (0..ROWS).step_by(CHUNK) {
        let chunk_end = (chunk_start + CHUNK).min(ROWS);
        let mut builder = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO wechat_login_sessions \
             (owner_user_id, qrcode, status, refresh_count, created_at, updated_at, expires_at) VALUES ",
        );
        let mut rows = builder.separated(", ");
        for index in chunk_start..chunk_end {
            rows.push("(");
            rows.push_bind_unseparated(owner);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(format!("batch-login-{suffix}-{index}"));
            rows.push_unseparated(", 'pending', 0, ");
            rows.push_bind_unseparated(now - Duration::days(2));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(now - Duration::days(2));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(now - Duration::days(2));
            rows.push_unseparated(")");
        }
        builder
            .build()
            .execute(&pool)
            .await
            .expect("批量插入登录会话失败");
    }
    // 1001 条过期绑定会话。
    for chunk_start in (0..ROWS).step_by(CHUNK) {
        let chunk_end = (chunk_start + CHUNK).min(ROWS);
        let mut builder = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO recipient_bind_sessions \
             (code_hash, created_by, recipient_id, delivery_account_id, provider, status, \
              attempts, created_at, updated_at, expires_at) VALUES ",
        );
        let mut rows = builder.separated(", ");
        for index in chunk_start..chunk_end {
            rows.push("(");
            rows.push_bind_unseparated(format!("batch-bind-{suffix}-{index}"));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(owner);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(session_recipient);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(account);
            rows.push_unseparated(", 'wechat_ilink', 'pending', 0, ");
            rows.push_bind_unseparated(now - Duration::days(2));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(now - Duration::days(2));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(now - Duration::days(2));
            rows.push_unseparated(")");
        }
        builder
            .build()
            .execute(&pool)
            .await
            .expect("批量插入绑定会话失败");
    }
    // 1001 个接收人与 1001 条 stale context token 绑定。
    for chunk_start in (0..ROWS).step_by(CHUNK) {
        let chunk_end = (chunk_start + CHUNK).min(ROWS);
        let mut builder = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) VALUES ",
        );
        let mut rows = builder.separated(", ");
        for index in chunk_start..chunk_end {
            rows.push("(");
            rows.push_bind_unseparated(owner);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(format!("{stale_prefix}{index}"));
            rows.push_unseparated(", TRUE, ");
            rows.push_bind_unseparated(stale_created);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(stale_created);
            rows.push_unseparated(")");
        }
        builder
            .build()
            .execute(&pool)
            .await
            .expect("批量插入 stale 测试接收人失败");
    }
    let stale_recipient_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM recipients WHERE owner_user_id = ? AND name LIKE ? ORDER BY id",
    )
    .bind(owner)
    .bind(format!("{stale_prefix}%"))
    .fetch_all(&pool)
    .await
    .expect("查询 stale 测试接收人失败");
    assert_eq!(stale_recipient_ids.len(), ROWS);
    for (chunk_index, chunk) in stale_recipient_ids.chunks(CHUNK).enumerate() {
        let mut builder = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO recipient_bindings \
             (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
              context_token, context_token_hash, context_token_captured_at, created_at, updated_at) \
             VALUES ",
        );
        let mut rows = builder.separated(", ");
        for (offset, recipient_id) in chunk.iter().enumerate() {
            let index = chunk_index * CHUNK + offset;
            rows.push("(");
            rows.push_bind_unseparated(*recipient_id);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(account);
            rows.push_unseparated(", 'wechat_ilink', ");
            rows.push_bind_unseparated(format!("enc1:batch-user-{index}"));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(format!("batch-platform-{suffix}-{index}"));
            rows.push_unseparated(", 'enc1:batch-context', ");
            rows.push_bind_unseparated(format!("batch-context-{suffix}-{index}"));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(stale_created);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(stale_created);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(stale_created);
            rows.push_unseparated(")");
        }
        builder
            .build()
            .execute(&pool)
            .await
            .expect("批量插入 stale 测试绑定失败");
    }
    // 1001 条保留期内但超过正文保留期的 delivery，全部只清空正文。
    for chunk_start in (0..ROWS).step_by(CHUNK) {
        let chunk_end = (chunk_start + CHUNK).min(ROWS);
        let mut builder = sqlx::QueryBuilder::<sqlx::MySql>::new(
            "INSERT INTO deliveries \
             (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, payload, \
              content_text, content_markdown, content_len, status, total_targets, created_at, updated_at) \
             VALUES ",
        );
        let mut rows = builder.separated(", ");
        for index in chunk_start..chunk_end {
            rows.push("(");
            rows.push_bind_unseparated(owner);
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(format!("batch-d-{suffix}-{index}"));
            rows.push_unseparated(", 'single', 'github', 'retention', 'push', ");
            rows.push_bind_unseparated(serde_json::json!({"batch": index}));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(format!("batch-text-{index}"));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(format!("batch-md-{index}"));
            rows.push_unseparated(", 10, 'delivered', 0, ");
            rows.push_bind_unseparated(now - Duration::days(10));
            rows.push_unseparated(", ");
            rows.push_bind_unseparated(now - Duration::days(10));
            rows.push_unseparated(")");
        }
        builder
            .build()
            .execute(&pool)
            .await
            .expect("批量插入 delivery 失败");
    }

    let report = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("执行批次保留清理失败");
    assert_eq!(
        report,
        retention::RetentionReport {
            delivery_payloads_cleared: 1001,
            wechat_login_sessions: 1001,
            recipient_bind_sessions: 1001,
            stale_context_tokens: 1001,
            ..Default::default()
        },
        "跨批次清理结果不符"
    );
    assert_eq!(report.total(), 4004);
    let remaining_sessions: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_login_sessions WHERE qrcode LIKE ?",
    )
    .bind(format!("batch-login-{suffix}-%"))
    .fetch_one(&pool)
    .await
    .expect("统计剩余登录会话失败");
    assert_eq!(remaining_sessions, 0);
    let remaining_bind_sessions: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions WHERE code_hash LIKE ?",
    )
    .bind(format!("batch-bind-{suffix}-%"))
    .fetch_one(&pool)
    .await
    .expect("统计剩余绑定会话失败");
    assert_eq!(remaining_bind_sessions, 0);
    let remaining_stale: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings \
         WHERE platform_user_hash LIKE ? AND context_token IS NULL \
           AND context_token_hash IS NULL AND context_token_captured_at IS NULL \
           AND context_token_stale_at IS NOT NULL",
    )
    .bind(format!("batch-platform-{suffix}-%"))
    .fetch_one(&pool)
    .await
    .expect("统计剩余 stale 绑定失败");
    assert_eq!(remaining_stale, 1001);
    let remaining_markdown: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries \
         WHERE request_id LIKE ? AND payload IS NULL AND content_text IS NULL \
           AND content_markdown IS NULL",
    )
    .bind(format!("batch-d-{suffix}-%"))
    .fetch_one(&pool)
    .await
    .expect("统计正文已清空 delivery 失败");
    assert_eq!(remaining_markdown, 1001);

    let second = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("重复执行批次清理失败");
    assert!(second.is_empty(), "跨批次清理后二跑应全部归零：{second:?}");
}

#[tokio::test]
async fn stale_context_token_cleanup_respects_coalesce_boundary() {
    let _cleanup = CLEANUP_MUTEX.lock().await;
    let _topology = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = (Utc::now().naive_utc() + Duration::days(14000))
        .with_nanosecond(0)
        .expect("边界清理时间应可截断到秒");
    let cutoff = now - Duration::days(retention::STALE_CONTEXT_TOKEN_RETENTION_DAYS);
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let drain_policy = RetentionPolicy::default();
    let _ = retention::cleanup_once(&pool, &drain_policy, now)
        .await
        .expect("排空边界测试残留失败");
    let policy = RetentionPolicy {
        sessions_days: 0,
        email_codes_days: 0,
        email_guards_days: 0,
        audit_days: 0,
        push_logs_days: 0,
        push_preview_days: 0,
        delivery_notice_days: 0,
        system_alert_days: 0,
        wechat_pending_days: 0,
        interval_hours: 24,
    };
    let baseline = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("读取边界测试基线失败");
    assert!(baseline.is_empty(), "边界基线应为空：{baseline:?}");

    let owner = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("retention-boundary-{suffix}@example.com"))
    .bind(format!("retention-boundary-{suffix}"))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入边界测试用户失败")
    .last_insert_id() as i64;
    let account = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', TRUE, ?, ?)",
    )
    .bind(owner)
    .bind(format!("retention-boundary-account-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入边界测试账号失败")
    .last_insert_id() as i64;

    let rows = [
        ("exact-captured", Some(cutoff), cutoff, false),
        (
            "past-captured",
            Some(cutoff - Duration::seconds(1)),
            cutoff,
            true,
        ),
        ("exact-updated", None, cutoff, false),
        ("past-updated", None, cutoff - Duration::seconds(1), true),
        (
            "captured-newer-than-updated",
            Some(now),
            cutoff - Duration::days(2),
            false,
        ),
        (
            "preserve-stale-at",
            Some(cutoff - Duration::seconds(1)),
            now,
            true,
        ),
    ];
    let preserved_stale_at = now - Duration::days(5);
    for (index, (label, captured_at, updated_at, _)) in rows.iter().enumerate() {
        let recipient = sqlx::query(
            "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
             VALUES (?, ?, TRUE, ?, ?)",
        )
        .bind(owner)
        .bind(format!("boundary-{label}-{suffix}"))
        .bind(*updated_at)
        .bind(*updated_at)
        .execute(&pool)
        .await
        .expect("插入边界测试接收人失败")
        .last_insert_id() as i64;
        let stale_at = (*label == "preserve-stale-at").then_some(preserved_stale_at);
        sqlx::query(
            "INSERT INTO recipient_bindings \
             (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
              context_token, context_token_hash, context_token_captured_at, context_token_stale_at, \
              created_at, updated_at) \
             VALUES (?, ?, 'wechat_ilink', ?, ?, 'enc1:boundary-context', ?, ?, ?, ?, ?)",
        )
        .bind(recipient)
        .bind(account)
        .bind(format!("enc1:boundary-user-{index}"))
        .bind(format!("boundary-platform-{suffix}-{index}"))
        .bind(format!("boundary-context-{suffix}-{index}"))
        .bind(*captured_at)
        .bind(stale_at)
        .bind(*updated_at)
        .bind(*updated_at)
        .execute(&pool)
        .await
        .expect("插入边界测试绑定失败");
    }

    let report = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("执行 stale token 边界清理失败");
    assert_eq!(report.stale_context_tokens, 3, "{report:?}");
    assert_eq!(report.total(), 3, "{report:?}");

    for (index, (label, _, _, should_clear)) in rows.iter().enumerate() {
        let row: (
            Option<String>,
            Option<String>,
            Option<NaiveDateTime>,
            Option<NaiveDateTime>,
        ) = sqlx::query_as(
            "SELECT context_token, context_token_hash, context_token_captured_at, \
                    context_token_stale_at FROM recipient_bindings \
             WHERE platform_user_hash = ?",
        )
        .bind(format!("boundary-platform-{suffix}-{index}"))
        .fetch_one(&pool)
        .await
        .expect("读取边界测试绑定失败");
        if *should_clear {
            assert_eq!(row.0, None, "{label} token 必须清空");
            assert_eq!(row.1, None, "{label} hash 必须清空");
            assert_eq!(row.2, None, "{label} captured_at 必须清空");
            if *label == "preserve-stale-at" {
                assert_eq!(
                    row.3,
                    Some(preserved_stale_at),
                    "既有 stale_at 不得被清理时间覆盖"
                );
            } else {
                assert_eq!(row.3, Some(now), "{label} 未标记 stale 时应写入清理时间");
            }
        } else {
            assert!(row.0.is_some(), "{label} 命中边界时不得清理");
            assert!(row.1.is_some(), "{label}");
            assert_eq!(row.3, None, "{label} 不应写入 stale_at");
            if *label == "captured-newer-than-updated" {
                assert_eq!(row.2, Some(now), "{label} 应按 captured_at 判断");
            }
        }
    }
}

#[tokio::test]
async fn retention_run_logs_complete_report_fields() {
    let _cleanup = CLEANUP_MUTEX.lock().await;
    let _topology = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("retention-runlog-{suffix}@example.com"))
    .bind(format!("retention-runlog-{suffix}"))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入日志测试用户失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, expires_at, revoked_at, created_at) \
         VALUES (?, ?, ?, NULL, ?)",
    )
    .bind(format!("runlog-session-{suffix}"))
    .bind(owner)
    .bind(now - Duration::days(40))
    .bind(now - Duration::days(40))
    .execute(&pool)
    .await
    .expect("插入日志测试过期会话失败");

    let runtime = Arc::new(std::sync::RwLock::new(RuntimeSettings::new(None)));
    let (logs, _capture) = capture_logs();
    let timeout = tokio::time::timeout(
        StdDuration::from_millis(500),
        retention::run(pool.clone(), runtime),
    )
    .await;
    assert!(timeout.is_err(), "retention::run 应持续循环而非自行返回");
    let text = logs.text();
    assert!(
        text.contains("已清理过期数据"),
        "未捕获到清理报告日志：{text}"
    );
    let keys = [
        "sessions",
        "email_codes",
        "email_guards",
        "audit_logs",
        "deliveries",
        "delivery_payloads_cleared",
        "delivery_notices",
        "system_alerts",
        "wechat_pending",
        "wechat_login_sessions",
        "recipient_bind_sessions",
        "stale_context_tokens",
    ];
    let mut sum = 0_u64;
    for key in keys {
        sum += parse_log_field(&text, key);
    }
    assert!(parse_log_field(&text, "sessions") >= 1, "{text}");
    assert_eq!(
        parse_log_field(&text, "total"),
        sum,
        "total 字段必须等于全部报告字段之和：{text}"
    );
}

#[tokio::test]
async fn retention_run_reads_shared_runtime_policy_immediately() {
    let _cleanup = CLEANUP_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("retention-runtime-{suffix}@example.com"))
    .bind(format!("retention-runtime-{suffix}"))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入测试用户失败")
    .last_insert_id() as i64;
    let token_hash = format!("runtime-policy-{suffix}");
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, expires_at, revoked_at, created_at) \
         VALUES (?, ?, ?, NULL, ?)",
    )
    .bind(&token_hash)
    .bind(owner)
    .bind(now - Duration::days(2))
    .bind(now - Duration::days(3))
    .execute(&pool)
    .await
    .expect("插入过期会话失败");

    let mut settings = RuntimeSettings::new(None);
    let changes = serde_json::json!({
        "retention_sessions_days": 1,
        "retention_interval_hours": 24,
    });
    let values = settings
        .validate(changes.as_object().expect("设置必须是对象"))
        .expect("保留策略设置必须合法");
    settings.apply(&values);
    let runtime = Arc::new(std::sync::RwLock::new(settings));

    // 间隔为 24 小时，首轮清理必须立即执行并采用共享运行期策略中的 1 天窗口。
    let handle = tokio::spawn(retention::run(pool.clone(), runtime));
    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(5);
    loop {
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE token_hash = ?")
                .bind(&token_hash)
                .fetch_one(&pool)
                .await
                .expect("查询清理结果失败");
        if remaining == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "retention::run 首轮未按运行期策略清理过期会话"
        );
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    }
    handle.abort();
}

/// 队列表由 apalis 管理，集成测试需要先建表再验证 worker 租约回收。
///
/// `cargo test` 默认并行执行用例；apalis 迁移不能并发跑，否则会在
/// `_sqlx_migrations` 主键上冲突，因此整个测试进程只初始化一次。
static QUEUE_SETUP: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
static TOPOLOGY_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn queue_pool() -> MySqlPool {
    let pool = test_pool().await;
    QUEUE_SETUP
        .get_or_init(|| async {
            apalis_mysql::MySqlStorage::<()>::setup(&pool)
                .await
                .expect("初始化 apalis 队列表失败");
        })
        .await;
    seed_queue_account(&pool).await;
    pool
}

/// 队列按投递账号查分片身份，为拓扑测试准备一个固定 QQ 账号。
async fn seed_queue_account(pool: &MySqlPool) {
    let now = Utc::now().naive_utc();
    sqlx::query(
        "INSERT INTO users (id, email, name, password_hash, role, status, created_at) \
         VALUES (1, 'queue-owner@example.com', 'queue-owner', NULL, 'user', 'active', ?) \
         ON DUPLICATE KEY UPDATE id = id",
    )
    .bind(now)
    .execute(pool)
    .await
    .expect("插入队列测试用户失败");
    sqlx::query(
        "INSERT INTO delivery_accounts (id, owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (1, 1, 'queue-test', 'qq', TRUE, ?, ?) \
         ON DUPLICATE KEY UPDATE id = id",
    )
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入队列测试投递账号失败");
    sqlx::query(
        "INSERT INTO qq_accounts (delivery_account_id, qq_appid, qq_app_secret, qq_host, created_at, updated_at) \
         VALUES (1, 'queue-app', 'cipher', 'https://api.bot.qq.com', ?, ?) \
         ON DUPLICATE KEY UPDATE delivery_account_id = delivery_account_id",
    )
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入队列测试 QQ 配置失败");
}

async fn recovery_state(pool: &MySqlPool) -> Arc<AppState> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = Config {
        mysql_url: database_url(),
        app_secret_key: None,
        bootstrap_owner_email: String::new(),
        bootstrap_owner_password: String::new(),
        qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
        db_pool_size: 5,
        db_max_overflow: 5,
        db_pool_timeout: 10,
        app_mode: Default::default(),
        worker_shards: 1,
        worker_shard_indices: vec![0],
        static_dir: PathBuf::from("./web/out"),
        http_port: 3000,
        worker_health_addr: None,
        actix_workers: 1,
    };
    let http = reqwest::Client::builder()
        .timeout(StdDuration::from_secs(10))
        .build()
        .expect("构造 HTTP 客户端失败");
    let queue = Arc::new(
        PushQueue::connect(pool.clone(), 1)
            .await
            .expect("连接补派测试队列失败"),
    );
    Arc::new(AppState::new(
        pool.clone(),
        Arc::new(config),
        RuntimeSettings::new(None),
        http,
        Some(queue),
    ))
}

/// 插入一个心跳与启动标记都已过期的 worker 注册行。
async fn insert_expired_worker(pool: &MySqlPool, worker: &str) {
    sqlx::query(
        "INSERT INTO workers (id, worker_type, storage_name, layers, last_seen, started_at) \
         VALUES (?, 'test', 'test', '', NOW() - INTERVAL 10 MINUTE, NOW() - INTERVAL 10 MINUTE)",
    )
    .bind(worker)
    .execute(pool)
    .await
    .expect("插入 worker 注册行失败");
}

/// 插入心跳有效、启动标记过期的 worker 注册行。
async fn insert_live_lease_worker(pool: &MySqlPool, worker: &str) {
    sqlx::query(
        "INSERT INTO workers (id, worker_type, storage_name, layers, last_seen, started_at) \
         VALUES (?, 'test', 'test', '', NOW(), NOW() - INTERVAL 10 MINUTE)",
    )
    .bind(worker)
    .execute(pool)
    .await
    .expect("插入 worker 注册行失败");
}

async fn remove_worker(pool: &MySqlPool, worker: &str) {
    sqlx::query("DELETE FROM workers WHERE id = ?")
        .bind(worker)
        .execute(pool)
        .await
        .expect("清理 worker 注册行失败");
}

async fn set_push_topology(pool: &MySqlPool, shards: u32) {
    sqlx::query("UPDATE push_topology SET shards = ? WHERE id = 1")
        .bind(shards)
        .execute(pool)
        .await
        .expect("设置推送分片拓扑失败");
}

async fn insert_push_job(pool: &MySqlPool, id: &str, job_type: &str, status: &str) {
    sqlx::query(
        "INSERT INTO jobs \
         (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
         VALUES (X'7B7D', ?, ?, ?, 0, 1, NOW(), ?)",
    )
    .bind(id)
    .bind(job_type)
    .bind(status)
    .bind(id)
    .execute(pool)
    .await
    .expect("插入推送任务失败");
}

async fn remove_push_job(pool: &MySqlPool, id: &str) {
    sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await
        .expect("清理推送任务失败");
}

async fn count_push_job(pool: &MySqlPool, id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("统计推送任务失败")
}

fn topology_push_job() -> DeliveryLegJob {
    DeliveryLegJob::new(
        1,
        1,
        Provider::Qq,
        1,
        1,
        vec![1],
        RenderedLegContent {
            msg_type: 0,
            content: "拓扑 fencing".to_string(),
            markdown: None,
        },
        Utc::now().timestamp(),
    )
    .expect("拓扑任务必须有效")
}

#[tokio::test]
async fn worker_maintenance_cleans_guards_expired_and_terminal_rows() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let now = Utc::now().naive_utc();

    let expired_guard = format!("msg-expired-guard-{}", &suffix[..16]);
    let live_guard = format!("msg-live-guard-{}", &suffix[..16]);
    sqlx::query(
        "INSERT INTO sent_guards (guard_key, expires_at, created_at) VALUES \
         (?, ?, ?), (?, ?, ?)",
    )
    .bind(&expired_guard)
    .bind(now - Duration::minutes(1))
    .bind(now - Duration::minutes(10))
    .bind(&live_guard)
    .bind(now + Duration::minutes(10))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入发送 guard 失败");
    let removed = SentGuard::new(pool.clone())
        .cleanup_expired()
        .await
        .expect("清理过期发送 guard 失败");
    assert!(removed >= 1);
    let expired_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM sent_guards WHERE guard_key = ?")
            .bind(&expired_guard)
            .fetch_one(&pool)
            .await
            .expect("统计过期 guard 失败");
    let live_count: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM sent_guards WHERE guard_key = ?")
            .bind(&live_guard)
            .fetch_one(&pool)
            .await
            .expect("统计有效 guard 失败");
    assert_eq!(expired_count, 0);
    assert_eq!(live_count, 1);

    let expired_id = format!("msg-expired-{}", &suffix[..18]);
    let active_id = format!("msg-active-{}", &suffix[..19]);
    let done_id = format!("msg-done-{}", &suffix[..20]);
    let killed_id = format!("msg-killed-{}", &suffix[..18]);
    let failed_id = format!("msg-failed-{}", &suffix[..18]);
    for (id, status, attempts, stale) in [
        (expired_id.as_str(), "Pending", 0, true),
        (active_id.as_str(), "Pending", 0, false),
        (done_id.as_str(), "Done", 1, false),
        (killed_id.as_str(), "Killed", 1, false),
        (failed_id.as_str(), "Failed", 1, false),
    ] {
        let run_at = if stale { now - Duration::hours(1) } else { now };
        sqlx::query(
            "INSERT INTO jobs \
             (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
             VALUES (X'7B7D', ?, 'push', ?, ?, 1, ?, ?)",
        )
        .bind(id)
        .bind(status)
        .bind(attempts)
        .bind(run_at)
        .bind(id)
        .execute(&pool)
        .await
        .expect("插入维护测试任务失败");
    }

    let purged = queue::purge_expired_pending(&pool, 1)
        .await
        .expect("清理过期排队任务失败");
    assert!(purged >= 1);
    assert_eq!(count_push_job(&pool, &expired_id).await, 0);
    assert_eq!(count_push_job(&pool, &active_id).await, 1);

    let vacuumed = queue::vacuum_finished(&pool, 1)
        .await
        .expect("清理终态任务失败");
    assert!(vacuumed >= 3);
    assert_eq!(count_push_job(&pool, &done_id).await, 0);
    assert_eq!(count_push_job(&pool, &killed_id).await, 0);
    assert_eq!(count_push_job(&pool, &failed_id).await, 0);
    assert_eq!(count_push_job(&pool, &active_id).await, 1);

    sqlx::query("DELETE FROM sent_guards WHERE guard_key = ?")
        .bind(&live_guard)
        .execute(&pool)
        .await
        .expect("清理测试 guard 失败");
    remove_push_job(&pool, &active_id).await;
}

#[tokio::test]
async fn legacy_active_job_detection_covers_field_and_status_variants() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let prefix = format!("lv-{}", &suffix[..8]);
    let cases = [
        // 旧 PushJob 缺失 delivery_id/job_version，且处于活跃状态，必须计数。
        (
            "missing-fields-pending",
            "push",
            "Pending",
            serde_json::json!({"target_ids": [1]}),
            true,
        ),
        (
            "old-version-running",
            "push-2-0",
            "Running",
            serde_json::json!({"delivery_id": 1, "job_version": 2}),
            true,
        ),
        (
            "zero-version-queued",
            "push",
            "Queued",
            serde_json::json!({"delivery_id": 1, "job_version": 0}),
            true,
        ),
        (
            "missing-version-queued",
            "push",
            "Queued",
            serde_json::json!({"delivery_id": 1}),
            true,
        ),
        // 终态旧任务不阻塞新 worker。
        (
            "old-done",
            "push",
            "Done",
            serde_json::json!({"target_ids": [1]}),
            false,
        ),
        (
            "old-killed",
            "push",
            "Killed",
            serde_json::json!({"target_ids": [1]}),
            false,
        ),
        (
            "old-failed",
            "push",
            "Failed",
            serde_json::json!({"target_ids": [1]}),
            false,
        ),
        // 非推送队列即使格式相同也不影响推送队列启动。
        (
            "non-push-active",
            "email",
            "Pending",
            serde_json::json!({"target_ids": [1]}),
            false,
        ),
        // 当前版本推送任务必须允许存在。
        (
            "current-active",
            "push",
            "Pending",
            serde_json::json!({"delivery_id": 1, "job_version": 1}),
            false,
        ),
    ];
    let mut ids = Vec::new();
    for (name, job_type, status, payload, _) in &cases {
        let id = format!("{prefix}-{name}");
        let job = serde_json::to_vec(payload).expect("序列化任务失败");
        sqlx::query(
            "INSERT INTO jobs \
             (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
             VALUES (?, ?, ?, ?, 0, 1, NOW(), ?)",
        )
        .bind(job)
        .bind(&id)
        .bind(job_type)
        .bind(status)
        .bind(&id)
        .execute(&pool)
        .await
        .expect("插入变体任务失败");
        ids.push(id);
    }

    // 先只保留非阻塞变体，确认终态、非推送队列与当前版本均不会误报。
    let active_legacy: Vec<&str> = cases
        .iter()
        .filter(|(_, _, _, _, legacy)| *legacy)
        .map(|(name, _, _, _, _)| *name)
        .collect();
    // 删除待计数的活跃旧任务，验证其余行通过校验。
    for name in &active_legacy {
        sqlx::query("DELETE FROM jobs WHERE id = ?")
            .bind(format!("{prefix}-{name}"))
            .execute(&pool)
            .await
            .expect("清理待计数任务失败");
    }
    queue::ensure_no_legacy_active_jobs(&pool)
        .await
        .expect("仅终态/非推送/当前版本任务时不应拒绝启动");

    for name in &active_legacy {
        let id = format!("{prefix}-{name}");
        let (_, job_type, status, payload, _) = cases
            .iter()
            .find(|(case_name, _, _, _, _)| case_name == name)
            .expect("缺少用例定义");
        let job = serde_json::to_vec(payload).expect("序列化任务失败");
        sqlx::query(
            "INSERT INTO jobs \
             (job, id, job_type, status, attempts, max_attempts, run_at, idempotency_key) \
             VALUES (?, ?, ?, ?, 0, 1, NOW(), ?)",
        )
        .bind(job)
        .bind(&id)
        .bind(job_type)
        .bind(status)
        .bind(&id)
        .execute(&pool)
        .await
        .expect("重新插入活跃旧任务失败");
    }
    let err = queue::ensure_no_legacy_active_jobs(&pool)
        .await
        .expect_err("活跃旧版任务必须阻止新 worker 启动");
    assert_eq!(
        err,
        QueueError::LegacyJobs(active_legacy.len() as i64),
        "字段变体或状态变体被漏判：{err:?}"
    );

    for id in &ids {
        sqlx::query("DELETE FROM jobs WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .expect("清理变体任务失败");
    }
}

#[tokio::test]
async fn worker_redispatch_recovers_ready_leg_once() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    set_push_topology(&pool, 1).await;
    let state = recovery_state(&pool).await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let now = Utc::now().naive_utc();
    let request_id = format!("msg-recovery-{}", &suffix[..18]);

    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, channel_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_text, content_len, status, total_targets, created_at, updated_at) \
         VALUES (1, NULL, ?, 'single', 'github', '消息恢复', 'ping', '补派消息', 4, \
                 'pending', 1, ?, ?)",
    )
    .bind(&request_id)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入补派 delivery 失败")
    .last_insert_id() as i64;
    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, created_at, updated_at) \
         VALUES (?, 1, 'qq', 1, 'primary', 'failed', 'ready', 1, ?, ?)",
    )
    .bind(delivery_id)
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入补派 leg 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
          created_at, updated_at) \
         VALUES (?, ?, 'recipient', ?, '补派接收人', 'pending', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(format!("msg-target-{}", &suffix[..16]))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入补派 target 失败");

    let key = leg_dedupe_key(delivery_id, leg_id);
    let first = queue_ops::redispatch_ready_legs(&state, 200)
        .await
        .expect("首次补派失败");
    assert!(first.dispatched >= 1);
    let job_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs \
         WHERE job_type = 'push' AND idempotency_key = ?",
    )
    .bind(&key)
    .fetch_one(&pool)
    .await
    .expect("统计补派任务失败");
    assert_eq!(job_count, 1);
    let dispatch_state: String =
        sqlx::query_scalar("SELECT dispatch_state FROM delivery_legs WHERE id = ?")
            .bind(leg_id)
            .fetch_one(&pool)
            .await
            .expect("查询补派状态失败");
    assert_eq!(dispatch_state, "queued");

    sqlx::query("UPDATE delivery_legs SET dispatch_state = 'ready' WHERE id = ?")
        .bind(leg_id)
        .execute(&pool)
        .await
        .expect("重置补派状态失败");
    let again = queue_ops::redispatch_ready_legs(&state, 200)
        .await
        .expect("重复补派失败");
    assert!(again.dispatched >= 1);
    let job_count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs \
         WHERE job_type = 'push' AND idempotency_key = ?",
    )
    .bind(&key)
    .fetch_one(&pool)
    .await
    .expect("统计重复补派任务失败");
    assert_eq!(job_count, 1, "稳定幂等键必须阻止第二次入队");

    sqlx::query("DELETE FROM jobs WHERE job_type = 'push' AND idempotency_key = ?")
        .bind(&key)
        .execute(&pool)
        .await
        .expect("清理补派任务失败");
    sqlx::query("DELETE FROM deliveries WHERE id = ?")
        .bind(delivery_id)
        .execute(&pool)
        .await
        .expect("清理补派 delivery 失败");
}

/// 分片拓扑是单行状态，相关用例串行执行并自行复位。
#[tokio::test]
async fn push_topology_change_rejects_live_worker_and_active_jobs() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    set_push_topology(&pool, 1).await;

    let worker = "push-worker";
    insert_live_lease_worker(&pool, worker).await;
    let err = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect_err("活跃 worker 存在时不应切换分片拓扑");
    assert!(
        matches!(&err, PushTopologyError::StaleWorker { worker: name, .. } if name == worker),
        "期望 StaleWorker，实际 {err:?}"
    );
    remove_worker(&pool, worker).await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let job_id = format!("it-topo-{}", &suffix[..20]);
    insert_push_job(&pool, &job_id, "push", "Pending").await;
    let err = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect_err("未终结任务存在时不应切换分片拓扑");
    assert!(
        matches!(&err, PushTopologyError::StaleJobs { active_jobs: 1 }),
        "期望 StaleJobs(1)，实际 {err:?}"
    );

    remove_push_job(&pool, &job_id).await;
    set_push_topology(&pool, 1).await;
}

/// 历史分片清理只能删除终态任务；活跃任务必须在排空后才能切换拓扑。
#[tokio::test]
async fn push_topology_change_allows_drained_queue_and_keeps_active_jobs() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    set_push_topology(&pool, 1).await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let active_id = format!("it-active-{}", &suffix[..20]);
    let finished_id = format!("it-done-{}", &suffix[..24]);
    insert_push_job(&pool, &active_id, "push", "Queued").await;
    insert_push_job(&pool, &finished_id, "push", "Done").await;

    let removed = queue::purge_stale_shard_jobs(&pool, 4)
        .await
        .expect("清理历史分片终态任务失败");
    assert_eq!(removed, 1, "只应清理 Done 任务");
    assert_eq!(
        count_push_job(&pool, &active_id).await,
        1,
        "Queued 任务不能被删除"
    );
    assert_eq!(
        count_push_job(&pool, &finished_id).await,
        0,
        "Done 任务应被清理"
    );

    let err = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect_err("Queued 任务存在时不应切换分片拓扑");
    assert!(
        matches!(&err, PushTopologyError::StaleJobs { active_jobs: 1 }),
        "期望 StaleJobs(1)，实际 {err:?}"
    );

    remove_push_job(&pool, &active_id).await;
    let changed = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect("排空后应允许切换分片拓扑");
    assert_eq!(changed.shards, 4, "首次切换应更新分片数");
    let changed_again = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect("相同拓扑应允许启动");
    assert_eq!(
        changed_again.generation, changed.generation,
        "相同拓扑不应递增 generation"
    );

    set_push_topology(&pool, 1).await;
}

/// 相同分片数也必须拒绝旧队列名下的活跃任务与旧 worker 租约。
#[tokio::test]
async fn push_topology_same_shards_rejects_stale_queue_and_worker() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    set_push_topology(&pool, 4).await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let stale_job_id = format!("it-stale-{}", &suffix[..20]);
    insert_push_job(&pool, &stale_job_id, "push-8-0", "Pending").await;
    let err = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect_err("相同分片数下旧队列活跃任务仍应拒绝激活");
    assert!(
        matches!(&err, PushTopologyError::StaleJobs { active_jobs: 1 }),
        "期望 StaleJobs(1)，实际 {err:?}"
    );
    remove_push_job(&pool, &stale_job_id).await;

    let stale_worker = "push-worker-8-0";
    insert_live_lease_worker(&pool, stale_worker).await;
    let err = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect_err("相同分片数下旧 worker 活跃租约仍应拒绝激活");
    assert!(
        matches!(&err, PushTopologyError::StaleWorker { worker, .. } if worker == stale_worker),
        "期望 StaleWorker，实际 {err:?}"
    );
    remove_worker(&pool, stale_worker).await;

    let current_id = format!("it-cur-{}", &suffix[..20]);
    insert_push_job(&pool, &current_id, "push-4-0", "Pending").await;
    let topology = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect("当前队列的正常积压不应被误判为异常");
    assert_eq!(topology.shards, 4);
    remove_push_job(&pool, &current_id).await;

    set_push_topology(&pool, 1).await;
}

/// 不同分片数并发激活时，当前队列的正常积压会阻止另一个拓扑切换。
#[tokio::test]
async fn push_topology_concurrent_change_keeps_only_one_topology() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    set_push_topology(&pool, 1).await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let current_id = format!("it-race-{}", &suffix[..20]);
    insert_push_job(&pool, &current_id, "push", "Pending").await;
    let (same, different) = tokio::join!(
        queue::activate_push_topology(&pool, 1, 30),
        queue::activate_push_topology(&pool, 4, 30),
    );
    let same = same.expect("当前拓扑应允许激活");
    let err = different.expect_err("旧队列仍有活跃任务时不应切换拓扑");
    assert!(
        matches!(&err, PushTopologyError::StaleJobs { active_jobs: 1 }),
        "期望 StaleJobs(1)，实际 {err:?}"
    );
    assert_eq!(same.shards, 1);

    remove_push_job(&pool, &current_id).await;
    set_push_topology(&pool, 1).await;
}

/// 旧 Web 进程在拓扑提交后继续入队必须被数据库 fencing 拒绝。
#[tokio::test]
async fn push_queue_rejects_old_web_after_topology_commit() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    set_push_topology(&pool, 1).await;
    let old_queue = PushQueue::connect(pool.clone(), 1)
        .await
        .expect("旧 Web 队列应连接成功");

    let topology = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect("排空后应允许切换拓扑");
    assert_eq!(topology.shards, 4);

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = format!("it-fence-{}", &suffix[..19]);
    let err = old_queue
        .enqueue(topology_push_job(), &key, 200, 20)
        .await
        .expect_err("旧 Web 进程在拓扑切换后不应继续写入旧队列");
    assert!(matches!(err, QueueError::TopologyChanged), "实际 {err:?}");
    // apalis 自行生成 jobs.id，enqueue 的第二个参数只写入 idempotency_key。
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE idempotency_key = ?")
        .bind(&key)
        .fetch_one(&pool)
        .await
        .expect("查询旧队列入队结果失败");
    assert_eq!(count, 0, "失败入队不得写入库");

    set_push_topology(&pool, 1).await;
}

/// 旧 Web 入队与新拓扑切换并发时，两者只允许一个成功。
#[tokio::test]
async fn push_queue_topology_fence_serializes_commit_and_enqueue() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    set_push_topology(&pool, 1).await;
    let old_queue = PushQueue::connect(pool.clone(), 1)
        .await
        .expect("旧 Web 队列应连接成功");

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let key = format!("it-lock-{}", &suffix[..20]);
    let (enqueue, activation) = tokio::join!(
        old_queue.enqueue(topology_push_job(), &key, 200, 20),
        queue::activate_push_topology(&pool, 4, 30),
    );
    let removed = sqlx::query("DELETE FROM jobs WHERE idempotency_key = ?")
        .bind(&key)
        .execute(&pool)
        .await
        .expect("清理并发入队任务失败")
        .rows_affected();
    match (enqueue, activation) {
        (Ok(true), Err(err)) => {
            assert_eq!(removed, 1, "入队成功应恰好写入一条任务");
            assert!(
                matches!(&err, PushTopologyError::StaleJobs { active_jobs: 1 }),
                "旧任务先写入时拓扑切换应失败，实际 {err:?}"
            );
        }
        (Err(err), Ok(topology)) => {
            assert_eq!(removed, 0, "拓扑先提交时旧队列不得写入任务");
            assert!(
                matches!(err, QueueError::TopologyChanged),
                "拓扑先提交时旧入队应失败，实际 {err:?}"
            );
            assert_eq!(topology.shards, 4);
        }
        (enqueue, activation) => {
            panic!("入队与拓扑切换不允许同时成功：{enqueue:?}, {activation:?}")
        }
    }

    set_push_topology(&pool, 1).await;
}

/// 同一 worker 名第二次启动必须被 `started_at` 认领标记拒绝。
#[tokio::test]
async fn recover_worker_registration_rejects_second_starter() {
    let pool = queue_pool().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    // workers.id 是 varchar(36)，避免超长。
    let worker = format!("it-recover-{}", &suffix[..16]);

    insert_expired_worker(&pool, &worker).await;

    queue::recover_worker_registration(&pool, &worker, 10)
        .await
        .expect("租约过期时应允许回收");

    let err = queue::recover_worker_registration(&pool, &worker, 10)
        .await
        .expect_err("刚认领的 worker 不应允许第二个启动者");
    assert!(
        matches!(&err, RegistrationRecoveryError::LeaseActive(name, _) if name == &worker),
        "期望 LeaseActive，实际 {err:?}"
    );

    remove_worker(&pool, &worker).await;
}

/// 心跳仍有效的 worker 必须拒绝回收，fail-closed。
#[tokio::test]
async fn recover_worker_registration_rejects_live_lease() {
    let pool = queue_pool().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let worker = format!("it-live-{}", &suffix[..16]);

    insert_live_lease_worker(&pool, &worker).await;

    let err = queue::recover_worker_registration(&pool, &worker, 10)
        .await
        .expect_err("心跳有效时不应允许回收");
    assert!(
        matches!(&err, RegistrationRecoveryError::LeaseActive(name, _) if name == &worker),
        "期望 LeaseActive，实际 {err:?}"
    );

    remove_worker(&pool, &worker).await;
}

/// 优雅释放后必须清掉启动认领，让下一个实例立即接管而不是等满一个租约。
#[tokio::test]
async fn released_worker_can_restart_immediately() {
    let pool = queue_pool().await;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let worker = format!("it-release-{}", &suffix[..16]);

    insert_expired_worker(&pool, &worker).await;

    queue::recover_worker_registration(&pool, &worker, 10)
        .await
        .expect("首次回收应成功并写入启动认领");

    let released = queue::release_worker_registration(&pool, &worker, 10)
        .await
        .expect("优雅释放失败");
    assert_eq!(released, 1, "应命中刚认领的 worker 行");

    queue::recover_worker_registration(&pool, &worker, 10)
        .await
        .expect("优雅释放后应立即允许新实例接管");

    remove_worker(&pool, &worker).await;
}

/// 进程关停边界的重复释放必须幂等，不能让第二次调用阻塞新实例接管。
#[tokio::test]
async fn release_worker_leases_is_idempotent_and_enables_restart() {
    let _guard = TOPOLOGY_TEST_MUTEX.lock().await;
    let pool = queue_pool().await;
    let worker_name = "push-worker";

    insert_expired_worker(&pool, worker_name).await;
    queue::recover_worker_registration(&pool, worker_name, 10)
        .await
        .expect("首次回收应成功并写入启动认领");

    let state = recovery_state(&pool).await;
    worker::release_worker_leases(&state).await;
    worker::release_worker_leases(&state).await;

    queue::recover_worker_registration(&pool, worker_name, 10)
        .await
        .expect("重复兜底释放后应立即允许新实例接管");
    remove_worker(&pool, worker_name).await;
}
