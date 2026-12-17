use super::{Executor, MySql, NaiveDateTime, Row};

/// 时间窗口内已尝试 target 的汇总。
#[derive(Debug, Clone, Default)]
pub struct DeliveryStatsCounts {
    /// 已尝试 target 数。
    pub total: i64,
    /// 成功 target 数。
    pub success: i64,
}

/// 最近失败 target 的视图行。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RecentFailure {
    /// target 主键。
    pub id: i64,
    /// delivery 钩子类型。
    pub hook_type: String,
    /// delivery 推送来源。
    pub push_source: String,
    /// target 展示文本。
    pub target: String,
    /// 错误码。
    pub error_code: Option<String>,
    /// 错误信息。
    pub error_message: Option<String>,
    /// 完成时间；无完成时间时取创建时间。
    pub created_at: NaiveDateTime,
}

/// 统计时间窗口内已尝试 target 的总数与成功数。
///
/// 窗口按完成时间（缺失时回退 `updated_at`）计算，仅包含 `attempts > 0`
/// 的 target，避免把尚未发送或未尝试的阻断目标计入成功率。
pub async fn count_between<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    start: NaiveDateTime,
    end: NaiveDateTime,
) -> Result<DeliveryStatsCounts, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let row = sqlx::query(
        "SELECT CAST(COUNT(*) AS SIGNED) AS total, \
         COALESCE(\
           CAST(SUM(t.status IN ('delivered', 'delivered_unconfirmed')) AS SIGNED), 0\
         ) AS success \
         FROM delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id \
         WHERE COALESCE(t.completed_at, t.updated_at) >= ? \
           AND COALESCE(t.completed_at, t.updated_at) < ? \
           AND t.attempts > 0 \
           AND (? IS NULL OR d.owner_user_id = ?)",
    )
    .bind(start)
    .bind(end)
    .bind(owner_user_id)
    .bind(owner_user_id)
    .fetch_one(executor)
    .await?;
    Ok(DeliveryStatsCounts {
        total: row.try_get("total")?,
        success: row.try_get("success")?,
    })
}

/// 按 delivery 推送来源统计时间窗口内已尝试的 target 数。
pub async fn push_source_counts_between<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    start: NaiveDateTime,
    end: NaiveDateTime,
) -> Result<Vec<(String, i64)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as(
        "SELECT d.push_source, CAST(COUNT(*) AS SIGNED) \
         FROM delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id \
         WHERE COALESCE(t.completed_at, t.updated_at) >= ? \
           AND COALESCE(t.completed_at, t.updated_at) < ? \
           AND t.attempts > 0 \
           AND (? IS NULL OR d.owner_user_id = ?) \
         GROUP BY d.push_source ORDER BY COUNT(*) DESC",
    )
    .bind(start)
    .bind(end)
    .bind(owner_user_id)
    .bind(owner_user_id)
    .fetch_all(executor)
    .await
}

/// 最近的失败 target。
pub async fn recent_failures<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    limit: i64,
) -> Result<Vec<RecentFailure>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as(
        "SELECT t.id, d.hook_type, d.push_source, t.target_label AS target, \
         t.error_code, t.error_message, \
         COALESCE(t.completed_at, t.created_at) AS created_at \
         FROM delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id \
         WHERE t.status = 'failed' \
           AND (? IS NULL OR d.owner_user_id = ?) \
         ORDER BY COALESCE(t.completed_at, t.updated_at) DESC, t.id DESC LIMIT ?",
    )
    .bind(owner_user_id)
    .bind(owner_user_id)
    .bind(limit)
    .fetch_all(executor)
    .await
}
