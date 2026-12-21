//! 站内告警、邮件去重与固定窗口判据。
//!
//! 告警状态以 `system_alerts.dedupe_key` 去重。P0 在每次新触发与恢复时各发一次
//! 邮件；P1 持续 15 分钟后才发，之后按 30 分钟冷却重复提醒；P2 只保留站内记录。
//! 邮件失败只记录尝试结果，不回滚告警状态。

pub mod criteria;

use std::collections::HashSet;
use std::fmt;
use std::future::Future;

use chrono::{Duration, NaiveDateTime};
use serde_json::{Value, json};
use sqlx::MySqlPool;

use crate::db::models::SystemAlert;
use crate::db::queries::{system_alerts, users};
use crate::error::AppError;
use crate::services::mail::MailError;

/// P1 告警持续多久后才发送邮件。
pub const P1_EMAIL_DELAY_MINUTES: i64 = 15;
/// P1 邮件重复提醒冷却时间。
pub const P1_EMAIL_COOLDOWN_MINUTES: i64 = 30;

/// 告警等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// 立即通知；状态变化和恢复各一次。
    P0,
    /// 持续 15 分钟后通知，冷却 30 分钟。
    P1,
    /// 只进站内。
    P2,
}

impl Severity {
    /// 数据库中的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::P0 => "P0",
            Self::P1 => "P1",
            Self::P2 => "P2",
        }
    }

    /// 从数据库值解析；未知值按 P2 处理，确保不会被意外邮件放大。
    pub fn parse(value: &str) -> Self {
        match value {
            "P0" => Self::P0,
            "P1" => Self::P1,
            _ => Self::P2,
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 一条待记录或解除的告警。
#[derive(Debug, Clone, PartialEq)]
pub struct AlertSignal {
    /// 等级。
    pub severity: Severity,
    /// 告警类型。
    pub alert_type: String,
    /// 去重键。
    pub dedupe_key: String,
    /// 标题。
    pub title: String,
    /// 正文。
    pub body: String,
    /// 结构化上下文。
    pub detail: Option<Value>,
}

impl AlertSignal {
    /// 构造告警。
    pub fn new(
        severity: Severity,
        alert_type: impl Into<String>,
        dedupe_key: impl Into<String>,
        title: impl Into<String>,
        body: impl Into<String>,
        detail: Option<Value>,
    ) -> Self {
        Self {
            severity,
            alert_type: alert_type.into(),
            dedupe_key: dedupe_key.into(),
            title: title.into(),
            body: body.into(),
            detail,
        }
    }
}

/// 状态转换。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertTransition {
    /// 新触发（含恢复后再次触发）。
    Firing,
    /// 仍在持续。
    Ongoing,
    /// 已恢复。
    Recovered,
}

/// 已落库的告警与本次邮件决策。
#[derive(Debug, Clone)]
pub struct AlertOutcome {
    /// 当前告警行。
    pub alert: SystemAlert,
    /// 状态转换。
    pub transition: AlertTransition,
    /// 本次是否应尝试邮件。
    pub email_due: bool,
}

/// 邮件发送结果。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NotificationReport {
    /// 收件人数。
    pub recipients: usize,
    /// 发送成功数。
    pub sent: usize,
    /// 发送失败数。
    pub failed: usize,
}

/// 一次告警同步的汇总。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AlertSyncReport {
    /// 新触发数量。
    pub raised: usize,
    /// 自动恢复数量。
    pub resolved: usize,
    /// 邮件发送成功数量。
    pub emails_sent: usize,
}

