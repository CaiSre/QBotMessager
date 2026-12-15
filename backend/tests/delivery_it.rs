//! 投递历史去标识化集成测试。
//!
//! 删除账号或接收人前必须在同一事务中清理平台标识、token 与兼容日志；
//! delivery/leg/target 的状态、统计数字和时间线保持不变。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration as StdDuration;

use chrono::{Duration, NaiveDateTime, Timelike, Utc};
use qbotmessager::db::queries::delivery_leg_targets;
use qbotmessager::services::alerts::criteria::{
    TYPE_LOGIN_EXPIRED, TYPE_PENDING_BACKLOG, TYPE_POLLER_STALLED, collect_snapshot,
    evaluate_snapshot,
};
use qbotmessager::services::alerts::{
    AlertSignal, AlertTransition, Severity, notify_alert, record_firing, record_recovery,
    sync_alerts,
};
use qbotmessager::services::delivery::deidentify::{
    REDACTED_PUSH_TARGET, REDACTED_RECIPIENT_LABEL, deidentify_account_history,
    deidentify_recipient_history,
};
use qbotmessager::services::mail::MailError;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
static ALERT_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type TargetTimelineRow = (
    Option<String>,
    Option<i64>,
    String,
    String,
    Option<String>,
    Option<NaiveDateTime>,
    Option<NaiveDateTime>,
);

type DeidentifiedTargetRow = (
    Option<i64>,
    Option<String>,
    Option<i64>,
    String,
    String,
    Option<NaiveDateTime>,
    Option<NaiveDateTime>,
);

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:testpw@127.0.0.1:13306/qbot_test_delivery".to_string()
        });
    common::with_database(&url, "qbot_test_delivery")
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

async fn count(pool: &MySqlPool, sql: &'static str, value: i64) -> i64 {
    sqlx::query_scalar(sql)
        .bind(value)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|err| panic!("统计失败：{err}"))
}

async fn insert_user(pool: &MySqlPool, suffix: &str, now: NaiveDateTime) -> i64 {
    sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'user', 'active', ?)",
    )
    .bind(format!("delivery-{suffix}@example.com"))
    .bind(format!("delivery-{suffix}"))
    .bind(now)
    .execute(pool)
    .await
    .expect("插入测试用户失败")
    .last_insert_id() as i64
}

async fn insert_super_admin(pool: &MySqlPool, suffix: &str, now: NaiveDateTime) -> i64 {
    sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, NULL, 'super_admin', 'active', ?)",
    )
    .bind(format!("super-admin-{suffix}@example.com"))
    .bind(format!("super-admin-{suffix}"))
    .bind(now)
    .execute(pool)
    .await
    .expect("插入超管失败")
    .last_insert_id() as i64
}

async fn insert_account(
    pool: &MySqlPool,
    owner_user_id: i64,
    provider: &str,
    name: &str,
    now: NaiveDateTime,
) -> i64 {
    sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, ?, TRUE, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(name)
    .bind(provider)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入投递账号失败")
    .last_insert_id() as i64
}

async fn insert_recipient(
    pool: &MySqlPool,
    owner_user_id: i64,
    name: &str,
    now: NaiveDateTime,
) -> i64 {
    sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, TRUE, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(name)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入接收人失败")
    .last_insert_id() as i64
}

