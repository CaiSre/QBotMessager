//! P0/P1 固定时间窗口判据。
//!
//! 所有函数只依赖调用方注入的当前时间与聚合数字，便于用固定时间验证阈值边界。

use chrono::{Duration, NaiveDateTime};
use serde_json::json;
use sqlx::{MySqlPool, QueryBuilder};

use super::{AlertSignal, Severity, ratio_detail};
use crate::error::AppError;

/// poller 连续无成功轮询的 P0 阈值。
pub const POLLER_STALL_SECONDS: i64 = 5 * 60;
/// 待补发积压的 P1 阈值。
pub const PENDING_BACKLOG_SECONDS: i64 = 30 * 60;
/// 失败率统计窗口。
pub const METRIC_WINDOW_SECONDS: i64 = 15 * 60;
/// delivery 失败率阈值（百分比）。
pub const DELIVERY_FAILURE_PERCENT: f64 = 20.0;
/// fallback 使用率阈值（百分比）。
pub const FALLBACK_RATE_PERCENT: f64 = 50.0;
/// 微信终态 target 样本下限。
pub const UNCONFIRMED_MIN_SAMPLES: i64 = 20;
/// 微信未确认比例阈值（百分比）。
pub const UNCONFIRMED_PERCENT: f64 = 10.0;
/// worker 心跳新鲜窗口。
pub const WORKER_HEARTBEAT_FRESH_SECONDS: i64 = 60;

/// 微信登录失效。
pub const TYPE_LOGIN_EXPIRED: &str = "wechat_login_expired";
/// poller 长时间无成功轮询。
pub const TYPE_POLLER_STALLED: &str = "wechat_poller_stalled";
/// 就绪检查失败。
pub const TYPE_READYZ_FAILED: &str = "readyz_failed";
/// worker 心跳缺失。
pub const TYPE_WORKER_HEARTBEAT_MISSING: &str = "worker_heartbeat_missing";
/// 微信待补发积压。
pub const TYPE_PENDING_BACKLOG: &str = "wechat_pending_backlog";
/// delivery 失败率过高。
pub const TYPE_DELIVERY_FAILURE_RATE: &str = "delivery_failure_rate";
/// fallback 使用率过高。
pub const TYPE_FALLBACK_RATE: &str = "fallback_rate";
/// 微信未确认送达比例异常。
pub const TYPE_UNCONFIRMED_RATIO: &str = "wechat_unconfirmed_ratio";

const MANAGED_TYPES: &[&str] = &[
    TYPE_LOGIN_EXPIRED,
    TYPE_POLLER_STALLED,
    TYPE_READYZ_FAILED,
    TYPE_WORKER_HEARTBEAT_MISSING,
    TYPE_PENDING_BACKLOG,
    TYPE_DELIVERY_FAILURE_RATE,
    TYPE_FALLBACK_RATE,
    TYPE_UNCONFIRMED_RATIO,
];

/// 是否为本模块自动维护的告警类型。
pub fn is_managed(alert_type: &str) -> bool {
    MANAGED_TYPES.contains(&alert_type)
}

/// 单个微信账号的健康输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WechatAccountHealth {
    /// 投递账号 ID。
    pub account_id: i64,
    /// 是否已返回 `-14`。
    pub login_expired: bool,
    /// 是否仍在正常轮询状态。
    pub polling: bool,
    /// 最近成功轮询时间。
    pub last_success_at: Option<NaiveDateTime>,
    /// 账号创建时间；从未成功时作为 stall 起点。
    pub created_at: NaiveDateTime,
}

/// 一次告警评估所需的聚合快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertSnapshot {
    /// 数据库健康检查结果。
    pub database_ok: bool,
    /// 期望存在的 worker 数。
    pub expected_workers: usize,
    /// 心跳仍在新鲜窗口内的 worker 数。
    pub alive_workers: usize,
    /// 微信账号健康。
    pub wechat_accounts: Vec<WechatAccountHealth>,
    /// 最老活跃待补发时间。
    pub oldest_pending_at: Option<NaiveDateTime>,
    /// 15 分钟窗口内终结的 delivery 数。
    pub terminal_deliveries: i64,
    /// 15 分钟窗口内未完全成功的 delivery 数。
    pub failed_deliveries: i64,
    /// 15 分钟窗口内实际使用 fallback 的 delivery 数。
    pub fallback_deliveries: i64,
    /// 15 分钟窗口内终结的微信 target 数。
    pub wechat_terminal_targets: i64,
    /// 15 分钟窗口内终结的微信未确认送达 target 数。
    pub wechat_unconfirmed_targets: i64,
}

