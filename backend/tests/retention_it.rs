//! 数据保留集成测试。
//!
//! 使用真实 MySQL 验证各表按保留天数删除、推送日志预览单独清空，
//! 以及未过期/最近数据不受影响。

mod common;

use std::time::Duration as StdDuration;

use chrono::{Duration, Utc};
use qbotmessager::config::RetentionPolicy;
use qbotmessager::services::queue::{self, PushTopologyError, RegistrationRecoveryError};
use qbotmessager::services::retention;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};

static MIGRATED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

fn database_url() -> String {
    let url = std::env::var("MYSQL_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            "mysql://qbotmessager:testpw@127.0.0.1:13306/qbot_test_retention".to_string()
        });
    common::with_database(&url, "qbot_test_retention")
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
async fn cleanup_respects_retention_days_and_clears_previews() {
    let pool = test_pool().await;
    let now = Utc::now().naive_utc();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let email = format!("retention-{suffix}@example.com");
    let audit_target = format!("audit-{suffix}");
    let request_old = format!("push-old-{suffix}");
    let request_recent = format!("push-recent-{suffix}");
    let request_fresh = format!("push-fresh-{suffix}");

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

    for (request_id, created_at, preview) in [
        (&request_old, now - Duration::days(100), "old-secret"),
        (&request_recent, now - Duration::days(10), "recent-secret"),
        (&request_fresh, now - Duration::days(1), "fresh-secret"),
    ] {
        sqlx::query(
            "INSERT INTO push_logs \
             (owner_user_id, hook_type, push_source, source_msgtype, target, \
              content_preview, content_len, status, duration_ms, request_id, created_at) \
             VALUES (?, 'github', 'test', 'push', 'openid', ?, ?, 'success', 1, ?, ?)",
        )
        .bind(user_id)
        .bind(preview)
        .bind(preview.len() as i32)
        .bind(request_id)
        .bind(created_at)
        .execute(&pool)
        .await
        .expect("插入推送日志失败");
    }

    let policy = RetentionPolicy {
        sessions_days: 30,
        email_codes_days: 7,
        email_guards_days: 7,
        audit_days: 180,
        push_logs_days: 90,
        push_preview_days: 7,
        interval_hours: 24,
    };
    let report = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("执行保留清理失败");

    assert!(report.sessions >= 2, "{report:?}");
    assert!(report.email_codes >= 1, "{report:?}");
    assert!(report.email_guards >= 1, "{report:?}");
    assert!(report.audit_logs >= 1, "{report:?}");
    assert!(report.push_logs >= 1, "{report:?}");
    assert!(report.push_previews_cleared >= 1, "{report:?}");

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
            "SELECT COUNT(*) FROM push_logs WHERE request_id = ?",
            &request_old
        )
        .await,
        0,
        "超过保留期的推送日志应删除"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM push_logs WHERE request_id = ? AND content_preview = ''",
            &request_recent
        )
        .await,
        1,
        "保留期内但超过预览期的日志应清空预览"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM push_logs WHERE request_id = ? AND content_preview = 'fresh-secret'",
            &request_fresh
        )
        .await,
        1,
        "预览保留期内的日志不应清空"
    );

    // 清理幂等：第二次没有可删行，也不影响剩余数据。
    let again = retention::cleanup_once(&pool, &policy, now)
        .await
        .expect("重复执行保留清理失败");
    assert_eq!(again.sessions, 0);
    assert_eq!(again.email_codes, 0);
    assert_eq!(again.email_guards, 0);
    assert_eq!(again.audit_logs, 0);
    assert_eq!(again.push_logs, 0);
    assert_eq!(again.push_previews_cleared, 0);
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
    pool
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
        matches!(&err, PushTopologyError::ActiveWorker { worker: name, .. } if name == worker),
        "期望 ActiveWorker，实际 {err:?}"
    );
    remove_worker(&pool, worker).await;

    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let job_id = format!("it-topo-{}", &suffix[..20]);
    insert_push_job(&pool, &job_id, "push", "Pending").await;
    let err = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect_err("未终结任务存在时不应切换分片拓扑");
    assert!(
        matches!(&err, PushTopologyError::ActiveJobs { active_jobs: 1 }),
        "期望 ActiveJobs(1)，实际 {err:?}"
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
        matches!(&err, PushTopologyError::ActiveJobs { active_jobs: 1 }),
        "期望 ActiveJobs(1)，实际 {err:?}"
    );

    remove_push_job(&pool, &active_id).await;
    let changed = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect("排空后应允许切换分片拓扑");
    assert!(changed, "首次切换应更新拓扑");
    let changed_again = queue::activate_push_topology(&pool, 4, 30)
        .await
        .expect("相同拓扑应允许启动");
    assert!(!changed_again, "相同拓扑不应重复标记变更");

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
