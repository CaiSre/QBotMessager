//! 数据保留：按天数清理过期会话、验证码、审计与投递数据。
//!
//! 由 worker 内的定时任务执行，避免 Web 线程承担批量删除；
//! 每张表按小批次删除并让出执行权，长时间运行的实例也能持续收敛。
//! 天数配置为 0 表示关闭该类数据的清理。

use std::sync::{Arc, RwLock};
use std::time::{Duration as StdDuration, Instant};

use chrono::{Duration, NaiveDateTime};
use sqlx::MySqlPool;

use crate::config::RetentionPolicy;
use crate::error::AppError;
use crate::services::runtime_settings::RuntimeSettings;

/// 单批删除行数；批次越小，持有锁的时间越短。
pub const BATCH_SIZE: u64 = 1000;
/// 登录/绑定会话过期后固定保留的小时数。
pub const SHORT_SESSION_RETENTION_HOURS: i64 = 24;
/// 微信 context token 未刷新时固定保留的天数。
pub const STALE_CONTEXT_TOKEN_RETENTION_DAYS: i64 = 30;
/// 检查运行期清理间隔变更的轮询周期（秒）。
pub const RETENTION_POLL_SECONDS: u64 = 30;

/// 一次清理的结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RetentionReport {
    /// 删除的会话数。
    pub sessions: u64,
    /// 删除的邮箱验证码数。
    pub email_codes: u64,
    /// 删除的发码守卫行数。
    pub email_guards: u64,
    /// 删除的管理审计日志数。
    pub audit_logs: u64,
    /// 删除的 delivery 数（leg/target 由外键级联）。
    pub deliveries: u64,
    /// 被清空 payload 与正文的 delivery 数。
    pub delivery_payloads_cleared: u64,
    /// 删除的 delivery notice 数。
    pub delivery_notices: u64,
    /// 删除的已恢复 system alert 数。
    pub system_alerts: u64,
    /// 删除的终态微信待补发记录数。
    pub wechat_pending: u64,
    /// 删除的微信登录会话数。
    pub wechat_login_sessions: u64,
    /// 删除的接收人绑定会话数。
    pub recipient_bind_sessions: u64,
    /// 清空的 stale context token 数。
    pub stale_context_tokens: u64,
}

impl RetentionReport {
    /// 是否发生了任何清理（包括清空 delivery 正文）。
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// 清理行数合计。
    pub fn total(&self) -> u64 {
        self.sessions
            + self.email_codes
            + self.email_guards
            + self.audit_logs
            + self.deliveries
            + self.delivery_payloads_cleared
            + self.delivery_notices
            + self.system_alerts
            + self.wechat_pending
            + self.wechat_login_sessions
            + self.recipient_bind_sessions
            + self.stale_context_tokens
    }
}