async fn insert_binding(
    pool: &MySqlPool,
    recipient_id: i64,
    account_id: i64,
    provider: &str,
    suffix: &str,
    now: NaiveDateTime,
) -> i64 {
    sqlx::query(
        "INSERT INTO recipient_bindings \
         (recipient_id, delivery_account_id, provider, platform_user_id, platform_user_hash, \
          context_token, context_token_hash, context_token_captured_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(recipient_id)
    .bind(account_id)
    .bind(provider)
    .bind(format!("enc1:platform-user-{suffix}"))
    .bind(format!("platform-hash-{suffix}"))
    .bind(format!("enc1:context-token-{suffix}"))
    .bind(format!("context-hash-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .expect("插入接收人绑定失败")
    .last_insert_id() as i64
}

struct Seed {
    delivery_id: i64,
    leg_id: i64,
    target_id: i64,
    push_log_id: i64,
    created_at: NaiveDateTime,
    sent_at: NaiveDateTime,
    completed_at: NaiveDateTime,
}

#[allow(clippy::too_many_arguments)]
async fn seed_delivery(
    pool: &MySqlPool,
    owner_user_id: i64,
    account_id: i64,
    recipient_id: i64,
    binding_id: i64,
    provider: &str,
    request_id: &str,
    suffix: &str,
    now: NaiveDateTime,
) -> Seed {
    let created_at = now - Duration::hours(2);
    let started_at = now - Duration::hours(1);
    let completed_at = now - Duration::minutes(30);
    let delivery_id = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, payload, \
          content_text, content_len, status, total_targets, delivered_targets, created_at, \
          updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', 'deidentify', 'push', ?, '保留的消息正文', 7, \
                 'delivered', 1, 1, ?, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(request_id)
    .bind(serde_json::json!({"body": "保留的消息正文"}))
    .bind(created_at)
    .bind(completed_at)
    .bind(completed_at)
    .execute(pool)
    .await
    .expect("插入 delivery 失败")
    .last_insert_id() as i64;

    let leg_id = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
          dispatch_state, target_count, delivered_targets, started_at, completed_at, created_at, \
          updated_at) \
         VALUES (?, ?, ?, ?, 'primary', 'succeeded', 'queued', 1, 1, ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(owner_user_id)
    .bind(provider)
    .bind(account_id)
    .bind(started_at)
    .bind(completed_at)
    .bind(created_at)
    .bind(completed_at)
    .execute(pool)
    .await
    .expect("插入 delivery leg 失败")
    .last_insert_id() as i64;

    let target_id = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, recipient_id, recipient_binding_id, target_kind, \
          platform_target, target_hash, target_label, status, error_message, duration_ms, \
          sent_at, completed_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'recipient', ?, ?, ?, 'delivered', ?, 25, ?, ?, ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(recipient_id)
    .bind(binding_id)
    .bind(format!("enc1:target-{suffix}"))
    .bind(format!("target-hash-{suffix}"))
    .bind(format!("目标-{suffix}"))
    .bind(format!("old error with platform user {suffix}"))
    .bind(started_at)
    .bind(completed_at)
    .bind(created_at)
    .bind(completed_at)
    .execute(pool)
    .await
    .expect("插入 delivery target 失败")
    .last_insert_id() as i64;

    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, recipient_id, \
          recipient_binding_id, content, original_created_at, expires_at, status, created_at, \
          updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?)",
    )
    .bind(delivery_id)
    .bind(leg_id)
    .bind(target_id)
    .bind(recipient_id)
    .bind(binding_id)
    .bind(format!("enc1:pending-{suffix}"))
    .bind(created_at)
    .bind(now + Duration::hours(1))
    .bind(created_at)
    .bind(created_at)
    .execute(pool)
    .await
    .expect("插入微信待补发失败");

    let push_log_id = sqlx::query(
        "INSERT INTO push_logs \
         (owner_user_id, delivery_id, delivery_leg_id, delivery_leg_target_id, delivery_account_id, \
          hook_type, push_source, source_msgtype, target, content_preview, content_len, status, \
          error_message, duration_ms, request_id, created_at) \
         VALUES (?, ?, ?, ?, ?, 'github', 'deidentify', 'push', ?, '正文', 2, 'success', ?, \
                 25, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(delivery_id)
    .bind(leg_id)
    .bind(target_id)
    .bind(account_id)
    .bind(format!("platform-user-{suffix}"))
    .bind(format!("old log error with platform user {suffix}"))
    .bind(request_id)
    .bind(created_at)
    .execute(pool)
    .await
    .expect("插入兼容推送日志失败")
    .last_insert_id() as i64;

    Seed {
        delivery_id,
        leg_id,
        target_id,
        push_log_id,
        created_at,
        sent_at: started_at,
        completed_at,
    }
}

#[tokio::test]
async fn account_deidentify_clears_identifiers_and_keeps_timeline() {
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("account-{suffix}"),
        now,
    )
    .await;
    sqlx::query(
        "INSERT INTO wechat_ilink_accounts \
         (delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, login_state, created_at, \
          updated_at) \
         VALUES (?, ?, 'enc1:owner-secret', 'enc1:bot-token-secret', 'active', ?, ?)",
    )
    .bind(account)
    .bind(format!("bot-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信账号凭据失败");
    let recipient = insert_recipient(&pool, owner, &format!("recipient-{suffix}"), now).await;
    let binding = insert_binding(&pool, recipient, account, "wechat_ilink", &suffix, now).await;
    let seed = seed_delivery(
        &pool,
        owner,
        account,
        recipient,
        binding,
        "wechat_ilink",
        &format!("deidentify-account-{suffix}"),
        &suffix,
        now,
    )
    .await;
    sqlx::query(
        "INSERT INTO wechat_login_sessions \
         (owner_user_id, delivery_account_id, qrcode, qrcode_url, status, ilink_bot_id, \
          ilink_user_id, bot_token, last_error_message, created_at, updated_at, expires_at) \
         VALUES (?, ?, ?, 'https://example.invalid/qr', 'confirmed', ?, 'enc1:owner-secret', \
                 'enc1:bot-token-secret', 'old error with owner', ?, ?, ?)",
    )
    .bind(owner)
    .bind(account)
    .bind(format!("qrcode-{suffix}"))
    .bind(format!("bot-{suffix}"))
    .bind(now)
    .bind(now)
    .bind(now + Duration::minutes(5))
    .execute(&pool)
    .await
    .expect("插入登录会话失败");

    let mut tx = pool.begin().await.expect("开启事务失败");
    let report = deidentify_account_history(&mut tx, account, now)
        .await
        .expect("账号历史去标识化失败");
    assert_eq!(
        report,
        qbotmessager::services::delivery::deidentify::DeidentifyReport {
            targets: 1,
            push_logs: 1,
            pending: 1,
            login_sessions: 1,
        }
    );
    sqlx::query("DELETE FROM delivery_accounts WHERE id = ?")
        .bind(account)
        .execute(&mut *tx)
        .await
        .expect("删除投递账号失败");
    tx.commit().await.expect("提交去标识化事务失败");

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM delivery_accounts WHERE id = ?",
            account,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM wechat_ilink_accounts WHERE delivery_account_id = ?",
            account,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings WHERE delivery_account_id = ?",
            account,
        )
        .await,
        0
    );

    let delivery: (
        String,
        i32,
        NaiveDateTime,
        Option<NaiveDateTime>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT status, delivered_targets, created_at, completed_at, content_text \
             FROM deliveries WHERE id = ?",
    )
    .bind(seed.delivery_id)
    .fetch_one(&pool)
    .await
    .expect("读取 delivery 时间线失败");
    assert_eq!(delivery.0, "delivered");
    assert_eq!(delivery.1, 1);
    assert_eq!(delivery.2, seed.created_at);
    assert_eq!(delivery.3, Some(seed.completed_at));
    assert_eq!(delivery.4.as_deref(), Some("保留的消息正文"));

    let leg: (Option<i64>, String, NaiveDateTime, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT delivery_account_id, status, created_at, completed_at \
         FROM delivery_legs WHERE id = ?",
    )
    .bind(seed.leg_id)
    .fetch_one(&pool)
    .await
    .expect("读取 leg 时间线失败");
    assert_eq!(
        leg,
        (
            None,
            "succeeded".to_string(),
            seed.created_at,
            Some(seed.completed_at)
        )
    );

    let target: TargetTimelineRow = sqlx::query_as(
        "SELECT platform_target, recipient_binding_id, target_label, status, error_message, \
                sent_at, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取 target 时间线失败");
    assert_eq!(target.0, None);
    assert_eq!(target.1, None);
    assert_eq!(target.2, REDACTED_RECIPIENT_LABEL);
    assert_eq!(target.3, "delivered");
    assert_eq!(target.4, None);
    assert_eq!(target.5, Some(seed.sent_at));
    assert_eq!(target.6, Some(seed.completed_at));
    let timeline = delivery_leg_targets::list_for_delivery(&pool, seed.delivery_id)
        .await
        .expect("读取 delivery 时间线失败");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].status, "delivered");
    assert_eq!(timeline[0].target_label, REDACTED_RECIPIENT_LABEL);

    let push: (String, Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT target, error_message, delivery_account_id FROM push_logs WHERE id = ?",
    )
    .bind(seed.push_log_id)
    .fetch_one(&pool)
    .await
    .expect("读取兼容日志失败");
    assert_eq!(push, (REDACTED_PUSH_TARGET.to_string(), None, None));

    let pending: (
        String,
        String,
        Option<String>,
        Option<NaiveDateTime>,
        NaiveDateTime,
    ) = sqlx::query_as(
        "SELECT content, status, cancel_reason, completed_at, original_created_at \
             FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取待补发记录失败");
    assert_eq!(pending.0, "");
    assert_eq!(pending.1, "cancelled");
    assert_eq!(pending.2.as_deref(), Some("delivery_unavailable"));
    assert!(pending.3.is_some());
    assert_eq!(pending.4, seed.created_at);

    let login: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT qrcode, ilink_bot_id, ilink_user_id, bot_token \
         FROM wechat_login_sessions WHERE delivery_account_id IS NULL AND owner_user_id = ?",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .expect("读取登录会话失败");
    assert_eq!(login, (String::new(), None, None, None));
}