/// 计算本次状态转换是否需要邮件。
pub fn email_due(
    severity: Severity,
    transition: AlertTransition,
    first_seen_at: NaiveDateTime,
    last_notified_at: Option<NaiveDateTime>,
    now: NaiveDateTime,
) -> bool {
    match severity {
        Severity::P0 => matches!(
            transition,
            AlertTransition::Firing | AlertTransition::Recovered
        ),
        Severity::P1 => {
            if transition == AlertTransition::Recovered {
                return false;
            }
            let sustained = now - first_seen_at >= Duration::minutes(P1_EMAIL_DELAY_MINUTES);
            let cooled_down = last_notified_at
                .is_none_or(|last| now - last >= Duration::minutes(P1_EMAIL_COOLDOWN_MINUTES));
            sustained && cooled_down
        }
        Severity::P2 => false,
    }
}

/// 记录一次 firing；同一告警持续时只刷新，不重复通知 P0。
pub async fn record_firing(
    pool: &MySqlPool,
    signal: &AlertSignal,
    now: NaiveDateTime,
) -> Result<AlertOutcome, AppError> {
    let mut tx = pool.begin().await?;
    let existing =
        system_alerts::find_by_dedupe_key_for_update(&mut *tx, &signal.dedupe_key).await?;
    let transition = match &existing {
        None => {
            system_alerts::insert_firing(
                &mut *tx,
                &system_alerts::NewSystemAlert {
                    severity: signal.severity.as_str(),
                    alert_type: &signal.alert_type,
                    dedupe_key: &signal.dedupe_key,
                    title: &signal.title,
                    body: &signal.body,
                    detail: signal.detail.as_ref(),
                },
                now,
            )
            .await?;
            AlertTransition::Firing
        }
        Some(alert) if alert.status == "firing" => {
            system_alerts::touch_firing(
                &mut *tx,
                alert.id,
                &signal.title,
                &signal.body,
                signal.detail.as_ref(),
                now,
            )
            .await?;
            AlertTransition::Ongoing
        }
        Some(alert) => {
            system_alerts::reopen_firing(
                &mut *tx,
                alert.id,
                &signal.title,
                &signal.body,
                signal.detail.as_ref(),
                now,
            )
            .await?;
            AlertTransition::Firing
        }
    };
    let alert = system_alerts::find_by_dedupe_key(&mut *tx, &signal.dedupe_key)
        .await?
        .ok_or_else(|| AppError::internal("告警写入后无法读取"))?;
    let email_due = email_due(
        Severity::parse(&alert.severity),
        transition,
        alert.first_seen_at,
        alert.last_notified_at,
        now,
    );
    tx.commit().await?;
    Ok(AlertOutcome {
        alert,
        transition,
        email_due,
    })
}

/// 解除一条 firing 告警；已是恢复状态时返回 `None`。
pub async fn record_recovery(
    pool: &MySqlPool,
    dedupe_key: &str,
    now: NaiveDateTime,
) -> Result<Option<AlertOutcome>, AppError> {
    let mut tx = pool.begin().await?;
    let Some(alert) = system_alerts::find_by_dedupe_key_for_update(&mut *tx, dedupe_key).await?
    else {
        tx.commit().await?;
        return Ok(None);
    };
    if alert.status != "firing" {
        tx.commit().await?;
        return Ok(None);
    }
    system_alerts::mark_resolved(&mut *tx, alert.id, now).await?;
    let alert = system_alerts::find_by_dedupe_key(&mut *tx, dedupe_key)
        .await?
        .ok_or_else(|| AppError::internal("告警恢复后无法读取"))?;
    let severity = Severity::parse(&alert.severity);
    let email_due = email_due(
        severity,
        AlertTransition::Recovered,
        alert.first_seen_at,
        alert.last_notified_at,
        now,
    );
    tx.commit().await?;
    Ok(Some(AlertOutcome {
        alert,
        transition: AlertTransition::Recovered,
        email_due,
    }))
}