/// 执行一次保留清理。
///
/// `now` 由调用方注入，便于测试固定时间；生产传入 UTC 当前时间。
pub async fn cleanup_once(
    pool: &MySqlPool,
    policy: &RetentionPolicy,
    now: NaiveDateTime,
) -> Result<RetentionReport, AppError> {
    let mut report = RetentionReport::default();

    if policy.sessions_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.sessions_days));
        report.sessions = delete_sessions(pool, cutoff).await?;
    }

    if policy.email_codes_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.email_codes_days));
        report.email_codes = delete_batches(
            pool,
            "DELETE FROM email_verification_codes WHERE created_at < ? LIMIT ?",
            cutoff,
        )
        .await?;
    }

    if policy.email_guards_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.email_guards_days));
        report.email_guards = delete_batches(
            pool,
            "DELETE FROM email_code_guards WHERE updated_at < ? LIMIT ?",
            cutoff,
        )
        .await?;
    }

    if policy.audit_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.audit_days));
        report.audit_logs = delete_batches(
            pool,
            "DELETE FROM admin_audit_logs WHERE created_at < ? LIMIT ?",
            cutoff,
        )
        .await?;
    }

    // 投递明细仍在保留期内时，单独清空消息片段，兼顾排查与隐私。
    if policy.push_preview_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.push_preview_days));
        report.delivery_payloads_cleared = clear_delivery_payloads(pool, cutoff).await?;
    }

    if policy.delivery_notice_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.delivery_notice_days));
        report.delivery_notices = delete_batches(
            pool,
            "DELETE FROM delivery_notices WHERE created_at < ? LIMIT ?",
            cutoff,
        )
        .await?;
    }

    if policy.system_alert_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.system_alert_days));
        report.system_alerts = delete_batches(
            pool,
            "DELETE FROM system_alerts \
             WHERE status = 'resolved' AND resolved_at IS NOT NULL AND resolved_at < ? LIMIT ?",
            cutoff,
        )
        .await?;
    }

    if policy.wechat_pending_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.wechat_pending_days));
        report.wechat_pending = delete_batches(
            pool,
            "DELETE FROM wechat_pending_outbox \
             WHERE status IN ('replayed', 'delivered', 'expired', 'cancelled') \
             AND COALESCE(completed_at, updated_at) < ? LIMIT ?",
            cutoff,
        )
        .await?;
    }

    if policy.push_logs_days > 0 {
        let cutoff = now - Duration::days(i64::from(policy.push_logs_days));
        report.deliveries = delete_batches(
            pool,
            "DELETE FROM deliveries WHERE created_at < ? LIMIT ?",
            cutoff,
        )
        .await?;
    }

    // 短时会话与 stale token 使用固定窗口，即使所有可配置天数都为 0 也要执行。
    let short_session_cutoff = now - Duration::hours(SHORT_SESSION_RETENTION_HOURS);
    report.wechat_login_sessions = delete_short_sessions(
        pool,
        "DELETE FROM wechat_login_sessions \
         WHERE expires_at < ? \
            OR (status IN ('cancelled', 'expired', 'failed', 'invalidated') AND updated_at < ?) \
         LIMIT ?",
        short_session_cutoff,
    )
    .await?;
    report.recipient_bind_sessions = delete_short_sessions(
        pool,
        "DELETE FROM recipient_bind_sessions \
         WHERE expires_at < ? \
            OR (status IN ('cancelled', 'expired', 'failed', 'invalidated') AND updated_at < ?) \
         LIMIT ?",
        short_session_cutoff,
    )
    .await?;

    let stale_token_cutoff = now - Duration::days(STALE_CONTEXT_TOKEN_RETENTION_DAYS);
    report.stale_context_tokens = clear_stale_context_tokens(pool, stale_token_cutoff, now).await?;

    Ok(report)
}

/// 分批删除已过期或已撤销超过保留期的会话。
async fn delete_sessions(pool: &MySqlPool, cutoff: NaiveDateTime) -> Result<u64, AppError> {
    let mut removed = 0_u64;
    loop {
        let result =
            sqlx::query("DELETE FROM sessions WHERE expires_at < ? OR revoked_at < ? LIMIT ?")
                .bind(cutoff)
                .bind(cutoff)
                .bind(BATCH_SIZE as i64)
                .execute(pool)
                .await?;
        let affected = result.rows_affected();
        removed += affected;
        if affected < BATCH_SIZE {
            return Ok(removed);
        }
        tokio::task::yield_now().await;
    }
}

/// 分批删除，直到没有更多匹配行。
async fn delete_batches(
    pool: &MySqlPool,
    sql: &'static str,
    cutoff: NaiveDateTime,
) -> Result<u64, AppError> {
    let mut removed = 0_u64;
    loop {
        let result = sqlx::query(sql)
            .bind(cutoff)
            .bind(BATCH_SIZE as i64)
            .execute(pool)
            .await?;
        let affected = result.rows_affected();
        removed += affected;
        if affected < BATCH_SIZE {
            return Ok(removed);
        }
        // 大批量清理时给其它数据库操作让路。
        tokio::task::yield_now().await;
    }
}

/// 分批清空仍在保留期内的 delivery 原始 payload 与渲染正文。
async fn clear_delivery_payloads(pool: &MySqlPool, cutoff: NaiveDateTime) -> Result<u64, AppError> {
    let mut cleared = 0_u64;
    loop {
        let result = sqlx::query(
            "UPDATE deliveries SET payload = NULL, content_text = NULL, content_markdown = NULL \
             WHERE created_at < ? AND (payload IS NOT NULL OR content_text IS NOT NULL \
               OR content_markdown IS NOT NULL) LIMIT ?",
        )
        .bind(cutoff)
        .bind(BATCH_SIZE as i64)
        .execute(pool)
        .await?;
        let affected = result.rows_affected();
        cleared += affected;
        if affected < BATCH_SIZE {
            return Ok(cleared);
        }
        tokio::task::yield_now().await;
    }
}