#[tokio::test]
async fn recipient_deidentify_clears_bindings_and_keeps_delivery_readable() {
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let account = insert_account(&pool, owner, "qq", &format!("qq-account-{suffix}"), now).await;
    sqlx::query(
        "INSERT INTO qq_accounts \
         (delivery_account_id, qq_appid, qq_app_secret, qq_host, created_at, updated_at) \
         VALUES (?, ?, 'enc1:qq-secret', 'https://api.bot.qq.com', ?, ?)",
    )
    .bind(account)
    .bind(format!("appid-{suffix}"))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入 QQ 账号凭据失败");
    let recipient = insert_recipient(&pool, owner, &format!("qq-recipient-{suffix}"), now).await;
    let binding = insert_binding(&pool, recipient, account, "qq", &suffix, now).await;
    let seed = seed_delivery(
        &pool,
        owner,
        account,
        recipient,
        binding,
        "qq",
        &format!("deidentify-recipient-{suffix}"),
        &suffix,
        now,
    )
    .await;

    let mut tx = pool.begin().await.expect("开启事务失败");
    let report = deidentify_recipient_history(&mut tx, recipient, now)
        .await
        .expect("接收人历史去标识化失败");
    assert_eq!(
        report,
        qbotmessager::services::delivery::deidentify::DeidentifyReport {
            targets: 1,
            push_logs: 1,
            pending: 1,
            login_sessions: 0,
        }
    );
    sqlx::query("DELETE FROM recipients WHERE id = ?")
        .bind(recipient)
        .execute(&mut *tx)
        .await
        .expect("删除接收人失败");
    tx.commit().await.expect("提交去标识化事务失败");

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM recipient_bindings WHERE recipient_id = ?",
            recipient,
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM delivery_accounts WHERE id = ?",
            account,
        )
        .await,
        1,
        "删除接收人不应删除投递账号"
    );

    let target: DeidentifiedTargetRow = sqlx::query_as(
        "SELECT recipient_id, platform_target, recipient_binding_id, target_label, status, \
                sent_at, completed_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取 target 失败");
    assert_eq!(target.0, None);
    assert_eq!(target.1, None);
    assert_eq!(target.2, None);
    assert_eq!(target.3, REDACTED_RECIPIENT_LABEL);
    assert_eq!(target.4, "delivered");
    assert_eq!(target.5, Some(seed.sent_at));
    assert_eq!(target.6, Some(seed.completed_at));
    let timeline = delivery_leg_targets::list_for_delivery(&pool, seed.delivery_id)
        .await
        .expect("读取 delivery 时间线失败");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].target_label, REDACTED_RECIPIENT_LABEL);

    let push: (String, Option<String>, Option<i64>) = sqlx::query_as(
        "SELECT target, error_message, delivery_account_id FROM push_logs WHERE id = ?",
    )
    .bind(seed.push_log_id)
    .fetch_one(&pool)
    .await
    .expect("读取兼容日志失败");
    assert_eq!(
        push,
        (REDACTED_PUSH_TARGET.to_string(), None, Some(account))
    );

    let pending: (String, String, Option<String>) = sqlx::query_as(
        "SELECT content, status, cancel_reason FROM wechat_pending_outbox \
         WHERE delivery_leg_target_id = ?",
    )
    .bind(seed.target_id)
    .fetch_one(&pool)
    .await
    .expect("读取待补发记录失败");
    assert_eq!(
        pending,
        (
            String::new(),
            "cancelled".to_string(),
            Some("binding_removed".to_string())
        )
    );
}

