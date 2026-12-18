use super::{Executor, MySql, NaiveDateTime, WechatPendingOutbox, WechatPendingStageContext};

/// 新待补发记录的插入参数。
#[derive(Debug, Clone)]
pub struct NewPending<'a> {
    /// 所属 delivery。
    pub delivery_id: i64,
    /// 所属 leg。
    pub delivery_leg_id: i64,
    /// 所属 target。
    pub delivery_leg_target_id: i64,
    /// 通道。
    pub channel_id: Option<i64>,
    /// 逻辑接收人。
    pub recipient_id: Option<i64>,
    /// 微信绑定。
    pub recipient_binding_id: Option<i64>,
    /// Fernet 密文正文。
    pub content: &'a str,
    /// 原始消息时间。
    pub original_created_at: NaiveDateTime,
    /// 待补发窗口截止时间。
    pub expires_at: NaiveDateTime,
    /// 当前时间。
    pub now: NaiveDateTime,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<WechatPendingOutbox>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatPendingOutbox>(
        "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
         recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
         next_retry_at, replay_attempts, status, cancel_reason, completed_at, created_at, \
         updated_at \
         FROM wechat_pending_outbox WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按 target 查询唯一待补发记录。
pub async fn find_by_target<'e, E>(
    executor: E,
    delivery_leg_target_id: i64,
) -> Result<Option<WechatPendingOutbox>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatPendingOutbox>(
        "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
         recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
         next_retry_at, replay_attempts, status, cancel_reason, completed_at, created_at, \
         updated_at \
         FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
    )
    .bind(delivery_leg_target_id)
    .fetch_optional(executor)
    .await
}

/// 某个绑定是否仍有活跃待补发。
pub async fn has_active_for_binding<'e, E>(
    executor: E,
    recipient_binding_id: i64,
    now: NaiveDateTime,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_pending_outbox \
         WHERE recipient_binding_id = ? AND status IN ('pending', 'replaying') \
           AND expires_at > ?",
    )
    .bind(recipient_binding_id)
    .bind(now)
    .fetch_one(executor)
    .await?;
    Ok(count > 0)
}

/// 查询暂存待补发所需的 target、delivery 与通道快照。
pub async fn find_stage_context<'e, E>(
    executor: E,
    delivery_leg_target_id: i64,
) -> Result<Option<WechatPendingStageContext>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatPendingStageContext>(
        "SELECT t.delivery_id, t.delivery_leg_id, d.channel_id, t.recipient_id, \
         t.recipient_binding_id, d.created_at AS original_created_at, \
         COALESCE(c.wechat_pending_ttl_seconds, 3600) AS pending_ttl_seconds \
         FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         JOIN deliveries d ON d.id = t.delivery_id \
         LEFT JOIN channels c ON c.id = d.channel_id \
         WHERE t.id = ? AND t.target_kind = 'recipient' \
           AND t.recipient_id IS NOT NULL AND t.recipient_binding_id IS NOT NULL \
           AND l.provider = 'wechat_ilink'",
    )
    .bind(delivery_leg_target_id)
    .fetch_optional(executor)
    .await
}

/// 同一逻辑接收人是否已由其他 provider 送达。
pub async fn other_provider_delivered<'e, E>(
    executor: E,
    delivery_id: i64,
    recipient_id: i64,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_leg_targets t \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         WHERE t.delivery_id = ? AND t.recipient_id = ? \
           AND l.provider <> 'wechat_ilink' \
           AND t.status IN ('delivered', 'delivered_unconfirmed')",
    )
    .bind(delivery_id)
    .bind(recipient_id)
    .fetch_one(executor)
    .await?;
    Ok(count > 0)
}

/// 插入待补发记录；同一 target 重试时保留已有状态。
pub async fn insert<'e, E>(executor: E, pending: &NewPending<'_>) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO wechat_pending_outbox \
         (delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, recipient_id, \
          recipient_binding_id, content, original_created_at, expires_at, status, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?) \
         ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(id)",
    )
    .bind(pending.delivery_id)
    .bind(pending.delivery_leg_id)
    .bind(pending.delivery_leg_target_id)
    .bind(pending.channel_id)
    .bind(pending.recipient_id)
    .bind(pending.recipient_binding_id)
    .bind(pending.content)
    .bind(pending.original_created_at)
    .bind(pending.expires_at)
    .bind(pending.now)
    .bind(pending.now)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id())
}

/// 某个绑定的活跃待补发，按原始时间从旧到新。
pub async fn list_pending_for_binding<'e, E>(
    executor: E,
    recipient_binding_id: i64,
    now: NaiveDateTime,
) -> Result<Vec<WechatPendingOutbox>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatPendingOutbox>(
        "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
         recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
         next_retry_at, replay_attempts, status, cancel_reason, completed_at, created_at, \
         updated_at \
         FROM wechat_pending_outbox \
         WHERE recipient_binding_id = ? AND status = 'pending' AND expires_at > ? \
         ORDER BY original_created_at, id",
    )
    .bind(recipient_binding_id)
    .bind(now)
    .fetch_all(executor)
    .await
}

