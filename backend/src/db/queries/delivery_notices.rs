use super::{DeliveryNotice, Executor, MySql, NaiveDateTime};

/// 新提醒的插入参数。
#[derive(Debug, Clone)]
pub struct NewNotice<'a> {
    /// 所属用户。
    pub owner_user_id: i64,
    /// 逻辑接收人。
    pub recipient_id: Option<i64>,
    /// 相关 delivery。
    pub delivery_id: Option<i64>,
    /// 相关通道。
    pub channel_id: Option<i64>,
    /// 相关绑定。
    pub recipient_binding_id: Option<i64>,
    /// 提醒类型。
    pub notice_type: &'a str,
    /// 去重键。
    pub dedupe_key: &'a str,
    /// token 版本哈希。
    pub token_hash: Option<&'a str>,
    /// 初始状态。
    pub status: &'a str,
    /// 标题。
    pub title: &'a str,
    /// 正文。
    pub body: &'a str,
    /// 当前时间。
    pub now: NaiveDateTime,
}

/// 以去重键领取一条提醒；已存在时返回 `None`。
pub async fn claim<'e, E>(executor: E, notice: &NewNotice<'_>) -> Result<Option<i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO delivery_notices \
         (owner_user_id, recipient_id, delivery_id, channel_id, recipient_binding_id, \
          notice_type, dedupe_key, token_hash, status, title, body, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(notice.owner_user_id)
    .bind(notice.recipient_id)
    .bind(notice.delivery_id)
    .bind(notice.channel_id)
    .bind(notice.recipient_binding_id)
    .bind(notice.notice_type)
    .bind(notice.dedupe_key)
    .bind(notice.token_hash)
    .bind(notice.status)
    .bind(notice.title)
    .bind(notice.body)
    .bind(notice.now)
    .bind(notice.now)
    .execute(executor)
    .await;
    match result {
        Ok(result) => Ok(Some(result.last_insert_id() as i64)),
        Err(sqlx::Error::Database(error)) if error.is_unique_violation() => Ok(None),
        Err(error) => Err(error),
    }
}

/// 标记提醒已发送。
pub async fn mark_sent<'e, E>(executor: E, id: i64, now: NaiveDateTime) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_notices SET status = 'sent', sent_at = ?, error_message = NULL, \
         lease_until = NULL, next_retry_at = NULL, updated_at = ? WHERE id = ?",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 标记提醒发送失败。
pub async fn mark_failed<'e, E>(
    executor: E,
    id: i64,
    error_message: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_notices SET status = 'failed', error_message = ?, \
         lease_until = NULL, next_retry_at = NULL, updated_at = ? \
         WHERE id = ?",
    )
    .bind(error_message)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 以租约领取提醒；已有记录仅在待重试且到时间，或过期租约时可重新领取。
pub async fn claim_with_lease(
    pool: &sqlx::MySqlPool,
    notice: &NewNotice<'_>,
    lease_until: NaiveDateTime,
) -> Result<Option<i64>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO delivery_notices \
         (owner_user_id, recipient_id, delivery_id, channel_id, recipient_binding_id, \
          notice_type, dedupe_key, token_hash, status, lease_until, attempts, title, body, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'pending', NULL, 0, ?, ?, ?, ?) \
         ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(id)",
    )
    .bind(notice.owner_user_id)
    .bind(notice.recipient_id)
    .bind(notice.delivery_id)
    .bind(notice.channel_id)
    .bind(notice.recipient_binding_id)
    .bind(notice.notice_type)
    .bind(notice.dedupe_key)
    .bind(notice.token_hash)
    .bind(notice.title)
    .bind(notice.body)
    .bind(notice.now)
    .bind(notice.now)
    .execute(&mut *tx)
    .await?;
    let claimed = sqlx::query(
        "UPDATE delivery_notices SET status = 'claimed', lease_until = ?, \
         next_retry_at = NULL, attempts = attempts + 1, owner_user_id = ?, \
         recipient_id = ?, delivery_id = ?, channel_id = ?, recipient_binding_id = ?, \
         notice_type = ?, token_hash = ?, title = ?, body = ?, error_message = NULL, \
         updated_at = ? \
         WHERE dedupe_key = ? \
         AND ((status = 'pending' \
               AND (next_retry_at IS NULL OR next_retry_at <= ?)) \
           OR (status = 'claimed' AND (lease_until IS NULL OR lease_until <= ?)))",
    )
    .bind(lease_until)
    .bind(notice.owner_user_id)
    .bind(notice.recipient_id)
    .bind(notice.delivery_id)
    .bind(notice.channel_id)
    .bind(notice.recipient_binding_id)
    .bind(notice.notice_type)
    .bind(notice.token_hash)
    .bind(notice.title)
    .bind(notice.body)
    .bind(notice.now)
    .bind(notice.dedupe_key)
    .bind(notice.now)
    .bind(notice.now)
    .execute(&mut *tx)
    .await?;
    if claimed.rows_affected() != 1 {
        tx.commit().await?;
        return Ok(None);
    }
    let id = sqlx::query_scalar("SELECT id FROM delivery_notices WHERE dedupe_key = ? FOR UPDATE")
        .bind(notice.dedupe_key)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(id))
}

/// 可重试发送未完成时释放领取，允许下一次原子领取。
pub async fn release_claim<'e, E>(
    executor: E,
    id: i64,
    error_message: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_notices SET status = 'pending', lease_until = NULL, \
         next_retry_at = NULL, error_message = ?, updated_at = ? \
         WHERE id = ? AND status = 'claimed'",
    )
    .bind(error_message)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 可重试失败后按退避时间释放领取；调用方负责在次数耗尽时标记失败。
