//! 概览统计端点。
//!
//! 时区与本地日期换算由 `services::timezone` 提供；这里只查询统计口径并
//! 组装与前端契约对齐的响应字段。

use actix_web::{HttpResponse, web};
use chrono::{Duration as ChronoDuration, Utc};
use serde::Serialize;

use crate::api::AuthUser;
use crate::db::queries;
use crate::error::AppError;
use crate::services::timezone::{local_date, local_midnight_utc};
use crate::services::users;
use crate::state::AppState;

use super::isoformat;

// ------------------------------------------------------------------------- 统计

/// 今日汇总；字段与 `web/lib/types.ts` 的 `Stats.today` 对齐。
#[derive(Debug, Serialize)]
struct StatsToday {
    total: i64,
    success: i64,
}

/// 推送来源计数。
#[derive(Debug, Serialize)]
struct StatsSource {
    source: String,
    count: i64,
}

/// 近 7 日趋势点。
#[derive(Debug, Serialize)]
struct StatsTrendPoint {
    date: String,
    count: i64,
}

/// 最近失败记录。
#[derive(Debug, Serialize)]
struct StatsFailure {
    id: i64,
    hook_type: String,
    push_source: String,
    target: String,
    error_code: Option<String>,
    error_message: Option<String>,
    created_at: String,
}

/// 今日业务 delivery 统计。
#[derive(Debug, Serialize)]
struct StatsBusiness {
    total: i64,
    today_total: i64,
    delivered: i64,
    success: i64,
    partial: i64,
    failed: i64,
    waiting_token: i64,
    expired: i64,
    cancelled: i64,
    success_rate: f64,
}

/// 今日 leg/target 运维统计。
#[derive(Debug, Serialize)]
struct StatsOperations {
    legs_total: i64,
    legs_succeeded: i64,
    legs_failed: i64,
    legs_skipped: i64,
    targets_total: i64,
    targets_delivered: i64,
    targets_delivered_unconfirmed: i64,
    targets_failed: i64,
    targets_expired: i64,
    legs_success_rate: f64,
    targets_success_rate: f64,
    fallback_count: i64,
    fallback_succeeded: i64,
    fallback_rate: f64,
    unconfirmed_count: i64,
    unconfirmed_rate: f64,
}

/// 概览统计；字段与 `web/lib/types.ts` 的 `Stats` 对齐。
#[derive(Debug, Serialize)]
struct StatsView {
    scope: &'static str,
    today: StatsToday,
    success_rate: f64,
    by_source: Vec<StatsSource>,
    trend: Vec<StatsTrendPoint>,
    recent_failures: Vec<StatsFailure>,
    business: StatsBusiness,
    operations: StatsOperations,
}