impl Default for AlertSnapshot {
    fn default() -> Self {
        Self {
            database_ok: true,
            expected_workers: 0,
            alive_workers: 0,
            wechat_accounts: Vec::new(),
            oldest_pending_at: None,
            terminal_deliveries: 0,
            failed_deliveries: 0,
            fallback_deliveries: 0,
            wechat_terminal_targets: 0,
            wechat_unconfirmed_targets: 0,
        }
    }
}

/// 用固定快照生成全部 P0/P1 告警。
pub fn evaluate_snapshot(snapshot: &AlertSnapshot, now: NaiveDateTime) -> Vec<AlertSignal> {
    let mut signals = Vec::new();
    for account in &snapshot.wechat_accounts {
        if account.login_expired {
            signals.push(login_expired(account.account_id));
        } else if account.polling
            && let Some(signal) = poller_stalled(
                account.account_id,
                account.last_success_at,
                account.created_at,
                now,
            )
        {
            signals.push(signal);
        }
    }
    signals.extend(readyz_failed(snapshot.database_ok));
    signals.extend(worker_heartbeat_missing(
        snapshot.expected_workers,
        snapshot.alive_workers,
    ));
    signals.extend(pending_backlog(snapshot.oldest_pending_at, now));
    signals.extend(delivery_failure_rate(
        snapshot.failed_deliveries,
        snapshot.terminal_deliveries,
    ));
    signals.extend(fallback_rate(
        snapshot.fallback_deliveries,
        snapshot.terminal_deliveries,
    ));
    signals.extend(unconfirmed_ratio(
        snapshot.wechat_terminal_targets,
        snapshot.wechat_unconfirmed_targets,
    ));
    signals.sort_by(|left, right| left.dedupe_key.cmp(&right.dedupe_key));
    signals
}

/// 从数据库读取固定窗口聚合；数据库正常返回时 `database_ok` 为 true。
pub async fn collect_snapshot(
    pool: &MySqlPool,
    expected_workers: &[String],
    now: NaiveDateTime,
) -> Result<AlertSnapshot, AppError> {
    let accounts = sqlx::query_as::<_, (i64, String, Option<NaiveDateTime>, NaiveDateTime)>(
        "SELECT w.delivery_account_id, w.login_state, w.last_success_poll_at, w.created_at \
         FROM wechat_ilink_accounts w \
         JOIN delivery_accounts a ON a.id = w.delivery_account_id \
         WHERE a.enabled = TRUE AND w.login_state IN ('active', 'login_expired')",
    )
    .fetch_all(pool)
    .await?;
    let wechat_accounts = accounts
        .into_iter()
        .map(
            |(account_id, login_state, last_success_at, created_at)| WechatAccountHealth {
                account_id,
                login_expired: login_state == "login_expired",
                polling: login_state == "active",
                last_success_at,
                created_at,
            },
        )
        .collect();

    let alive_workers = if expected_workers.is_empty() {
        0
    } else {
        let mut query = QueryBuilder::<sqlx::MySql>::new(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM workers WHERE id IN (",
        );
        {
            let mut separated = query.separated(", ");
            for name in expected_workers {
                separated.push_bind(name.as_str());
            }
        }
        query
            .push(") AND last_seen >= ")
            .push_bind(now - Duration::seconds(WORKER_HEARTBEAT_FRESH_SECONDS));
        query.build_query_scalar::<i64>().fetch_one(pool).await?
    };

    let oldest_pending_at = sqlx::query_scalar(
        "SELECT MIN(original_created_at) FROM wechat_pending_outbox \
         WHERE status NOT IN ('replayed', 'delivered', 'expired', 'cancelled')",
    )
    .fetch_one(pool)
    .await?;

    let window_start = now - Duration::seconds(METRIC_WINDOW_SECONDS);
    let (terminal_deliveries, failed_deliveries) = sqlx::query_as::<_, (i64, i64)>(
        "SELECT CAST(COUNT(*) AS SIGNED), \
                CAST(COALESCE(SUM(CASE WHEN status IN ('failed', 'partial', 'expired') \
                                      THEN 1 ELSE 0 END), 0) AS SIGNED) \
         FROM deliveries \
         WHERE completed_at >= ? \
           AND status IN ('delivered', 'partial', 'failed', 'expired')",
    )
    .bind(window_start)
    .fetch_one(pool)
    .await?;
    let fallback_deliveries = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM deliveries d \
         WHERE d.completed_at >= ? \
           AND d.status IN ('delivered', 'partial', 'failed', 'expired') \
           AND EXISTS (SELECT 1 FROM delivery_legs l \
                       WHERE l.delivery_id = d.id AND l.leg_role = 'fallback' \
                         AND l.status <> 'not_needed')",
    )
    .bind(window_start)
    .fetch_one(pool)
    .await?;
    let (wechat_terminal_targets, wechat_unconfirmed_targets) = sqlx::query_as::<_, (i64, i64)>(
        "SELECT CAST(COUNT(*) AS SIGNED), \
                    CAST(COALESCE(SUM(CASE WHEN t.status = 'delivered_unconfirmed' \
                                          THEN 1 ELSE 0 END), 0) AS SIGNED) \
             FROM delivery_leg_targets t \
             JOIN delivery_legs l ON l.id = t.delivery_leg_id \
             WHERE l.provider = 'wechat_ilink' AND t.completed_at >= ? \
               AND t.status IN ('delivered', 'delivered_unconfirmed', 'failed', \
                                'cancelled', 'expired')",
    )
    .bind(window_start)
    .fetch_one(pool)
    .await?;

    Ok(AlertSnapshot {
        database_ok: true,
        expected_workers: expected_workers.len(),
        alive_workers: usize::try_from(alive_workers).unwrap_or(0),
        wechat_accounts,
        oldest_pending_at,
        terminal_deliveries,
        failed_deliveries,
        fallback_deliveries,
        wechat_terminal_targets,
        wechat_unconfirmed_targets,
    })
}