#[tokio::test]
async fn alert_state_changes_send_once_and_p2_stays_in_app() {
    let _guard = ALERT_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    insert_super_admin(&pool, &suffix, now).await;

    let p0 = AlertSignal::new(
        Severity::P0,
        "test_p0",
        format!("test-p0-{suffix}"),
        "P0 测试告警",
        "P0 正文",
        None,
    );
    let fired = record_firing(&pool, &p0, now)
        .await
        .expect("写入 P0 告警失败");
    assert_eq!(fired.transition, AlertTransition::Firing);
    assert!(fired.email_due);

    let calls = Arc::new(AtomicUsize::new(0));
    let report = notify_alert(&pool, &fired, now, |_, _, _| {
        calls.fetch_add(1, Ordering::Relaxed);
        async { Ok(()) }
    })
    .await
    .expect("发送 P0 告警失败");
    assert!(report.recipients >= 1);
    assert_eq!(report.sent, report.recipients);
    assert_eq!(calls.load(Ordering::Relaxed), report.recipients);

    let ongoing = record_firing(&pool, &p0, now + Duration::minutes(1))
        .await
        .expect("刷新 P0 告警失败");
    assert_eq!(ongoing.transition, AlertTransition::Ongoing);
    assert!(!ongoing.email_due);
    let duplicate = notify_alert(&pool, &ongoing, now + Duration::minutes(1), |_, _, _| {
        calls.fetch_add(1, Ordering::Relaxed);
        async { Ok(()) }
    })
    .await
    .expect("重复告警不应发送");
    assert_eq!(duplicate.recipients, 0);
    assert_eq!(calls.load(Ordering::Relaxed), report.recipients);

    let recovered = record_recovery(&pool, &p0.dedupe_key, now + Duration::minutes(2))
        .await
        .expect("恢复 P0 告警失败")
        .expect("P0 应存在");
    assert_eq!(recovered.transition, AlertTransition::Recovered);
    assert!(recovered.email_due);
    let recovery_report = notify_alert(
        &pool,
        &recovered,
        now + Duration::minutes(2),
        |_, _, _| async { Ok(()) },
    )
    .await
    .expect("发送恢复邮件失败");
    assert_eq!(recovery_report.sent, recovery_report.recipients);
    assert!(
        record_recovery(&pool, &p0.dedupe_key, now + Duration::minutes(3))
            .await
            .expect("重复恢复查询失败")
            .is_none()
    );

    let p2 = AlertSignal::new(
        Severity::P2,
        "test_p2",
        format!("test-p2-{suffix}"),
        "P2 测试告警",
        "P2 正文",
        None,
    );
    let p2_outcome = record_firing(&pool, &p2, now)
        .await
        .expect("写入 P2 告警失败");
    assert!(!p2_outcome.email_due);
    let p2_report = notify_alert(&pool, &p2_outcome, now, |_, _, _| {
        calls.fetch_add(1, Ordering::Relaxed);
        async { Ok(()) }
    })
    .await
    .expect("P2 不应发送邮件");
    assert_eq!(p2_report.recipients, 0);
    assert_eq!(calls.load(Ordering::Relaxed), report.recipients);

    let alert: (String, Option<NaiveDateTime>) =
        sqlx::query_as("SELECT status, last_notified_at FROM system_alerts WHERE dedupe_key = ?")
            .bind(&p0.dedupe_key)
            .fetch_one(&pool)
            .await
            .expect("读取 P0 告警失败");
    assert_eq!(alert.0, "resolved");
    assert!(alert.1.is_some());
}

