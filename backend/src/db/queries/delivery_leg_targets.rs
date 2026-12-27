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

/// 按主键锁定 target 行，用于主备发送竞争前的状态判定。
pub async fn find_by_id_for_update<'e, E>(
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
         completed_at, created_at, updated_at FROM delivery_leg_targets WHERE id = ? \
         FOR UPDATE",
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

/// 执行异常终止时收敛剩余目标。平台已确认、结果尚未落库的目标按发送守卫恢复，
/// 等待微信上下文的目标仍由待补发流程接管。维护操作不计入发送尝试。
pub(crate) async fn fail_unfinished(
    tx: &mut sqlx::Transaction<'_, MySql>,
    leg_id: i64,
    code: &str,
    message: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE delivery_leg_targets t LEFT JOIN sent_guards g \
           ON g.guard_key = CONCAT(t.delivery_id, ':', t.delivery_leg_id, ':', t.id) \
          AND g.expires_at > ? \
         SET t.status = IF(g.id IS NULL, 'failed', 'delivered'), \
             t.error_code = IF(g.id IS NULL, ?, NULL), \
             t.error_message = IF(g.id IS NULL, ?, NULL), \
             t.sent_at = COALESCE(t.sent_at, g.created_at), t.completed_at = ?, t.updated_at = ? \
         WHERE t.delivery_leg_id = ? AND t.status IN ('pending', 'running') \
           AND NOT EXISTS (SELECT 1 FROM wechat_pending_outbox p \
                           WHERE p.delivery_leg_target_id = t.id \
                             AND p.status IN ('pending', 'replaying'))",
    )
    .bind(now)
    .bind(code)
    .bind(message)
    .bind(now)
    .bind(now)
    .bind(leg_id)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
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

/// 锁定同一逻辑目标的 QQ 备用 target 状态列表。
pub async fn list_failover_fallback_statuses_for_primary_target<'e, E>(
    executor: E,
    delivery_id: i64,
    channel_target_id: Option<i64>,
    recipient_id: Option<i64>,
) -> Result<Vec<String>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar(
        "SELECT ft.status FROM delivery_leg_targets ft \
         JOIN delivery_legs fl ON fl.id = ft.delivery_leg_id \
         WHERE ft.delivery_id = ? AND fl.leg_role = 'fallback' AND fl.provider = 'qq' \
           AND ((? IS NOT NULL AND ft.channel_target_id = ?) \
             OR (? IS NULL AND ? IS NOT NULL AND ft.recipient_id = ?)) \
         ORDER BY ft.id FOR UPDATE",
    )
    .bind(delivery_id)
    .bind(channel_target_id)
    .bind(channel_target_id)
    .bind(channel_target_id)
    .bind(recipient_id)
    .bind(recipient_id)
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

/// 微信主 target 送达后，按逻辑目标取消尚未执行的 QQ 备用 target。
pub async fn cancel_superseded_fallback_for_primary_target<'e, E>(
    executor: E,
    primary_target_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_leg_targets ft \
         JOIN delivery_legs fl ON fl.id = ft.delivery_leg_id \
         JOIN deliveries d ON d.id = ft.delivery_id \
         JOIN delivery_leg_targets pt ON pt.delivery_id = ft.delivery_id \
         JOIN delivery_legs pl ON pl.id = pt.delivery_leg_id \
         SET ft.status = 'cancelled', ft.cancel_reason = 'primary_delivered', \
             ft.error_code = NULL, ft.error_message = '主通道已送达，取消备用发送', \
             ft.completed_at = ?, ft.updated_at = ? \
         WHERE pt.id = ? AND d.mode = 'failover' \
           AND pl.leg_role = 'primary' AND pl.provider = 'wechat_ilink' \
           AND pt.status IN ('delivered', 'delivered_unconfirmed') \
           AND fl.leg_role = 'fallback' AND fl.provider = 'qq' \
           AND ft.status = 'pending' \
           AND ((pt.channel_target_id IS NOT NULL \
                 AND ft.channel_target_id = pt.channel_target_id) \
             OR (pt.channel_target_id IS NULL AND pt.recipient_id IS NOT NULL \
                 AND ft.recipient_id = pt.recipient_id))",
    )
    .bind(now)
    .bind(now)
    .bind(primary_target_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// QQ 备用 target 发送前的领取结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackSendClaim {
    /// 已领取执行权，可继续发送。
    Claimed,
    /// 同逻辑目标的微信主通道已送达，备用 target 已取消。
    SupersededByPrimary,
    /// 同逻辑目标正在微信补发，当前不得发送备用消息。
    PrimaryReplaying,
    /// target 已取消、已完成或不存在，本次不得发送。
    Unavailable,
}