/// 微信账号登录失效，P0。
pub fn login_expired(account_id: i64) -> AlertSignal {
    AlertSignal::new(
        Severity::P0,
        TYPE_LOGIN_EXPIRED,
        format!("{TYPE_LOGIN_EXPIRED}:{account_id}"),
        "微信账号登录失效",
        format!("投递账号 {account_id} 返回 -14，已停止轮询和主动发送。"),
        Some(json!({"delivery_account_id": account_id})),
    )
}

/// 连续 5 分钟没有成功轮询，P0。
pub fn poller_stalled(
    account_id: i64,
    last_success_at: Option<NaiveDateTime>,
    started_at: NaiveDateTime,
    now: NaiveDateTime,
) -> Option<AlertSignal> {
    let since = last_success_at.unwrap_or(started_at);
    if now - since < Duration::seconds(POLLER_STALL_SECONDS) {
        return None;
    }
    Some(AlertSignal::new(
        Severity::P0,
        TYPE_POLLER_STALLED,
        format!("{TYPE_POLLER_STALLED}:{account_id}"),
        "微信 poller 长时间无成功轮询",
        format!(
            "投递账号 {account_id} 已超过 5 分钟没有成功轮询；QQ 推送与就绪检查不受该 poller 影响。"
        ),
        Some(json!({
            "delivery_account_id": account_id,
            "last_success_at": last_success_at,
            "started_at": started_at,
        })),
    ))
}

/// 数据库不健康导致 readyz 失败，P0。
pub fn readyz_failed(database_ok: bool) -> Option<AlertSignal> {
    if database_ok {
        return None;
    }
    Some(AlertSignal::new(
        Severity::P0,
        TYPE_READYZ_FAILED,
        TYPE_READYZ_FAILED,
        "服务就绪检查失败",
        "数据库健康检查失败，/readyz 当前不可用。",
        Some(json!({"database_ok": false})),
    ))
}

/// worker 心跳数量不足，P0。
pub fn worker_heartbeat_missing(expected: usize, alive: usize) -> Option<AlertSignal> {
    if expected == 0 || alive >= expected {
        return None;
    }
    Some(AlertSignal::new(
        Severity::P0,
        TYPE_WORKER_HEARTBEAT_MISSING,
        TYPE_WORKER_HEARTBEAT_MISSING,
        "推送 worker 心跳缺失",
        format!("期望 {expected} 个 worker 心跳，当前仅 {alive} 个在新鲜窗口内。"),
        Some(json!({"expected": expected, "alive": alive})),
    ))
}