#[tokio::test]
async fn p1_email_waits_cools_down_and_failure_keeps_alert_firing() {
    let _guard = ALERT_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    insert_super_admin(&pool, &suffix, now).await;
    let signal = AlertSignal::new(
        Severity::P1,
        "test_p1",
        format!("test-p1-{suffix}"),
        "P1 测试告警",
        "P1 正文",
        None,
    );

    let first = record_firing(&pool, &signal, now)
        .await
        .expect("写入 P1 告警失败");
    assert!(!first.email_due);
    let before_delay = record_firing(&pool, &signal, now + Duration::minutes(14))
        .await
        .expect("刷新 P1 告警失败");
    assert!(!before_delay.email_due);
    let due = record_firing(&pool, &signal, now + Duration::minutes(15))
        .await
        .expect("P1 到达 15 分钟失败");
    assert!(due.email_due);

    let failed = notify_alert(&pool, &due, now + Duration::minutes(15), |_, _, _| async {
        Err(MailError::SendFailed)
    })
    .await
    .expect("邮件失败不应回滚告警");
    assert!(failed.recipients >= 1);
    assert_eq!(failed.failed, failed.recipients);

    let alert: (String, Option<NaiveDateTime>) =
        sqlx::query_as("SELECT status, last_notified_at FROM system_alerts WHERE dedupe_key = ?")
            .bind(&signal.dedupe_key)
            .fetch_one(&pool)
            .await
            .expect("读取 P1 告警失败");
    assert_eq!(alert.0, "firing");
    assert!(alert.1.is_some(), "失败邮件也应记录尝试时间");

    let cooling = record_firing(&pool, &signal, now + Duration::minutes(44))
        .await
        .expect("刷新 P1 冷却告警失败");
    assert!(!cooling.email_due, "30 分钟冷却内不重复发送");
    let cooled = record_firing(&pool, &signal, now + Duration::minutes(45))
        .await
        .expect("P1 冷却到期失败");
    assert!(cooled.email_due, "冷却 30 分钟后允许再次提醒");

    let recovered = record_recovery(&pool, &signal.dedupe_key, now + Duration::minutes(46))
        .await
        .expect("恢复 P1 告警失败")
        .expect("P1 应存在");
    assert!(!recovered.email_due, "P1 恢复只更新站内状态");
}