pub async fn release_claim_for_retry<'e, E>(
    executor: E,
    id: i64,
    error_message: &str,
    next_retry_at: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_notices SET status = 'pending', lease_until = NULL, \
         next_retry_at = ?, error_message = ?, updated_at = ? \
         WHERE id = ? AND status = 'claimed'",
    )
    .bind(next_retry_at)
    .bind(error_message)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<DeliveryNotice>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryNotice>(
        "SELECT id, owner_user_id, recipient_id, delivery_id, channel_id, \
         recipient_binding_id, notice_type, dedupe_key, token_hash, status, lease_until, \
         next_retry_at, attempts, title, body, \
         error_message, sent_at, created_at, updated_at FROM delivery_notices \
         WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按去重键查询。
pub async fn find_by_dedupe_key<'e, E>(
    executor: E,
    dedupe_key: &str,
) -> Result<Option<DeliveryNotice>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryNotice>(
        "SELECT id, owner_user_id, recipient_id, delivery_id, channel_id, \
         recipient_binding_id, notice_type, dedupe_key, token_hash, status, lease_until, \
         next_retry_at, attempts, title, body, \
         error_message, sent_at, created_at, updated_at FROM delivery_notices \
         WHERE dedupe_key = ?",
    )
    .bind(dedupe_key)
    .fetch_optional(executor)
    .await
}

/// 最近提醒；`owner_user_id` 为 `None` 时返回全站。
pub async fn list_recent_for_owner<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
    limit: i64,
) -> Result<Vec<DeliveryNotice>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryNotice>(
        "SELECT id, owner_user_id, recipient_id, delivery_id, channel_id, \
         recipient_binding_id, notice_type, dedupe_key, token_hash, status, lease_until, \
         next_retry_at, attempts, title, body, \
         error_message, sent_at, created_at, updated_at FROM delivery_notices \
         WHERE (? IS NULL OR owner_user_id = ?) ORDER BY id DESC LIMIT ?",
    )
    .bind(owner_user_id)
    .bind(owner_user_id)
    .bind(limit)
    .fetch_all(executor)
    .await
}

/// 清除上下文过期后仍处于待重试或租约中的 `pre_expiry` 资格。
pub async fn fail_pre_expiry_for_binding_token<'e, E>(
    executor: E,
    recipient_binding_id: i64,
    token_hash: &str,
    reason: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_notices SET status = 'failed', error_message = ?, \
         lease_until = NULL, next_retry_at = NULL, updated_at = ? \
         WHERE recipient_binding_id = ? AND notice_type = 'pre_expiry' \
           AND token_hash = ? AND status IN ('pending', 'claimed')",
    )
    .bind(reason)
    .bind(now)
    .bind(recipient_binding_id)
    .bind(token_hash)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 提前提醒窗口结束后终结滞留的 `pending` / 过期租约 `claimed` 记录。
pub async fn expire_stale_pre_expiry<'e, E>(
    executor: E,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_notices n \
         LEFT JOIN recipient_bindings rb ON rb.id = n.recipient_binding_id \
         LEFT JOIN wechat_ilink_accounts w ON w.delivery_account_id = rb.delivery_account_id \
         SET n.status = 'failed', n.error_message = '提前提醒窗口已结束', \
             n.lease_until = NULL, n.next_retry_at = NULL, n.updated_at = ? \
         WHERE n.notice_type = 'pre_expiry' \
           AND (n.status = 'pending' \
             OR (n.status = 'claimed' \
               AND (n.lease_until IS NULL OR n.lease_until <= ?))) \
           AND (rb.id IS NULL \
             OR rb.context_token_hash IS NULL \
             OR n.token_hash IS NULL \
             OR rb.context_token_hash <> n.token_hash \
             OR rb.context_token_stale_at IS NOT NULL \
             OR rb.context_token IS NULL \
             OR rb.context_token_captured_at IS NULL \
             OR w.delivery_account_id IS NULL \
             OR w.context_token_ttl_seconds <= 0 \
             OR TIMESTAMPADD(SECOND, w.context_token_ttl_seconds, \
                  rb.context_token_captured_at) <= ?)",
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 列出到期需要自动重试恢复确认的微信绑定。
pub async fn list_due_recovery_binding_ids<'e, E>(
    executor: E,
    now: NaiveDateTime,
    limit: i64,
) -> Result<Vec<i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar(
        "SELECT DISTINCT n.recipient_binding_id \
         FROM delivery_notices n \
         JOIN recipient_bindings rb ON rb.id = n.recipient_binding_id \
         JOIN recipients r ON r.id = rb.recipient_id \
         JOIN delivery_accounts a ON a.id = rb.delivery_account_id \
         JOIN wechat_ilink_accounts w ON w.delivery_account_id = rb.delivery_account_id \
         WHERE n.notice_type = 'recovery_confirmed' AND n.status = 'pending' \
           AND n.next_retry_at IS NOT NULL AND n.next_retry_at <= ? \
           AND (n.lease_until IS NULL OR n.lease_until <= ?) \
           AND rb.provider = 'wechat_ilink' AND rb.context_recovery_pending = TRUE \
           AND rb.context_token IS NOT NULL AND rb.context_token_hash IS NOT NULL \
           AND rb.context_token_hash = n.token_hash \
           AND rb.context_token_stale_at IS NULL \
           AND rb.context_token_captured_at IS NOT NULL \
           AND r.enabled = TRUE AND a.enabled = TRUE AND w.login_state = 'active' \
         ORDER BY n.recipient_binding_id LIMIT ?",
    )
    .bind(now)
    .bind(now)
    .bind(limit)
    .fetch_all(executor)
    .await
}