/// `GET /api/stats`
pub(super) async fn get_stats(
    actor: AuthUser,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let admin_or_owner = users::is_admin_or_owner(&actor);
    let owner_user_id = if admin_or_owner { None } else { Some(actor.id) };
    let timezone = state.settings().timezone().to_string();

    let now = Utc::now().naive_utc();
    let today = local_date(&timezone, now);
    let start = local_midnight_utc(today, &timezone);
    let end = local_midnight_utc(today + ChronoDuration::days(1), &timezone);

    let recent_failures =
        queries::delivery_stats::recent_failures(&state.pool, owner_user_id, 5).await?;
    let by_source =
        queries::delivery_stats::push_source_counts_between(&state.pool, owner_user_id, start, end)
            .await?;
    let delivery_counts =
        queries::deliveries::status_counts_between(&state.pool, owner_user_id, start, end).await?;
    let leg_counts =
        queries::delivery_legs::status_counts_between(&state.pool, owner_user_id, start, end)
            .await?;
    let target_counts = queries::delivery_leg_targets::status_counts_between(
        &state.pool,
        owner_user_id,
        start,
        end,
    )
    .await?;

    let mut trend = Vec::with_capacity(7);
    for offset in (0..7).rev() {
        let day = today - ChronoDuration::days(offset);
        let day_start = local_midnight_utc(day, &timezone);
        let day_end = local_midnight_utc(day + ChronoDuration::days(1), &timezone);
        let count =
            queries::delivery_stats::count_between(&state.pool, owner_user_id, day_start, day_end)
                .await?
                .total;
        trend.push(StatsTrendPoint {
            date: day.format("%Y-%m-%d").to_string(),
            count,
        });
    }

    let sources: Vec<StatsSource> = by_source
        .into_iter()
        .map(|(source, count)| StatsSource { source, count })
        .collect();
    let failures: Vec<StatsFailure> = recent_failures
        .into_iter()
        .map(|row| StatsFailure {
            id: row.id,
            hook_type: row.hook_type,
            push_source: row.push_source,
            target: row.target,
            error_code: row.error_code,
            error_message: row.error_message,
            created_at: isoformat(row.created_at),
        })
        .collect();
    let business_denominator = delivery_counts.delivered
        + delivery_counts.partial
        + delivery_counts.failed
        + delivery_counts.expired;
    let business_rate = if business_denominator > 0 {
        (delivery_counts.delivered as f64 / business_denominator as f64 * 10_000.0).round()
            / 10_000.0
    } else {
        0.0
    };
    let legs_success_rate = if leg_counts.total > 0 {
        (leg_counts.succeeded as f64 / leg_counts.total as f64 * 10_000.0).round() / 10_000.0
    } else {
        0.0
    };
    let fallback_rate = if leg_counts.total > 0 {
        (leg_counts.fallback as f64 / leg_counts.total as f64 * 10_000.0).round() / 10_000.0
    } else {
        0.0
    };
    let delivered_with_unconfirmed = target_counts.delivered + target_counts.delivered_unconfirmed;
    let targets_success_rate = if target_counts.total > 0 {
        (delivered_with_unconfirmed as f64 / target_counts.total as f64 * 10_000.0).round()
            / 10_000.0
    } else {
        0.0
    };
    let unconfirmed_rate = if delivered_with_unconfirmed > 0 {
        (target_counts.delivered_unconfirmed as f64 / delivered_with_unconfirmed as f64 * 10_000.0)
            .round()
            / 10_000.0
    } else {
        0.0
    };

    Ok(HttpResponse::Ok().json(StatsView {
        scope: if admin_or_owner { "all" } else { "mine" },
        today: StatsToday {
            total: delivery_counts.total,
            success: delivery_counts.delivered,
        },
        success_rate: business_rate,
        by_source: sources,
        trend,
        recent_failures: failures,
        business: StatsBusiness {
            total: delivery_counts.total,
            today_total: delivery_counts.total,
            delivered: delivery_counts.delivered,
            success: delivery_counts.delivered,
            partial: delivery_counts.partial,
            failed: delivery_counts.failed,
            waiting_token: delivery_counts.waiting_token,
            expired: delivery_counts.expired,
            cancelled: delivery_counts.cancelled,
            success_rate: business_rate,
        },
        operations: StatsOperations {
            legs_total: leg_counts.total,
            legs_succeeded: leg_counts.succeeded,
            legs_failed: leg_counts.failed,
            legs_skipped: leg_counts.skipped,
            targets_total: target_counts.total,
            targets_delivered: target_counts.delivered,
            targets_delivered_unconfirmed: target_counts.delivered_unconfirmed,
            targets_failed: target_counts.failed,
            targets_expired: target_counts.expired,
            legs_success_rate,
            targets_success_rate,
            fallback_count: leg_counts.fallback,
            fallback_succeeded: leg_counts.fallback_succeeded,
            fallback_rate,
            unconfirmed_count: target_counts.delivered_unconfirmed,
            unconfirmed_rate,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// 断言序列化后的顶层字段集合，防止重命名漂移与前端契约脱节。
    fn assert_fields(value: &Value, expected: &[&str]) {
        let object = value.as_object().expect("响应必须是 JSON 对象");
        let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
        let mut expected: Vec<&str> = expected.to_vec();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn stats_view_matches_frontend_contract() {
        let stats = StatsView {
            scope: "mine",
            today: StatsToday {
                total: 1,
                success: 1,
            },
            success_rate: 1.0,
            by_source: vec![StatsSource {
                source: "订单".to_string(),
                count: 1,
            }],
            trend: vec![StatsTrendPoint {
                date: "2026-12-02".to_string(),
                count: 1,
            }],
            recent_failures: vec![StatsFailure {
                id: 1,
                hook_type: "wecom".to_string(),
                push_source: "监控".to_string(),
                target: "openid".to_string(),
                error_code: Some("500".to_string()),
                error_message: None,
                created_at: "2026-12-02T00:00:00".to_string(),
            }],
            business: StatsBusiness {
                total: 0,
                today_total: 0,
                delivered: 0,
                success: 0,
                partial: 0,
                failed: 0,
                waiting_token: 0,
                expired: 0,
                cancelled: 0,
                success_rate: 0.0,
            },
            operations: StatsOperations {
                legs_total: 0,
                legs_succeeded: 0,
                legs_failed: 0,
                legs_skipped: 0,
                targets_total: 0,
                targets_delivered: 0,
                targets_delivered_unconfirmed: 0,
                targets_failed: 0,
                targets_expired: 0,
                legs_success_rate: 0.0,
                targets_success_rate: 0.0,
                fallback_count: 0,
                fallback_succeeded: 0,
                fallback_rate: 0.0,
                unconfirmed_count: 0,
                unconfirmed_rate: 0.0,
            },
        };
        let value = serde_json::to_value(&stats).unwrap();
        assert_fields(
            &value,
            &[
                "scope",
                "today",
                "success_rate",
                "by_source",
                "trend",
                "recent_failures",
                "business",
                "operations",
            ],
        );
        assert_fields(&value["today"], &["total", "success"]);
        assert_fields(&value["by_source"][0], &["source", "count"]);
        assert_fields(&value["trend"][0], &["date", "count"]);
        assert_fields(
            &value["recent_failures"][0],
            &[
                "id",
                "hook_type",
                "push_source",
                "target",
                "error_code",
                "error_message",
                "created_at",
            ],
        );
        assert_fields(
            &value["business"],
            &[
                "total",
                "today_total",
                "delivered",
                "success",
                "partial",
                "failed",
                "waiting_token",
                "expired",
                "cancelled",
                "success_rate",
            ],
        );
        assert_fields(
            &value["operations"],
            &[
                "legs_total",
                "legs_succeeded",
                "legs_failed",
                "legs_skipped",
                "targets_total",
                "targets_delivered",
                "targets_delivered_unconfirmed",
                "targets_failed",
                "targets_expired",
                "legs_success_rate",
                "targets_success_rate",
                "fallback_count",
                "fallback_succeeded",
                "fallback_rate",
                "unconfirmed_count",
                "unconfirmed_rate",
            ],
        );
    }
}