#[tokio::test]
async fn alert_sync_raises_once_and_resolves_missing_managed_signal() {
    let _guard = ALERT_TEST_MUTEX.lock().await;
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let signal = AlertSignal::new(
        Severity::P1,
        TYPE_PENDING_BACKLOG,
        format!("alert-sync-{suffix}"),
        "同步判据测试",
        "仅用于验证自动触发与恢复",
        None,
    );

    let raised = sync_alerts(&pool, vec![signal.clone()], now, |_, _, _| async {
        Ok::<(), MailError>(())
    })
    .await
    .expect("同步新消息失败");
    assert_eq!(raised.raised, 1);
    let ongoing = sync_alerts(
        &pool,
        vec![signal.clone()],
        now + Duration::minutes(1),
        |_, _, _| async { Ok::<(), MailError>(()) },
    )
    .await
    .expect("刷新持续告警失败");
    assert_eq!(ongoing.raised, 0);

    let resolved = sync_alerts(
        &pool,
        Vec::new(),
        now + Duration::minutes(2),
        |_, _, _| async { Ok::<(), MailError>(()) },
    )
    .await
    .expect("同步告警恢复失败");
    assert!(resolved.resolved >= 1);
    let status: String =
        sqlx::query_scalar("SELECT status FROM system_alerts WHERE dedupe_key = ?")
            .bind(&signal.dedupe_key)
            .fetch_one(&pool)
            .await
            .expect("读取同步告警状态失败");
    assert_eq!(status, "resolved");
}