/// 最老微信待补发超过 30 分钟，P1。
pub fn pending_backlog(
    oldest_pending_at: Option<NaiveDateTime>,
    now: NaiveDateTime,
) -> Option<AlertSignal> {
    let oldest = oldest_pending_at?;
    if now - oldest <= Duration::seconds(PENDING_BACKLOG_SECONDS) {
        return None;
    }
    Some(AlertSignal::new(
        Severity::P1,
        TYPE_PENDING_BACKLOG,
        TYPE_PENDING_BACKLOG,
        "微信待补发消息积压",
        "存在超过 30 分钟仍未恢复上下文的微信待补发消息。",
        Some(json!({"oldest_pending_at": oldest})),
    ))
}

/// 15 分钟 delivery 失败率超过 20%，P1。
pub fn delivery_failure_rate(failed: i64, terminal: i64) -> Option<AlertSignal> {
    if terminal <= 0 || !exceeds(failed, terminal, DELIVERY_FAILURE_PERCENT) {
        return None;
    }
    Some(AlertSignal::new(
        Severity::P1,
        TYPE_DELIVERY_FAILURE_RATE,
        TYPE_DELIVERY_FAILURE_RATE,
        "delivery 失败率过高",
        format!(
            "最近 15 分钟 terminal delivery 失败率为 {:.1}%，超过 20%。",
            percent(failed, terminal)
        ),
        ratio_detail(failed, terminal, DELIVERY_FAILURE_PERCENT),
    ))
}

/// 15 分钟 fallback 使用率超过 50%，P1。
pub fn fallback_rate(fallback_deliveries: i64, terminal_deliveries: i64) -> Option<AlertSignal> {
    if terminal_deliveries <= 0
        || !exceeds(
            fallback_deliveries,
            terminal_deliveries,
            FALLBACK_RATE_PERCENT,
        )
    {
        return None;
    }
    Some(AlertSignal::new(
        Severity::P1,
        TYPE_FALLBACK_RATE,
        TYPE_FALLBACK_RATE,
        "fallback 使用率过高",
        format!(
            "最近 15 分钟有 {:.1}% 的 terminal delivery 使用 fallback，超过 50%。",
            percent(fallback_deliveries, terminal_deliveries)
        ),
        ratio_detail(
            fallback_deliveries,
            terminal_deliveries,
            FALLBACK_RATE_PERCENT,
        ),
    ))
}

/// 最近 15 分钟至少 20 个微信终态 target 且未确认比例超过 10%，P1。
pub fn unconfirmed_ratio(terminal: i64, unconfirmed: i64) -> Option<AlertSignal> {
    if terminal < UNCONFIRMED_MIN_SAMPLES || !exceeds(unconfirmed, terminal, UNCONFIRMED_PERCENT) {
        return None;
    }
    Some(AlertSignal::new(
        Severity::P1,
        TYPE_UNCONFIRMED_RATIO,
        TYPE_UNCONFIRMED_RATIO,
        "微信未确认送达比例异常",
        format!(
            "最近 15 分钟微信终态 target 为 {terminal} 个，其中未确认送达占比 {:.1}%，超过 10%。",
            percent(unconfirmed, terminal)
        ),
        ratio_detail(unconfirmed, terminal, UNCONFIRMED_PERCENT),
    ))
}

fn percent(numerator: i64, denominator: i64) -> f64 {
    numerator as f64 * 100.0 / denominator as f64
}