/// 分批删除过期或已终止的短时登录/绑定会话。
async fn delete_short_sessions(
    pool: &MySqlPool,
    sql: &'static str,
    cutoff: NaiveDateTime,
) -> Result<u64, AppError> {
    let mut removed = 0_u64;
    loop {
        let result = sqlx::query(sql)
            .bind(cutoff)
            .bind(cutoff)
            .bind(BATCH_SIZE as i64)
            .execute(pool)
            .await?;
        let affected = result.rows_affected();
        removed += affected;
        if affected < BATCH_SIZE {
            return Ok(removed);
        }
        tokio::task::yield_now().await;
    }
}

/// 分批清空超过 30 天未刷新的微信 context token，保留绑定与 stale 标记。
///
/// 以最后捕获/刷新时间为准，`stale_at` 只标记失效不延长保留窗口。
async fn clear_stale_context_tokens(
    pool: &MySqlPool,
    cutoff: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<u64, AppError> {
    let mut cleared = 0_u64;
    loop {
        let result = sqlx::query(
            "UPDATE recipient_bindings \
             SET context_token = NULL, context_token_hash = NULL, \
                 context_token_captured_at = NULL, \
                 context_token_stale_at = COALESCE(context_token_stale_at, ?) \
             WHERE (context_token IS NOT NULL OR context_token_hash IS NOT NULL) \
               AND COALESCE(context_token_captured_at, updated_at) < ? \
             LIMIT ?",
        )
        .bind(now)
        .bind(cutoff)
        .bind(BATCH_SIZE as i64)
        .execute(pool)
        .await?;
        let affected = result.rows_affected();
        cleared += affected;
        if affected < BATCH_SIZE {
            return Ok(cleared);
        }
        tokio::task::yield_now().await;
    }
}

/// 清理间隔调度状态；独立成纯结构便于单元测试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionSchedule {
    interval_hours: u32,
    next_due: Instant,
}

impl RetentionSchedule {
    /// 以当前间隔从 `now` 起计算下次到期时间。
    pub fn new(now: Instant, interval_hours: u32) -> Self {
        let interval_hours = interval_hours.max(1);
        Self {
            interval_hours,
            next_due: now + interval_duration(interval_hours),
        }
    }

    /// 当前采用的间隔小时数。
    pub fn interval_hours(&self) -> u32 {
        self.interval_hours
    }

    /// 下次清理到期时间。
    pub fn next_due(&self) -> Instant {
        self.next_due
    }

    /// 观察到新的间隔：只有变化时才从观察时刻重新排期，不立即补跑一次清理。
    pub fn observe(&mut self, now: Instant, interval_hours: u32) -> bool {
        let interval_hours = interval_hours.max(1);
        if self.interval_hours == interval_hours {
            return false;
        }
        self.interval_hours = interval_hours;
        self.next_due = now + interval_duration(interval_hours);
        true
    }

    /// 当前时间是否已到下次清理时间。
    pub fn is_due(&self, now: Instant) -> bool {
        now >= self.next_due
    }

    /// 一次清理完成后，按当前间隔从完成时刻重新计算下次到期时间。
    pub fn cleanup_finished(&mut self, now: Instant, interval_hours: u32) {
        self.interval_hours = interval_hours.max(1);
        self.next_due = now + interval_duration(self.interval_hours);
    }
}

fn interval_duration(interval_hours: u32) -> StdDuration {
    StdDuration::from_secs(u64::from(interval_hours.max(1)) * 3600)
}

fn current_policy(runtime: &Arc<RwLock<RuntimeSettings>>) -> RetentionPolicy {
    runtime
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retention_policy()
}

