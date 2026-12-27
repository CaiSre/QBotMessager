use super::{Delivery, Executor, MySql, NaiveDateTime, QueryBuilder, Row, Value, like_contains};

/// 新 delivery 插入参数。
#[derive(Debug, Clone)]
pub struct NewDelivery<'a> {
    /// 所有者。
    pub owner_user_id: i64,
    /// 通道。
    pub channel_id: Option<i64>,
    /// 幂等请求 ID。
    pub request_id: &'a str,
    /// 平台投递 ID 原文。
    pub provider_delivery_id: Option<&'a str>,
    /// 平台投递 ID 哈希。
    pub provider_delivery_hash: Option<&'a str>,
    /// 重试来源。
    pub retry_of_delivery_id: Option<i64>,
    /// 模式。
    pub mode: &'a str,
    /// 主 provider。
    pub primary_provider: Option<&'a str>,
    /// 创建时持久化的备用侧快照。
    pub fallback_snapshot: Option<&'a Value>,
    /// 钩子类型。
    pub hook_type: &'a str,
    /// 推送来源。
    pub push_source: &'a str,
    /// 来源消息类型。
    pub source_msgtype: &'a str,
    /// 原始请求体。
    pub payload: Option<&'a Value>,
    /// 渲染正文。
    pub content_text: &'a str,
    /// 渲染格式：0 纯文本 / 2 Markdown。
    pub content_msg_type: i32,
    /// Markdown 正文；纯文本消息为空。
    pub content_markdown: Option<&'a str>,
    /// 正文字符数。
    pub content_len: i32,
    /// 目标总数。
    pub total_targets: i32,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
}

/// delivery 列表过滤条件。
#[derive(Debug, Clone, Default)]
pub struct DeliveryFilter<'a> {
    /// 所有者；`None` 表示全站。
    pub owner_user_id: Option<i64>,
    /// 钩子类型。
    pub hook_type: Option<&'a str>,
    /// 状态。
    pub status: Option<&'a str>,
    /// 请求 ID / 正文关键词。
    pub keyword: Option<&'a str>,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Delivery>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, Delivery>(
        "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
         provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
         push_source, source_msgtype, payload, content_text, content_msg_type, \
         content_markdown, content_len, status, \
         total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
         pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
         completed_at FROM deliveries WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按请求幂等键查询。
pub async fn find_by_request_id<'e, E>(
    executor: E,
    request_id: &str,
) -> Result<Option<Delivery>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, Delivery>(
        "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
         provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
         push_source, source_msgtype, payload, content_text, content_msg_type, \
         content_markdown, content_len, status, \
         total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
         pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
         completed_at FROM deliveries WHERE request_id = ?",
    )
    .bind(request_id)
    .fetch_optional(executor)
    .await
}

/// 按通道与平台投递 ID 哈希查询，供 Webhook 幂等判重。
pub async fn find_by_provider_delivery_hash<'e, E>(
    executor: E,
    channel_id: i64,
    provider_delivery_hash: &str,
) -> Result<Option<Delivery>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, Delivery>(
        "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
         provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
         push_source, source_msgtype, payload, content_text, content_msg_type, \
         content_markdown, content_len, status, \
         total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
         pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
         completed_at FROM deliveries \
         WHERE channel_id = ? AND provider_delivery_hash = ?",
    )
    .bind(channel_id)
    .bind(provider_delivery_hash)
    .fetch_optional(executor)
    .await
}

/// 最近 delivery；`owner_user_id` 为 `None` 时返回全站。
pub async fn list_recent_for_owner<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    limit: i64,
) -> Result<Vec<Delivery>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, Delivery>(
        "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
         provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
         push_source, source_msgtype, payload, content_text, content_msg_type, \
         content_markdown, content_len, status, \
         total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
         pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
         completed_at FROM deliveries \
         WHERE (? IS NULL OR owner_user_id = ?) ORDER BY id DESC LIMIT ?",
    )
    .bind(owner_user_id)
    .bind(owner_user_id)
    .bind(limit)
    .fetch_all(executor)
    .await
}