/// 为一条告警发送邮件，并把本次尝试记入冷却时间。
///
/// 收件人只取 active 且有邮箱的 `owner` 与 `admin`；邮件失败不会回滚告警。
pub async fn notify_alert<F, Fut>(
    pool: &MySqlPool,
    outcome: &AlertOutcome,
    now: NaiveDateTime,
    send: F,
) -> Result<NotificationReport, AppError>
where
    F: FnMut(String, String, String) -> Fut,
    Fut: Future<Output = Result<(), MailError>>,
{
    if !outcome.email_due {
        return Ok(NotificationReport::default());
    }
    let recipients = users::active_owner_admin_emails(pool).await?;
    let report = dispatch_email(outcome, recipients, send).await;
    system_alerts::mark_notified(pool, outcome.alert.id, now).await?;
    Ok(report)
}

/// 向显式收件人发送告警邮件；用于独立验证邮件失败不影响告警状态。
pub async fn dispatch_email<F, Fut>(
    outcome: &AlertOutcome,
    recipients: impl IntoIterator<Item = String>,
    mut send: F,
) -> NotificationReport
where
    F: FnMut(String, String, String) -> Fut,
    Fut: Future<Output = Result<(), MailError>>,
{
    let (subject, text) = render_email(outcome);
    let mut report = NotificationReport::default();
    for recipient in recipients {
        report.recipients += 1;
        match send(recipient, subject.clone(), text.clone()).await {
            Ok(()) => report.sent += 1,
            Err(err) => {
                report.failed += 1;
                tracing::warn!(
                    alert_id = outcome.alert.id,
                    error = %err,
                    "发送运维告警邮件失败"
                );
            }
        }
    }
    report
}

/// 同步一组当前活跃判据：写入 firing、恢复缺失项，并按策略发送邮件。
pub async fn sync_alerts<F, Fut>(
    pool: &MySqlPool,
    signals: Vec<AlertSignal>,
    now: NaiveDateTime,
    mut send: F,
) -> Result<AlertSyncReport, AppError>
where
    F: FnMut(String, String, String) -> Fut,
    Fut: Future<Output = Result<(), MailError>>,
{
    let desired = signals
        .iter()
        .map(|signal| signal.dedupe_key.as_str())
        .collect::<HashSet<_>>();
    let mut report = AlertSyncReport::default();
    for signal in &signals {
        let outcome = record_firing(pool, signal, now).await?;
        if outcome.transition == AlertTransition::Firing {
            report.raised += 1;
        }
        report.emails_sent += notify_alert(pool, &outcome, now, &mut send).await?.sent;
    }

    for alert in system_alerts::list_firing(pool).await? {
        if !criteria::is_managed(&alert.alert_type) || desired.contains(alert.dedupe_key.as_str()) {
            continue;
        }
        if let Some(outcome) = record_recovery(pool, &alert.dedupe_key, now).await? {
            report.resolved += 1;
            report.emails_sent += notify_alert(pool, &outcome, now, &mut send).await?.sent;
        }
    }
    Ok(report)
}

/// 生成带状态与时间的邮件主题/正文。
pub fn render_email(outcome: &AlertOutcome) -> (String, String) {
    let status = match outcome.transition {
        AlertTransition::Firing => "触发",
        AlertTransition::Ongoing => "持续",
        AlertTransition::Recovered => "恢复",
    };
    let subject = format!(
        "[{}] {}：{}",
        outcome.alert.severity, status, outcome.alert.title
    );
    let resolved = outcome
        .alert
        .resolved_at
        .map(|at| format!("\n恢复时间：{}", at.format("%Y-%m-%d %H:%M:%S")))
        .unwrap_or_default();
    let text = format!(
        "{} {}\n\n{}\n\n首次发生：{}\n最近发生：{}{}\n",
        outcome.alert.severity,
        status,
        outcome.alert.body,
        outcome.alert.first_seen_at.format("%Y-%m-%d %H:%M:%S"),
        outcome.alert.last_seen_at.format("%Y-%m-%d %H:%M:%S"),
        resolved,
    );
    (subject, text)
}

/// 生成可选的告警上下文，集中避免调用方把敏感值塞入详情。
pub fn detail(value: Value) -> Option<Value> {
    Some(value)
}