/// 其他 provider 已送达时取消该 delivery/接收人的待补发。
pub async fn cancel_superseded_for_delivery_recipient<'e, E>(
    executor: E,
    delivery_id: i64,
    recipient_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox p \
         JOIN delivery_leg_targets t \
           ON t.delivery_id = p.delivery_id AND t.recipient_id = p.recipient_id \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         SET p.status = 'cancelled', p.cancel_reason = 'superseded_by_provider', \
             p.completed_at = ?, p.updated_at = ? \
         WHERE p.delivery_id = ? AND p.recipient_id = ? \
           AND p.status IN ('pending', 'replaying') \
           AND l.provider <> 'wechat_ilink' \
           AND t.status IN ('delivered', 'delivered_unconfirmed')",
    )
    .bind(now)
    .bind(now)
    .bind(delivery_id)
    .bind(recipient_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 恢复补发前再次取消已由其他 provider 送达的待补发。
pub async fn cancel_superseded_for_binding<'e, E>(
    executor: E,
    recipient_binding_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox p \
         JOIN delivery_leg_targets t \
           ON t.delivery_id = p.delivery_id AND t.recipient_id = p.recipient_id \
         JOIN delivery_legs l ON l.id = t.delivery_leg_id \
         SET p.status = 'cancelled', p.cancel_reason = 'superseded_by_provider', \
             p.completed_at = ?, p.updated_at = ? \
         WHERE p.recipient_binding_id = ? \
           AND p.status IN ('pending', 'replaying') \
           AND p.recipient_id IS NOT NULL \
           AND l.provider <> 'wechat_ilink' \
           AND t.status IN ('delivered', 'delivered_unconfirmed')",
    )
    .bind(now)
    .bind(now)
    .bind(recipient_binding_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 取消同一 delivery 中已被其他 provider 接管的待补发。
pub async fn cancel_superseded_for_delivery<'e, E>(
    executor: E,
    delivery_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox p \
         JOIN delivery_leg_targets t ON t.id = p.delivery_leg_target_id \
         SET p.status = 'cancelled', p.cancel_reason = 'superseded_by_provider', \
             p.completed_at = ?, p.updated_at = ? \
         WHERE p.delivery_id = ? AND p.status IN ('pending', 'replaying') \
           AND t.status = 'cancelled' \
           AND t.cancel_reason = 'superseded_by_provider'",
    )
    .bind(now)
    .bind(now)
    .bind(delivery_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 查找需要因待补发到期而重新汇总的 delivery。
pub async fn delivery_ids_needing_expire<'e, E>(
    executor: E,
    now: NaiveDateTime,
) -> Result<Vec<i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar(
        "SELECT DISTINCT p.delivery_id FROM wechat_pending_outbox p \
         JOIN delivery_leg_targets t ON t.id = p.delivery_leg_target_id \
         WHERE t.status = 'pending' AND t.error_code = '-2' \
           AND (p.status = 'expired' \
             OR (p.status IN ('pending', 'replaying') AND p.expires_at <= ?))",
    )
    .bind(now)
    .fetch_all(executor)
    .await
}

/// 把已到期的待补发对应微信 target 标记为过期。
pub async fn expire_due_targets<'e, E>(executor: E, now: NaiveDateTime) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_leg_targets t \
         JOIN wechat_pending_outbox p ON p.delivery_leg_target_id = t.id \
         SET t.status = 'expired', \
             t.error_message = '待补发窗口已结束', t.completed_at = ?, t.updated_at = ? \
         WHERE t.status = 'pending' AND t.error_code = '-2' \
           AND (p.status = 'expired' \
             OR (p.status IN ('pending', 'replaying') AND p.expires_at <= ?))",
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 把所有到期待补发标记为过期。
pub async fn expire_due<'e, E>(executor: E, now: NaiveDateTime) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'expired', completed_at = ?, \
         updated_at = ? WHERE status IN ('pending', 'replaying') AND expires_at <= ?",
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 只处理某个绑定下已到期的待补发。
pub async fn expire_due_for_binding<'e, E>(
    executor: E,
    recipient_binding_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'expired', completed_at = ?, \
         updated_at = ? \
         WHERE recipient_binding_id = ? AND status IN ('pending', 'replaying') \
           AND expires_at <= ?",
    )
    .bind(now)
    .bind(now)
    .bind(recipient_binding_id)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 回收超过租约仍未完成的领取，避免进程崩溃后永久停在 `replaying`。