#[tokio::test]
async fn alert_collector_reads_accounts_pending_and_delivery_messages() {
    let pool = test_pool().await;
    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("当前时间应可截断到秒");
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let owner = insert_user(&pool, &suffix, now).await;
    let stalled_account = insert_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("poller-stalled-{suffix}"),
        now,
    )
    .await;
    let expired_account = insert_account(
        &pool,
        owner,
        "wechat_ilink",
        &format!("login-expired-{suffix}"),
        now,
    )
    .await;
    for (account_id, label, login_state, last_success_at) in [
        (
            stalled_account,
            "stalled",
            "active",
            Some(now - Duration::minutes(5)),
        ),
        (expired_account, "expired", "login_expired", None),
    ] {
        sqlx::query(
            "INSERT INTO wechat_ilink_accounts \
             (delivery_account_id, ilink_bot_id, bot_token, poller_state, login_state, \
              last_success_poll_at, created_at, updated_at) \
             VALUES (?, ?, 'enc1:bot-token', 'running', ?, ?, ?, ?)",
        )
        .bind(account_id)
        .bind(format!("bot-{label}-{suffix}"))
        .bind(login_state)
        .bind(last_success_at)
        .bind(now - Duration::minutes(10))
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入微信账号健康数据失败");
    }

    let mut fallback_delivery_ids = Vec::new();
    for index in 0..10 {
        let status = if index < 3 { "failed" } else { "delivered" };
        let delivery_id = sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
              content_len, status, total_targets, created_at, updated_at, completed_at) \
             VALUES (?, ?, 'single', 'github', 'msg-window', 'push', 1, ?, 1, ?, ?, ?)",
        )
        .bind(owner)
        .bind(format!("msg-window-{index}-{suffix}"))
        .bind(status)
        .bind(now - Duration::minutes(1))
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入窗口 delivery 失败")
        .last_insert_id() as i64;
        if index < 6 {
            fallback_delivery_ids.push(delivery_id);
        }
    }
    for delivery_id in fallback_delivery_ids {
        sqlx::query(
            "INSERT INTO delivery_legs \
             (delivery_id, owner_user_id, provider, leg_role, status, dispatch_state, \
              target_count, created_at, updated_at, completed_at) \
             VALUES (?, ?, 'qq', 'fallback', 'failed', 'queued', 1, ?, ?, ?)",
        )
        .bind(delivery_id)
        .bind(owner)
        .bind(now - Duration::minutes(1))
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入 fallback leg 失败");
    }

    let wechat_delivery = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_len, status, total_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', 'msg-target', 'push', 1, 'partial', 20, ?, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-target-{suffix}"))
    .bind(now - Duration::minutes(1))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信 target delivery 失败")
    .last_insert_id() as i64;
    let wechat_leg = sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, leg_role, status, dispatch_state, target_count, \
          created_at, updated_at, completed_at) \
         VALUES (?, ?, 'wechat_ilink', 'parallel', 'failed', 'queued', 20, ?, ?, ?)",
    )
    .bind(wechat_delivery)
    .bind(owner)
    .bind(now - Duration::minutes(1))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入微信 leg 失败")
    .last_insert_id() as i64;
    let mut first_target = None;
    for index in 0..20 {
        let target = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, target_kind, target_hash, target_label, status, \
              created_at, updated_at, sent_at, completed_at) \
             VALUES (?, ?, 'recipient', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(wechat_delivery)
        .bind(wechat_leg)
        .bind(format!("target-hash-{index}-{suffix}"))
        .bind(format!("target-{index}"))
        .bind(if index < 3 {
            "delivered_unconfirmed"
        } else {
            "delivered"
        })
        .bind(now - Duration::minutes(1))
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .expect("插入微信 target 失败")
        .last_insert_id() as i64;
        first_target.get_or_insert(target);
    }
    sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, content, original_created_at, \
          expires_at, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'enc1:pending', ?, ?, 'active', ?, ?)",
    )
    .bind(wechat_delivery)
    .bind(wechat_leg)
    .bind(first_target.expect("至少有一个 target"))
    .bind(now - Duration::minutes(31))
    .bind(now + Duration::hours(1))
    .bind(now - Duration::minutes(31))
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入积压 pending 失败");

    let snapshot = collect_snapshot(&pool, &[], now)
        .await
        .expect("采集告警快照失败");
    assert!(snapshot.database_ok);
    assert_eq!(snapshot.expected_workers, 0);
    assert_eq!(snapshot.alive_workers, 0);
    assert_eq!(
        snapshot
            .wechat_accounts
            .iter()
            .find(|account| account.account_id == stalled_account)
            .map(|account| (account.polling, account.login_expired)),
        Some((true, false))
    );
    assert_eq!(
        snapshot
            .wechat_accounts
            .iter()
            .find(|account| account.account_id == expired_account)
            .map(|account| (account.polling, account.login_expired)),
        Some((false, true))
    );
    assert!(
        snapshot
            .oldest_pending_at
            .is_some_and(|oldest| oldest <= now - Duration::minutes(31))
    );
    assert!(snapshot.terminal_deliveries >= 10);
    assert!(snapshot.failed_deliveries >= 3);
    assert!(snapshot.fallback_deliveries >= 6);
    assert!(snapshot.wechat_terminal_targets >= 20);
    assert!(snapshot.wechat_unconfirmed_targets >= 3);

    let not_needed_delivery = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, request_id, mode, hook_type, push_source, source_msgtype, \
          content_len, status, total_targets, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'single', 'github', 'msg-not-needed', 'push', 1, 'delivered', 1, ?, ?, ?)",
    )
    .bind(owner)
    .bind(format!("msg-not-needed-{suffix}"))
    .bind(now - Duration::minutes(1))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入未使用 fallback 的 delivery 失败")
    .last_insert_id() as i64;
    sqlx::query(
        "INSERT INTO delivery_legs \
         (delivery_id, owner_user_id, provider, leg_role, status, dispatch_state, \
          target_count, created_at, updated_at, completed_at) \
         VALUES (?, ?, 'wechat_ilink', 'fallback', 'not_needed', 'queued', 0, ?, ?, ?)",
    )
    .bind(not_needed_delivery)
    .bind(owner)
    .bind(now - Duration::minutes(1))
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("插入 not_needed fallback leg 失败");
    let after_not_needed = collect_snapshot(&pool, &[], now)
        .await
        .expect("采集 not_needed 快照失败");
    assert_eq!(
        after_not_needed.fallback_deliveries, snapshot.fallback_deliveries,
        "not_needed fallback 不应计入使用率"
    );

    let types = evaluate_snapshot(&snapshot, now)
        .into_iter()
        .map(|signal| signal.alert_type)
        .collect::<Vec<_>>();
    assert!(types.contains(&TYPE_LOGIN_EXPIRED.to_string()));
    assert!(types.contains(&TYPE_POLLER_STALLED.to_string()));
    assert!(types.contains(&TYPE_PENDING_BACKLOG.to_string()));
}