/// 插入 delivery。
pub async fn insert<'e, E>(executor: E, delivery: &NewDelivery<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO deliveries \
         (owner_user_id, channel_id, request_id, provider_delivery_id, \
          provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, \
          fallback_snapshot, hook_type, push_source, source_msgtype, payload, content_text, \
          content_msg_type, content_markdown, content_len, status, total_targets, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?)",
    )
    .bind(delivery.owner_user_id)
    .bind(delivery.channel_id)
    .bind(delivery.request_id)
    .bind(delivery.provider_delivery_id)
    .bind(delivery.provider_delivery_hash)
    .bind(delivery.retry_of_delivery_id)
    .bind(delivery.mode)
    .bind(delivery.primary_provider)
    .bind(delivery.fallback_snapshot)
    .bind(delivery.hook_type)
    .bind(delivery.push_source)
    .bind(delivery.source_msgtype)
    .bind(delivery.payload)
    .bind(delivery.content_text)
    .bind(delivery.content_msg_type)
    .bind(delivery.content_markdown)
    .bind(delivery.content_len)
    .bind(delivery.total_targets)
    .bind(delivery.created_at)
    .bind(delivery.updated_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 读取 delivery 创建时持久化的备用侧快照。
pub async fn find_fallback_snapshot<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<Value>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let value: Option<Option<Value>> =
        sqlx::query_scalar("SELECT fallback_snapshot FROM deliveries WHERE id = ?")
            .bind(id)
            .fetch_optional(executor)
            .await?;
    Ok(value.flatten())
}

/// 在事务中锁定 delivery 行，供历史并行 leg 安全汇总。
pub async fn lock_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Delivery>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, Delivery>(
        "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
         provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
         push_source, source_msgtype, payload, content_text, content_msg_type, \
         content_markdown, content_len, status, \
         total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
         pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
         completed_at FROM deliveries WHERE id = ? FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 更新 delivery 汇总状态与计数。
#[allow(clippy::too_many_arguments)]
pub async fn update_summary<'e, E>(
    executor: E,
    id: i64,
    status: &str,
    summary: &crate::services::delivery::domain::DeliverySummary,
    completed_at: Option<NaiveDateTime>,
    updated_at: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE deliveries SET status = ?, total_targets = ?, delivered_targets = ?, \
         unconfirmed_targets = ?, failed_targets = ?, pending_targets = ?, \
         cancelled_targets = ?, expired_targets = ?, completed_at = ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(status)
    .bind(summary.total_targets)
    .bind(summary.delivered_targets)
    .bind(summary.unconfirmed_targets)
    .bind(summary.failed_targets)
    .bind(summary.pending_targets)
    .bind(summary.cancelled_targets)
    .bind(summary.expired_targets)
    .bind(completed_at)
    .bind(updated_at)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 同步回退全失败后清除平台投递哈希，允许同一投递 ID 重新处理。
pub async fn clear_provider_delivery_hash<'e, E>(executor: E, id: i64) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    // 原任务仍可能补派或已有部分送达时，不允许上游另建 delivery 全量发送。
    let result = sqlx::query(
        "UPDATE deliveries SET provider_delivery_hash = NULL \
         WHERE id = ? AND status = 'failed' AND completed_at IS NOT NULL \
           AND delivered_targets = 0 AND unconfirmed_targets = 0 AND pending_targets = 0",
    )
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 为同步回退的部分失败重投重新开放失败目标。
///
/// 仅在 delivery 仍处于 `partial` 时执行；已送达 target 保持原状，避免同一
/// 外部投递 ID 重投时重复发送。返回派发租约 ID，`None` 表示投递状态已变化。
pub(crate) async fn reset_sync_retry(
    pool: &sqlx::MySqlPool,
    delivery_id: i64,
    leg_id: i64,
    now: NaiveDateTime,
    ttl_seconds: u64,
) -> Result<Option<u64>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM deliveries WHERE id = ? FOR UPDATE")
            .bind(delivery_id)
            .fetch_optional(&mut *tx)
            .await?;
    if status.as_deref() != Some("partial") {
        tx.rollback().await?;
        return Ok(None);
    }

    let leg: Option<(String, String)> = sqlx::query_as(
        "SELECT status, dispatch_state FROM delivery_legs \
         WHERE id = ? AND delivery_id = ? AND completed_at IS NOT NULL FOR UPDATE",
    )
    .bind(leg_id)
    .bind(delivery_id)
    .fetch_optional(&mut *tx)
    .await?;
    if !matches!(
        leg.as_ref(),
        Some((status, dispatch_state))
            if matches!(status.as_str(), "failed" | "pending" | "running")
                && dispatch_state.as_str() == "failed"
    ) {
        tx.rollback().await?;
        return Ok(None);
    }

    // 只重开已完成的 leg，避免与已进入补派候选集的未完成任务竞争。
    let lease_id =
        super::delivery_legs::reserve_sync_dispatch(&mut tx, leg_id, ttl_seconds).await?;
    sqlx::query(
        "UPDATE delivery_legs SET status = 'pending', error_code = NULL, error_message = NULL, \
         completed_at = NULL, updated_at = ? WHERE id = ? AND delivery_id = ?",
    )
    .bind(now)
    .bind(leg_id)
    .bind(delivery_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'pending', error_code = NULL, \
         error_message = NULL, completed_at = NULL, updated_at = ? \
         WHERE delivery_leg_id = ? AND delivery_id = ? AND status IN ('failed', 'running')",
    )
    .bind(now)
    .bind(leg_id)
    .bind(delivery_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(lease_id))
}

