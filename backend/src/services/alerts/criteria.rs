//! P0/P1 固定时间窗口判据。
//!
//! 所有函数只依赖调用方注入的当前时间与聚合数字，便于用固定时间验证阈值边界。

use chrono::{Duration, NaiveDateTime};
use serde_json::json;

use super::{AlertSignal, Severity, ratio_detail};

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
}