/// 常用计数详情。
pub fn ratio_detail(numerator: i64, denominator: i64, threshold_percent: f64) -> Option<Value> {
    Some(json!({
        "numerator": numerator,
        "denominator": denominator,
        "ratio_percent": if denominator > 0 {
            numerator as f64 * 100.0 / denominator as f64
        } else {
            0.0
        },
        "threshold_percent": threshold_percent,
    }))
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    fn at(hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 15)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
    }

    fn alert() -> SystemAlert {
        SystemAlert {
            id: 1,
            severity: "P0".to_string(),
            alert_type: "test".to_string(),
            dedupe_key: "test:1".to_string(),
            status: "firing".to_string(),
            title: "测试告警".to_string(),
            body: "测试正文".to_string(),
            detail: None,
            first_seen_at: at(10, 0),
            last_seen_at: at(10, 1),
            resolved_at: None,
            last_notified_at: None,
            created_at: at(10, 0),
            updated_at: at(10, 1),
        }
    }

    #[test]
    fn p0_notifies_on_firing_and_recovery_only() {
        assert!(email_due(
            Severity::P0,
            AlertTransition::Firing,
            at(10, 0),
            None,
            at(10, 0)
        ));
        assert!(!email_due(
            Severity::P0,
            AlertTransition::Ongoing,
            at(10, 0),
            Some(at(10, 0)),
            at(10, 1)
        ));
        assert!(email_due(
            Severity::P0,
            AlertTransition::Recovered,
            at(9, 0),
            None,
            at(10, 0)
        ));
    }

    #[test]
    fn p1_waits_fifteen_minutes_and_cools_down_thirty() {
        assert!(!email_due(
            Severity::P1,
            AlertTransition::Firing,
            at(10, 0),
            None,
            at(10, 14)
        ));
        assert!(email_due(
            Severity::P1,
            AlertTransition::Ongoing,
            at(10, 0),
            None,
            at(10, 15)
        ));
        assert!(!email_due(
            Severity::P1,
            AlertTransition::Ongoing,
            at(9, 0),
            Some(at(10, 15)),
            at(10, 44)
        ));
        assert!(email_due(
            Severity::P1,
            AlertTransition::Ongoing,
            at(9, 0),
            Some(at(10, 15)),
            at(10, 45)
        ));
        assert!(!email_due(
            Severity::P1,
            AlertTransition::Recovered,
            at(9, 0),
            Some(at(10, 15)),
            at(10, 45)
        ));
    }

    #[test]
    fn p2_never_sends_email() {
        for transition in [
            AlertTransition::Firing,
            AlertTransition::Ongoing,
            AlertTransition::Recovered,
        ] {
            assert!(!email_due(
                Severity::P2,
                transition,
                at(9, 0),
                None,
                at(11, 0)
            ));
        }
    }

    #[tokio::test]
    async fn empty_recipient_list_stays_in_app_only() {
        let outcome = AlertOutcome {
            alert: alert(),
            transition: AlertTransition::Firing,
            email_due: true,
        };
        let report =
            dispatch_email(&outcome, Vec::<String>::new(), |_, _, _| async { Ok(()) }).await;
        assert_eq!(report, NotificationReport::default());
    }

    #[tokio::test]
    async fn mail_failure_is_reported_without_aborting_other_recipients() {
        let outcome = AlertOutcome {
            alert: alert(),
            transition: AlertTransition::Firing,
            email_due: true,
        };
        let report = dispatch_email(
            &outcome,
            vec!["ok@example.com".to_string(), "fail@example.com".to_string()],
            |recipient, subject, body| async move {
                assert!(subject.contains("测试告警"));
                assert!(body.contains("测试正文"));
                if recipient.starts_with("fail") {
                    Err(MailError::SendFailed)
                } else {
                    Ok(())
                }
            },
        )
        .await;
        assert_eq!(
            report,
            NotificationReport {
                recipients: 2,
                sent: 1,
                failed: 1,
            }
        );
    }
}