pub async fn release_stale_replaying_for_binding<'e, E>(
    executor: E,
    recipient_binding_id: i64,
    stale_before: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'pending', next_retry_at = NULL, \
         updated_at = ? \
         WHERE recipient_binding_id = ? AND status = 'replaying' AND updated_at <= ?",
    )
    .bind(now)
    .bind(recipient_binding_id)
    .bind(stale_before)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 锁定并返回下一条待补发；必须在事务中调用。
pub async fn next_pending_for_binding_for_update<'e, E>(
    executor: E,
    recipient_binding_id: i64,
    now: NaiveDateTime,
) -> Result<Option<WechatPendingOutbox>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatPendingOutbox>(
        "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
         recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
         next_retry_at, replay_attempts, status, cancel_reason, completed_at, created_at, \
         updated_at \
         FROM wechat_pending_outbox \
         WHERE recipient_binding_id = ? AND status = 'pending' AND expires_at > ? \
           AND (next_retry_at IS NULL OR next_retry_at <= ?) \
         ORDER BY original_created_at, id LIMIT 1 FOR UPDATE SKIP LOCKED",
    )
    .bind(recipient_binding_id)
    .bind(now)
    .bind(now)
    .fetch_optional(executor)
    .await
}

/// 把已锁定的待补发领取为 `replaying`。
pub async fn mark_replaying<'e, E>(
    executor: E,
    id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'replaying', \
         replay_attempts = replay_attempts + 1, next_retry_at = NULL, updated_at = ? \
         WHERE id = ? AND status = 'pending' AND expires_at > ? \
           AND (next_retry_at IS NULL OR next_retry_at <= ?)",
    )
    .bind(now)
    .bind(id)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 补发成功后标记送达。
pub async fn mark_delivered<'e, E>(
    executor: E,
    id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'delivered', completed_at = ?, \
         updated_at = ? WHERE id = ? AND status = 'replaying'",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 补发暂时失败时释放领取，等待下次恢复。
pub async fn release_replaying<'e, E>(
    executor: E,
    id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'pending', next_retry_at = NULL, \
         updated_at = ? \
         WHERE id = ? AND status = 'replaying'",
    )
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 取消一条待补发；`pending` 与已经领取的 `replaying` 都可取消。
pub async fn cancel<'e, E>(
    executor: E,
    id: i64,
    reason: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'cancelled', cancel_reason = ?, \
         completed_at = ?, updated_at = ? \
         WHERE id = ? AND status IN ('pending', 'replaying')",
    )
    .bind(reason)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 可重试补发失败后按退避时间释放为 `pending`；调用方在次数耗尽时写入窗口截止时间。
pub async fn schedule_replay_retry<'e, E>(
    executor: E,
    id: i64,
    next_retry_at: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'pending', next_retry_at = ?, \
         updated_at = ? WHERE id = ? AND status = 'replaying'",
    )
    .bind(next_retry_at)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 回收所有超过租约的 `replaying` 记录，避免进程崩溃后永久停在补发中。
pub async fn release_stale_replaying<'e, E>(
    executor: E,
    stale_before: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'pending', next_retry_at = NULL, \
         updated_at = ? WHERE status = 'replaying' AND updated_at <= ?",
    )
    .bind(now)
    .bind(stale_before)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 新的入站 token 刷新后重置待补发自动重试计数与退避时间。
pub async fn reset_replay_retry_for_binding<'e, E>(
    executor: E,
    recipient_binding_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_pending_outbox SET next_retry_at = NULL, replay_attempts = 0, \
         updated_at = ? WHERE recipient_binding_id = ? AND status = 'pending'",
    )
    .bind(now)
    .bind(recipient_binding_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 列出有到期待重试补发的微信绑定；仅调度至少失败过一次的记录。
pub async fn list_due_retry_binding_ids<'e, E>(
    executor: E,
    now: NaiveDateTime,
    limit: i64,
) -> Result<Vec<i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar(
        "SELECT DISTINCT p.recipient_binding_id \
         FROM wechat_pending_outbox p \
         JOIN recipient_bindings rb ON rb.id = p.recipient_binding_id \
         JOIN recipients r ON r.id = rb.recipient_id \
         JOIN delivery_accounts a ON a.id = rb.delivery_account_id \
         JOIN wechat_ilink_accounts w ON w.delivery_account_id = rb.delivery_account_id \
         WHERE p.recipient_binding_id IS NOT NULL AND p.status = 'pending' \
           AND p.expires_at > ? AND p.next_retry_at IS NOT NULL AND p.next_retry_at <= ? \
           AND rb.provider = 'wechat_ilink' AND rb.context_token IS NOT NULL \
           AND rb.context_token_hash IS NOT NULL AND rb.context_token_stale_at IS NULL \
           AND r.enabled = TRUE AND a.enabled = TRUE AND w.login_state = 'active' \
         ORDER BY p.recipient_binding_id LIMIT ?",
    )
    .bind(now)
    .bind(now)
    .bind(limit)
    .fetch_all(executor)
    .await
}
