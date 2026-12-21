use super::{Executor, MySql, NaiveDateTime, QueryBuilder, Row};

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

/// 按应用时区的连续日界线统计七天内已尝试的 target，兼容夏令时切换。
pub async fn weekly_counts<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    boundaries: [NaiveDateTime; 8],
) -> Result<[i64; 7], sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut query = QueryBuilder::<MySql>::new("SELECT ");
    let mut columns = query.separated(", ");
    for window in boundaries.windows(2) {
        columns
            .push("CAST(COUNT(CASE WHEN COALESCE(t.completed_at, t.updated_at) >= ")
            .push_bind_unseparated(window[0])
            .push_unseparated(" AND COALESCE(t.completed_at, t.updated_at) < ")
            .push_bind_unseparated(window[1])
            .push_unseparated(" THEN 1 END) AS SIGNED)");
    }
    query
        .push(" FROM delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id ")
        .push("WHERE t.attempts > 0 AND COALESCE(t.completed_at, t.updated_at) >= ")
        .push_bind(boundaries[0])
        .push(" AND COALESCE(t.completed_at, t.updated_at) < ")
        .push_bind(boundaries[7]);
    if let Some(owner) = owner_user_id {
        query.push(" AND d.owner_user_id = ").push_bind(owner);
    }
    let row = query.build().fetch_one(executor).await?;
    let mut counts = [0; 7];
    for (index, count) in counts.iter_mut().enumerate() {
        *count = row.try_get(index)?;
    }
    Ok(counts)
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