fn exceeds(numerator: i64, denominator: i64, threshold_percent: f64) -> bool {
    denominator > 0 && percent(numerator, denominator) > threshold_percent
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

    #[test]
    fn login_and_readiness_failures_are_p0() {
        assert_eq!(login_expired(7).severity, Severity::P0);
        assert!(readyz_failed(false).is_some());
        assert!(readyz_failed(true).is_none());
        assert!(worker_heartbeat_missing(2, 1).is_some());
        assert!(worker_heartbeat_missing(2, 2).is_none());
        assert!(worker_heartbeat_missing(0, 0).is_none());
    }

    #[test]
    fn poller_stall_triggers_at_five_minutes_not_before() {
        let started = at(10, 0);
        assert!(poller_stalled(1, None, started, at(10, 4)).is_none());
        assert!(poller_stalled(1, None, started, at(10, 5)).is_some());
        assert!(
            poller_stalled(1, Some(at(10, 4)), started, at(10, 8)).is_none(),
            "应以最近成功时间为起点"
        );
        assert!(
            poller_stalled(1, Some(at(10, 4)), started, at(10, 9)).is_some(),
            "最近成功恰好 5 分钟前触发"
        );
    }

    #[test]
    fn pending_backlog_uses_strict_thirty_minute_boundary() {
        let now = at(10, 30);
        assert!(
            pending_backlog(Some(at(10, 0)), now).is_none(),
            "等于 30 分钟不触发"
        );
        assert!(
            pending_backlog(Some(at(9, 59)), now).is_some(),
            "超过 30 分钟触发"
        );
        assert!(pending_backlog(None, now).is_none());
    }

    #[test]
    fn ratio_thresholds_are_strict_and_sample_minimum_inclusive() {
        assert!(delivery_failure_rate(20, 100).is_none(), "等于 20% 不触发");
        assert!(delivery_failure_rate(21, 100).is_some(), "超过 20% 触发");
        assert!(fallback_rate(50, 100).is_none(), "等于 50% 不触发");
        assert!(fallback_rate(51, 100).is_some(), "超过 50% 触发");
        assert!(unconfirmed_ratio(19, 19).is_none(), "样本不足 20 不触发");
        assert!(
            unconfirmed_ratio(20, 2).is_none(),
            "等于 10% 且样本达到 20 不触发"
        );
        assert!(unconfirmed_ratio(20, 3).is_some(), "超过 10% 触发");
    }

    #[test]
    fn managed_types_cover_all_generated_alerts() {
        for signal in [
            login_expired(1),
            poller_stalled(1, None, at(10, 0), at(10, 5)).unwrap(),
            readyz_failed(false).unwrap(),
            worker_heartbeat_missing(1, 0).unwrap(),
            pending_backlog(Some(at(9, 0)), at(10, 0)).unwrap(),
            delivery_failure_rate(3, 10).unwrap(),
            fallback_rate(3, 4).unwrap(),
            unconfirmed_ratio(20, 3).unwrap(),
        ] {
            assert!(is_managed(&signal.alert_type), "{}", signal.alert_type);
        }
        assert!(!is_managed("manual_alert"));
    }

    #[test]
    fn snapshot_evaluation_combines_all_fixed_windows() {
        let now = at(10, 30);
        let account = WechatAccountHealth {
            account_id: 9,
            login_expired: false,
            polling: true,
            last_success_at: Some(at(10, 26)),
            created_at: at(9, 0),
        };
        let mut snapshot = AlertSnapshot {
            expected_workers: 1,
            alive_workers: 1,
            wechat_accounts: vec![account.clone()],
            oldest_pending_at: Some(at(10, 0)),
            terminal_deliveries: 100,
            failed_deliveries: 20,
            fallback_deliveries: 50,
            wechat_terminal_targets: 20,
            wechat_unconfirmed_targets: 2,
            ..AlertSnapshot::default()
        };
        assert!(evaluate_snapshot(&snapshot, now).is_empty());

        snapshot.oldest_pending_at = Some(at(9, 59));
        snapshot.failed_deliveries = 21;
        snapshot.fallback_deliveries = 51;
        snapshot.wechat_unconfirmed_targets = 3;
        let signals = evaluate_snapshot(&snapshot, now);
        let types = signals
            .iter()
            .map(|signal| signal.alert_type.as_str())
            .collect::<Vec<_>>();
        assert!(types.contains(&TYPE_PENDING_BACKLOG));
        assert!(types.contains(&TYPE_DELIVERY_FAILURE_RATE));
        assert!(types.contains(&TYPE_FALLBACK_RATE));
        assert!(types.contains(&TYPE_UNCONFIRMED_RATIO));

        snapshot.wechat_accounts = vec![
            WechatAccountHealth {
                last_success_at: Some(at(10, 25)),
                ..account.clone()
            },
            WechatAccountHealth {
                account_id: 10,
                login_expired: true,
                polling: false,
                last_success_at: None,
                created_at: at(9, 0),
            },
        ];
        snapshot.database_ok = false;
        snapshot.expected_workers = 2;
        snapshot.alive_workers = 1;
        let signals = evaluate_snapshot(&snapshot, now);
        let types = signals
            .iter()
            .map(|signal| signal.alert_type.as_str())
            .collect::<Vec<_>>();
        assert!(types.contains(&TYPE_POLLER_STALLED));
        assert!(types.contains(&TYPE_LOGIN_EXPIRED));
        assert!(types.contains(&TYPE_READYZ_FAILED));
        assert!(types.contains(&TYPE_WORKER_HEARTBEAT_MISSING));
    }
}
