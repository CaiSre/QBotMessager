use super::{DeliveryLegTarget, Executor, FromRow, MySql, NaiveDateTime, Row};

/// 新 target。
#[derive(Debug, Clone)]
pub struct NewDeliveryLegTarget<'a> {
    /// delivery。
    pub delivery_id: i64,
    /// leg。
    pub delivery_leg_id: i64,
    /// 通道目标 ID，同一 delivery 内的逻辑 target 键。
    pub channel_target_id: Option<i64>,
    /// 接收人。
    pub recipient_id: Option<i64>,
    /// 创建时绑定。
    pub recipient_binding_id: Option<i64>,
    /// 类型。
    pub target_kind: &'a str,
    /// 平台目标（密文）。
    pub platform_target: Option<&'a str>,
    /// 平台目标哈希。
    pub target_hash: &'a str,
    /// 展示文本。
    pub target_label: &'a str,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<DeliveryLegTarget>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryLegTarget>(
        "SELECT id, delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
         recipient_binding_id, \
         target_kind, platform_target, target_hash, target_label, status, attempts, \
         error_code, error_message, cancel_reason, duration_ms, provider_request_id, sent_at, \
         completed_at, created_at, updated_at FROM delivery_leg_targets WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 更新单个 target 的执行结果。
#[allow(clippy::too_many_arguments)]
pub async fn update_result<'e, E>(
    executor: E,
    id: i64,
    status: &str,
    error_code: Option<&str>,
    error_message: Option<&str>,
    duration_ms: f64,
    provider_request_id: Option<&str>,
    sent_at: Option<NaiveDateTime>,
    completed_at: Option<NaiveDateTime>,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_leg_targets SET status = ?, attempts = attempts + 1, \
         error_code = ?, error_message = ?, duration_ms = ?, provider_request_id = ?, \
         sent_at = COALESCE(?, sent_at), completed_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(status)
    .bind(error_code)
    .bind(error_message)
    .bind(duration_ms)
    .bind(provider_request_id)
    .bind(sent_at)
    .bind(completed_at)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 列出 leg 中仍需执行的 target ID；已送达、终止失败、取消与过期均不重试。
pub async fn list_retryable_ids_for_leg<'e, E>(
    executor: E,
    delivery_leg_id: i64,
) -> Result<Vec<i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar(
        "SELECT id FROM delivery_leg_targets \
         WHERE delivery_leg_id = ? AND status IN ('pending', 'running') ORDER BY id",
    )
    .bind(delivery_leg_id)
    .fetch_all(executor)
    .await
}

/// 把 leg 中尚未完成的 target 标记为过期。
pub async fn expire_pending<'e, E>(
    executor: E,
    delivery_leg_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'expired', error_code = 'expired', \
         error_message = '任务已过期', completed_at = ?, updated_at = ? \
         WHERE delivery_leg_id = ? AND status IN ('pending', 'running')",
    )
    .bind(now)
    .bind(now)
    .bind(delivery_leg_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 按 leg 列出全部 target。
pub async fn list_for_leg<'e, E>(
    executor: E,
    delivery_leg_id: i64,
) -> Result<Vec<DeliveryLegTarget>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryLegTarget>(
        "SELECT id, delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
         recipient_binding_id, \
         target_kind, platform_target, target_hash, target_label, status, attempts, \
         error_code, error_message, cancel_reason, duration_ms, provider_request_id, sent_at, \
         completed_at, created_at, updated_at FROM delivery_leg_targets \
         WHERE delivery_leg_id = ? ORDER BY id",
    )
    .bind(delivery_leg_id)
    .fetch_all(executor)
    .await
}

/// 列出因 `ret=-2` 失败（含待补发已过期或已被 QQ 接管）的微信 target 逻辑键，
/// 用于 QQ 转投提醒匹配。判据基于 target 终态与原始错误码，不依赖执行期
/// pending 状态，避免待补发窗口结束后重试丢失提醒。
pub async fn list_pending_context_expired_for_delivery<'e, E>(
    executor: E,
    delivery_id: i64,
) -> Result<Vec<(Option<i64>, Option<i64>)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as(
        "SELECT wt.channel_target_id, wt.recipient_id \
         FROM delivery_leg_targets wt \
         JOIN delivery_legs wl ON wl.id = wt.delivery_leg_id \
         WHERE wt.delivery_id = ? AND wl.provider = 'wechat_ilink' \
           AND wl.leg_role = 'primary' AND wt.error_code = '-2' \
           AND (wt.status IN ('pending', 'expired') \
                OR (wt.status = 'cancelled' \
                    AND wt.cancel_reason = 'superseded_by_provider'))",
    )
    .bind(delivery_id)
    .fetch_all(executor)
    .await
}