/// 统计满足过滤条件的 delivery 数。
pub async fn count<'e, E>(executor: E, filter: &DeliveryFilter<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut qb = QueryBuilder::<MySql>::new("SELECT COUNT(*) FROM deliveries d");
    push_delivery_filters(&mut qb, filter);
    qb.build_query_scalar().fetch_one(executor).await
}

/// 分页列出 delivery。
pub async fn list<'e, E>(
    executor: E,
    filter: &DeliveryFilter<'_>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Delivery>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT d.id, d.owner_user_id, d.channel_id, d.request_id, \
         d.provider_delivery_id, d.provider_delivery_hash, d.retry_of_delivery_id, \
         d.mode, d.primary_provider, d.hook_type, d.push_source, d.source_msgtype, \
         d.payload, d.content_text, d.content_msg_type, d.content_markdown, \
         d.content_len, d.status, d.total_targets, \
         d.delivered_targets, d.unconfirmed_targets, d.failed_targets, \
         d.pending_targets, d.cancelled_targets, d.expired_targets, d.created_at, \
         d.updated_at, d.completed_at FROM deliveries d",
    );
    push_delivery_filters(&mut qb, filter);
    qb.push(" ORDER BY d.id DESC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    qb.build_query_as().fetch_all(executor).await
}

fn push_delivery_filters(qb: &mut QueryBuilder<MySql>, filter: &DeliveryFilter<'_>) {
    let mut separator = " WHERE ";
    if let Some(owner_user_id) = filter.owner_user_id {
        qb.push(separator)
            .push("d.owner_user_id = ")
            .push_bind(owner_user_id);
        separator = " AND ";
    }
    if let Some(hook_type) = filter.hook_type {
        qb.push(separator)
            .push("d.hook_type = ")
            .push_bind(hook_type);
        separator = " AND ";
    }
    if let Some(status) = filter.status {
        qb.push(separator).push("d.status = ").push_bind(status);
        separator = " AND ";
    }
    if let Some(keyword) = filter.keyword {
        let pattern = like_contains(keyword);
        qb.push(separator)
            .push("(d.request_id LIKE ")
            .push_bind(pattern.clone())
            .push(" ESCAPE '\\\\' OR d.content_text LIKE ")
            .push_bind(pattern)
            .push(" ESCAPE '\\\\')");
    }
}

/// 业务 delivery 统计。
#[derive(Debug, Clone, Default)]
pub struct DeliveryStatusCounts {
    /// 总数。
    pub total: i64,
    /// 已送达。
    pub delivered: i64,
    /// 部分送达。
    pub partial: i64,
    /// 失败。
    pub failed: i64,
    /// 等待微信上下文。
    pub waiting_token: i64,
    /// 已过期。
    pub expired: i64,
    /// 已取消。
    pub cancelled: i64,
    /// 待执行。
    pub pending: i64,
    /// 执行中。
    pub running: i64,
}

/// 指定时间区间内的 delivery 状态计数。
pub async fn status_counts_between<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    start: NaiveDateTime,
    end: NaiveDateTime,
) -> Result<DeliveryStatusCounts, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let row = sqlx::query(
        "SELECT CAST(COUNT(*) AS SIGNED) AS total, \
         COALESCE(CAST(SUM(status = 'delivered') AS SIGNED), 0) AS delivered, \
         COALESCE(CAST(SUM(status = 'partial') AS SIGNED), 0) AS partial, \
         COALESCE(CAST(SUM(status = 'failed') AS SIGNED), 0) AS failed, \
         COALESCE(CAST(SUM(status = 'waiting_token') AS SIGNED), 0) AS waiting_token, \
         COALESCE(CAST(SUM(status = 'expired') AS SIGNED), 0) AS expired, \
         COALESCE(CAST(SUM(status = 'cancelled') AS SIGNED), 0) AS cancelled, \
         COALESCE(CAST(SUM(status = 'pending') AS SIGNED), 0) AS pending, \
         COALESCE(CAST(SUM(status = 'running') AS SIGNED), 0) AS running \
         FROM deliveries WHERE created_at >= ? AND created_at < ? \
         AND (? IS NULL OR owner_user_id = ?)",
    )
    .bind(start)
    .bind(end)
    .bind(owner_user_id)
    .bind(owner_user_id)
    .fetch_one(executor)
    .await?;
    Ok(DeliveryStatusCounts {
        total: row.try_get("total")?,
        delivered: row.try_get("delivered")?,
        partial: row.try_get("partial")?,
        failed: row.try_get("failed")?,
        waiting_token: row.try_get("waiting_token")?,
        expired: row.try_get("expired")?,
        cancelled: row.try_get("cancelled")?,
        pending: row.try_get("pending")?,
        running: row.try_get("running")?,
    })
}