/// 发送 QQ 备用 target 前锁定主备竞争状态并领取执行权。
///
/// 加锁顺序与微信补发保持一致：待补发 outbox -> 主 target -> 备用 target，
/// 避免补发成功与备用发送同时越过“对方尚未送达”的检查。
pub async fn claim_fallback_target_for_send(
    pool: &sqlx::MySqlPool,
    fallback_target_id: i64,
    stale_before: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<FallbackSendClaim, sqlx::Error> {
    let Some(target) = find_by_id(pool, fallback_target_id).await? else {
        return Ok(FallbackSendClaim::Unavailable);
    };
    let mut tx = pool.begin().await?;

    let outboxes: Vec<(i64, String, NaiveDateTime)> =
        if let Some(recipient_id) = target.recipient_id {
            sqlx::query_as(
                "SELECT delivery_leg_target_id, status, updated_at FROM wechat_pending_outbox \
             WHERE delivery_id = ? AND recipient_id = ? ORDER BY id FOR UPDATE",
            )
            .bind(target.delivery_id)
            .bind(recipient_id)
            .fetch_all(&mut *tx)
            .await?
        } else {
            Vec::new()
        };

    let primary_targets: Vec<(i64, String)> = sqlx::query_as(
        "SELECT pt.id, pt.status FROM delivery_leg_targets pt \
         JOIN delivery_legs pl ON pl.id = pt.delivery_leg_id \
         WHERE pt.delivery_id = ? AND pl.leg_role = 'primary' \
           AND pl.provider = 'wechat_ilink' \
           AND ((? IS NOT NULL AND pt.channel_target_id = ?) \
             OR (? IS NULL AND ? IS NOT NULL AND pt.recipient_id = ?)) \
         ORDER BY pt.id FOR UPDATE",
    )
    .bind(target.delivery_id)
    .bind(target.channel_target_id)
    .bind(target.channel_target_id)
    .bind(target.channel_target_id)
    .bind(target.recipient_id)
    .bind(target.recipient_id)
    .fetch_all(&mut *tx)
    .await?;

    let fallback_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM delivery_leg_targets WHERE id = ? FOR UPDATE")
            .bind(fallback_target_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(fallback_status) = fallback_status else {
        tx.rollback().await?;
        return Ok(FallbackSendClaim::Unavailable);
    };
    if !matches!(fallback_status.as_str(), "pending" | "running") {
        tx.rollback().await?;
        return Ok(FallbackSendClaim::Unavailable);
    }

    let primary_delivered = primary_targets
        .iter()
        .any(|(_, status)| matches!(status.as_str(), "delivered" | "delivered_unconfirmed"))
        || outboxes.iter().any(|(target_id, status, _)| {
            status == "delivered"
                && primary_targets
                    .iter()
                    .any(|(primary_id, _)| primary_id == target_id)
        });
    if primary_delivered {
        sqlx::query(
            "UPDATE delivery_leg_targets SET status = 'cancelled', \
             cancel_reason = 'primary_delivered', error_code = NULL, \
             error_message = '主通道已送达，取消备用发送', completed_at = ?, updated_at = ? \
             WHERE id = ? AND status IN ('pending', 'running')",
        )
        .bind(now)
        .bind(now)
        .bind(fallback_target_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(FallbackSendClaim::SupersededByPrimary);
    }

    let primary_replaying = outboxes.iter().any(|(target_id, status, updated_at)| {
        status == "replaying"
            && *updated_at > stale_before
            && primary_targets
                .iter()
                .any(|(primary_id, _)| primary_id == target_id)
    });
    if primary_replaying {
        tx.rollback().await?;
        return Ok(FallbackSendClaim::PrimaryReplaying);
    }

    let updated = sqlx::query(
        "UPDATE delivery_leg_targets SET status = 'running', updated_at = ? \
         WHERE id = ? AND status IN ('pending', 'running')",
    )
    .bind(now)
    .bind(fallback_target_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(if updated.rows_affected() == 1 {
        FallbackSendClaim::Claimed
    } else {
        FallbackSendClaim::Unavailable
    })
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