/// 主备 QQ 已送达时，把对应的过期微信 target 收敛为被接管。
pub async fn cancel_superseded_for_delivery<'e, E>(
    executor: E,
    delivery_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_leg_targets wt \
         JOIN delivery_legs wl ON wl.id = wt.delivery_leg_id \
         JOIN deliveries d ON d.id = wt.delivery_id \
         JOIN delivery_leg_targets qt ON qt.delivery_id = wt.delivery_id \
         JOIN delivery_legs ql ON ql.id = qt.delivery_leg_id \
         SET wt.status = 'cancelled', wt.cancel_reason = 'superseded_by_provider', \
             wt.completed_at = ?, wt.updated_at = ? \
         WHERE wt.delivery_id = ? AND d.mode = 'failover' \
           AND wl.provider = 'wechat_ilink' AND wl.leg_role = 'primary' \
           AND wt.status = 'pending' AND wt.error_code = '-2' \
           AND ql.provider = 'qq' AND ql.leg_role = 'fallback' \
           AND qt.status IN ('delivered', 'delivered_unconfirmed') \
           AND ((wt.channel_target_id IS NOT NULL \
                 AND wt.channel_target_id = qt.channel_target_id) \
             OR (wt.channel_target_id IS NULL AND wt.recipient_id IS NOT NULL \
                 AND wt.recipient_id = qt.recipient_id))",
    )
    .bind(now)
    .bind(now)
    .bind(delivery_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 按 leg 读取全部 target ID，供派发任务以数组形式携带。
pub async fn list_ids_for_leg<'e, E>(
    executor: E,
    delivery_leg_id: i64,
) -> Result<Vec<i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar("SELECT id FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY id")
        .bind(delivery_leg_id)
        .fetch_all(executor)
        .await
}

/// 按 delivery 列出全部 target，供时间线读取。
pub async fn list_for_delivery<'e, E>(
    executor: E,
    delivery_id: i64,
) -> Result<Vec<DeliveryLegTarget>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryLegTarget>(
        "SELECT id, delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
         recipient_binding_id, \
         target_kind, platform_target, target_hash, target_label, status, attempts, \
         error_code, error_message, cancel_reason, duration_ms, provider_request_id, sent_at, \
         completed_at, created_at, updated_at FROM delivery_leg_targets \
         WHERE delivery_id = ? ORDER BY delivery_leg_id, id",
    )
    .bind(delivery_id)
    .fetch_all(executor)
    .await
}

/// 插入 target，返回自增主键。
pub async fn insert<'e, E>(
    executor: E,
    target: &NewDeliveryLegTarget<'_>,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO delivery_leg_targets \
         (delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
          recipient_binding_id, target_kind, platform_target, target_hash, target_label, \
          status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)",
    )
    .bind(target.delivery_id)
    .bind(target.delivery_leg_id)
    .bind(target.channel_target_id)
    .bind(target.recipient_id)
    .bind(target.recipient_binding_id)
    .bind(target.target_kind)
    .bind(target.platform_target)
    .bind(target.target_hash)
    .bind(target.target_label)
    .bind(target.created_at)
    .bind(target.created_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// target 运维统计。
#[derive(Debug, Clone, Default)]
pub struct DeliveryTargetCounts {
    /// target 总数。
    pub total: i64,
    /// 已确认送达。
    pub delivered: i64,
    /// 未确认送达。
    pub delivered_unconfirmed: i64,
    /// 失败。
    pub failed: i64,
    /// 过期。
    pub expired: i64,
}

/// 指定交付创建时间区间内的 target 统计。
pub async fn status_counts_between<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    start: NaiveDateTime,
    end: NaiveDateTime,
) -> Result<DeliveryTargetCounts, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let row = sqlx::query(
        "SELECT CAST(COUNT(*) AS SIGNED) AS total, \
         COALESCE(CAST(SUM(t.status = 'delivered') AS SIGNED), 0) AS delivered, \
         COALESCE(CAST(SUM(t.status = 'delivered_unconfirmed') AS SIGNED), 0) \
           AS delivered_unconfirmed, \
         COALESCE(CAST(SUM(t.status = 'failed') AS SIGNED), 0) AS failed, \
         COALESCE(CAST(SUM(t.status = 'expired') AS SIGNED), 0) AS expired \
         FROM delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id \
         WHERE d.created_at >= ? AND d.created_at < ? \
         AND (? IS NULL OR d.owner_user_id = ?)",
    )
    .bind(start)
    .bind(end)
    .bind(owner_user_id)
    .bind(owner_user_id)
    .fetch_one(executor)
    .await?;
    Ok(DeliveryTargetCounts {
        total: row.try_get("total")?,
        delivered: row.try_get("delivered")?,
        delivered_unconfirmed: row.try_get("delivered_unconfirmed")?,
        failed: row.try_get("failed")?,
        expired: row.try_get("expired")?,
    })
}

/// target 及其 pending 窗口，用于详情时间线。
pub async fn list_detail_for_delivery<'e, E>(
    executor: E,
    delivery_id: i64,
) -> Result<
    Vec<(
        DeliveryLegTarget,
        String,
        Option<String>,
        Option<NaiveDateTime>,
    )>,
    sqlx::Error,
>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query(
        "SELECT t.id, t.delivery_id, t.delivery_leg_id, t.channel_target_id, t.recipient_id, \
         t.recipient_binding_id, t.target_kind, t.platform_target, t.target_hash, \
         t.target_label, t.status, t.attempts, t.error_code, t.error_message, \
         t.cancel_reason, t.duration_ms, t.provider_request_id, t.sent_at, t.completed_at, \
         t.created_at, t.updated_at, l.provider, r.name AS recipient_name, \
         p.expires_at AS pending_expires_at FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         LEFT JOIN recipients r ON r.id = t.recipient_id \
         LEFT JOIN wechat_pending_outbox p \
           ON p.delivery_leg_target_id = t.id \
          AND t.status = 'pending' \
          AND p.status IN ('pending', 'replaying') \
         WHERE t.delivery_id = ? ORDER BY t.delivery_leg_id, t.id",
    )
    .bind(delivery_id)
    .fetch_all(executor)
    .await?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        result.push((
            DeliveryLegTarget::from_row(&row)?,
            row.try_get("provider")?,
            row.try_get("recipient_name")?,
            row.try_get("pending_expires_at")?,
        ));
    }
    Ok(result)
}