async fn cleanup_and_log(pool: &MySqlPool, policy: &RetentionPolicy) {
    match cleanup_once(pool, policy, chrono::Utc::now().naive_utc()).await {
        Ok(report) if !report.is_empty() => tracing::info!(
            sessions = report.sessions,
            email_codes = report.email_codes,
            email_guards = report.email_guards,
            audit_logs = report.audit_logs,
            deliveries = report.deliveries,
            delivery_payloads_cleared = report.delivery_payloads_cleared,
            delivery_notices = report.delivery_notices,
            system_alerts = report.system_alerts,
            wechat_pending = report.wechat_pending,
            wechat_login_sessions = report.wechat_login_sessions,
            recipient_bind_sessions = report.recipient_bind_sessions,
            stale_context_tokens = report.stale_context_tokens,
            total = report.total(),
            "已清理过期数据"
        ),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "清理过期数据失败"),
    }
}

/// 启动保留清理循环：启动后首轮立即执行，之后按运行期设置中的间隔调度。
///
/// 每轮清理前读取一次共享 `RuntimeSettings` 快照，因此修改保留天数在下一轮生效；
/// 轮询发现 `retention_interval_hours` 变更时从观察时刻重新排期，不因缩短间隔立即补跑。
pub async fn run(pool: MySqlPool, runtime: Arc<RwLock<RuntimeSettings>>) {
    let initial = current_policy(&runtime);
    if !initial.enabled() {
        tracing::debug!("数据保留可配置项全部关闭，仅执行固定短时清理");
    }

    cleanup_and_log(&pool, &initial).await;

    let after = current_policy(&runtime);
    let mut schedule = RetentionSchedule::new(Instant::now(), after.interval_hours);
    let mut poll = tokio::time::interval(StdDuration::from_secs(RETENTION_POLL_SECONDS));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // 首个 tick 立即返回，避免进入循环后立刻做一次无意义检查。
    poll.tick().await;

    loop {
        poll.tick().await;
        let now = Instant::now();
        let policy = current_policy(&runtime);
        if schedule.observe(now, policy.interval_hours) {
            tracing::info!(
                interval_hours = policy.interval_hours,
                "数据保留清理间隔已更新，按新间隔重新排期"
            );
        }
        if schedule.is_due(now) {
            cleanup_and_log(&pool, &policy).await;
            let after = current_policy(&runtime);
            schedule.cleanup_finished(Instant::now(), after.interval_hours);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_sums_all_cleanup_rows() {
        let report = RetentionReport {
            sessions: 1,
            email_codes: 2,
            email_guards: 3,
            audit_logs: 4,
            deliveries: 7,
            delivery_payloads_cleared: 8,
            delivery_notices: 9,
            system_alerts: 10,
            wechat_pending: 11,
            wechat_login_sessions: 12,
            recipient_bind_sessions: 13,
            stale_context_tokens: 14,
        };
        assert_eq!(report.total(), 94);
        assert!(!report.is_empty());
    }

    #[test]
    fn delivery_payload_cleanup_is_not_empty() {
        let report = RetentionReport {
            delivery_payloads_cleared: 1,
            ..Default::default()
        };
        assert!(!report.is_empty());
    }

    #[test]
    fn schedule_reschedules_interval_change_from_observation_without_catch_up() {
        let start = Instant::now();
        let mut schedule = RetentionSchedule::new(start, 24);
        assert_eq!(schedule.interval_hours(), 24);
        assert_eq!(
            schedule.next_due(),
            start + StdDuration::from_secs(24 * 3600)
        );
        assert!(!schedule.is_due(start + StdDuration::from_secs(23 * 3600)));

        // 启动后 5 小时把间隔从 24 缩短到 1：应从观察时刻重排，不立即补跑。
        let observed = start + StdDuration::from_secs(5 * 3600);
        assert!(schedule.observe(observed, 1));
        assert_eq!(schedule.interval_hours(), 1);
        assert_eq!(schedule.next_due(), observed + StdDuration::from_secs(3600));
        assert!(!schedule.is_due(observed));
        assert!(schedule.is_due(observed + StdDuration::from_secs(3600)));

        // 间隔未变化时不重排。
        assert!(!schedule.observe(observed + StdDuration::from_secs(60), 1));

        // 清理完成后按完成时刻与当前间隔排下一次。
        let finished = observed + StdDuration::from_secs(3600);
        schedule.cleanup_finished(finished, 2);
        assert_eq!(
            schedule.next_due(),
            finished + StdDuration::from_secs(2 * 3600)
        );
    }
}
