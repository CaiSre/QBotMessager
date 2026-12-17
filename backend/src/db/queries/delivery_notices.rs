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
         lease_until = NULL, updated_at = ? WHERE id = ?",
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
         lease_until = NULL, updated_at = ? \
         WHERE id = ?",
    )
    .bind(error_message)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 以租约领取提醒；已有记录仅在 pending 或租约过期时可重新领取。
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
         attempts = attempts + 1, owner_user_id = ?, recipient_id = ?, delivery_id = ?, \
         channel_id = ?, recipient_binding_id = ?, notice_type = ?, token_hash = ?, \
         title = ?, body = ?, error_message = NULL, updated_at = ? \
         WHERE dedupe_key = ? \
         AND (status = 'pending' \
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
         error_message = ?, updated_at = ? WHERE id = ? AND status = 'claimed'",
    )
    .bind(error_message)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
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
         attempts, title, body, \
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
         attempts, title, body, \
         error_message, sent_at, created_at, updated_at FROM delivery_notices \
         WHERE (? IS NULL OR owner_user_id = ?) ORDER BY id DESC LIMIT ?",
    )
    .bind(owner_user_id)
    .bind(owner_user_id)
    .bind(limit)
    .fetch_all(executor)
    .await
}
