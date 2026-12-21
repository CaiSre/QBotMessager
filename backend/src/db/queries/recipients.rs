use super::{
    Executor, FromRow, MySql, NON_PAGINATED_LIST_LIMIT, NaiveDateTime, QueryBuilder, Recipient,
    Row, WechatKeepaliveCandidate, warn_if_list_truncated,
};

/// 新接收人的插入参数。
#[derive(Debug, Clone)]
pub struct NewRecipient<'a> {
    /// 所属用户。
    pub owner_user_id: i64,
    /// 名称。
    pub name: &'a str,
    /// 是否启用。
    pub enabled: bool,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Recipient>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, Recipient>(
        "SELECT id, owner_user_id, name, enabled, created_at, updated_at \
         FROM recipients WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按主键批量查询。
pub async fn find_by_ids<'e, E>(executor: E, ids: &[i64]) -> Result<Vec<Recipient>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT id, owner_user_id, name, enabled, created_at, updated_at \
         FROM recipients WHERE id IN (",
    );
    {
        let mut separated = qb.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
    }
    qb.push(")");
    qb.build_query_as().fetch_all(executor).await
}

/// 列出某个所有者的全部逻辑接收人。
pub async fn list_for_owner<'e, E>(
    executor: E,
    owner_user_id: i64,
) -> Result<Vec<Recipient>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query_as::<_, Recipient>(
        "SELECT id, owner_user_id, name, enabled, created_at, updated_at \
         FROM recipients WHERE owner_user_id = ? ORDER BY id LIMIT ?",
    )
    .bind(owner_user_id)
    .bind(NON_PAGINATED_LIST_LIMIT)
    .fetch_all(executor)
    .await?;
    warn_if_list_truncated("recipients", &rows);
    Ok(rows)
}

/// 列出开启保活、已进入时间提醒窗口且尚未消费 `pre_expiry` 的微信绑定。
pub async fn list_due_keepalive<'e, E>(
    executor: E,
    now: NaiveDateTime,
    limit: i64,
) -> Result<Vec<WechatKeepaliveCandidate>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    list_due_keepalive_with_quota(executor, now, limit, 10, 9).await
}

/// 按当前额度策略列出保活候选：额度提醒条件已达到或待重试退避中的绑定跳过。
pub async fn list_due_keepalive_with_quota<'e, E>(
    executor: E,
    now: NaiveDateTime,
    limit: i64,
    send_limit: i32,
    reminder_at: i32,
) -> Result<Vec<WechatKeepaliveCandidate>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatKeepaliveCandidate>(
        "SELECT r.owner_user_id, r.id AS recipient_id, rb.id AS recipient_binding_id, \
         rb.delivery_account_id, rb.context_token_hash \
         FROM recipient_bindings rb \
         JOIN recipients r ON r.id = rb.recipient_id \
         JOIN delivery_accounts a ON a.id = rb.delivery_account_id \
         JOIN wechat_ilink_accounts w ON w.delivery_account_id = rb.delivery_account_id \
         WHERE r.enabled = TRUE AND rb.provider = 'wechat_ilink' \
           AND rb.keepalive_enabled = TRUE \
           AND rb.context_recovery_pending = FALSE \
           AND rb.context_token IS NOT NULL AND rb.context_token_hash IS NOT NULL \
           AND rb.context_token_captured_at IS NOT NULL \
           AND rb.context_token_stale_at IS NULL \
           AND a.enabled = TRUE AND w.login_state = 'active' \
           AND w.context_token_ttl_seconds > 0 \
           AND w.context_token_remind_before_seconds >= 0 \
           AND w.context_token_remind_before_seconds < w.context_token_ttl_seconds \
           AND (? <= 1 OR ? <= 0 OR rb.context_token_send_count < ?) \
           AND TIMESTAMPADD( \
                 SECOND, \
                 w.context_token_ttl_seconds - w.context_token_remind_before_seconds, \
                 rb.context_token_captured_at) <= ? \
           AND TIMESTAMPADD( \
                 SECOND, \
                 w.context_token_ttl_seconds, \
                 rb.context_token_captured_at) > ? \
           AND NOT EXISTS ( \
             SELECT 1 FROM delivery_notices n \
             WHERE n.recipient_binding_id = rb.id \
               AND n.notice_type = 'pre_expiry' \
               AND n.token_hash = rb.context_token_hash \
               AND (n.status IN ('sent', 'failed') \
                 OR (n.status = 'pending' \
                   AND n.next_retry_at IS NOT NULL AND n.next_retry_at > ?) \
                 OR (n.status = 'claimed' \
                   AND (n.lease_until IS NULL OR n.lease_until > ?))) \
           ) \
         ORDER BY rb.id LIMIT ?",
    )
    .bind(send_limit)
    .bind(reminder_at)
    .bind(reminder_at)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(limit)
    .fetch_all(executor)
    .await
}

/// 接收人列表与所有者展示信息；`owner_user_id` 为 `None` 时返回全部。
pub async fn list_with_owner<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
) -> Result<Vec<(Recipient, String, String)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT r.id, r.owner_user_id, r.name, r.enabled, \
         r.created_at, r.updated_at, \
         u.email AS owner_email, u.name AS owner_name \
         FROM recipients r JOIN users u ON u.id = r.owner_user_id",
    );
    if let Some(owner_user_id) = owner_user_id {
        qb.push(" WHERE r.owner_user_id = ")
            .push_bind(owner_user_id);
    }
    qb.push(" ORDER BY r.id LIMIT ")
        .push_bind(NON_PAGINATED_LIST_LIMIT);
    let rows = qb.build().fetch_all(executor).await?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        result.push((
            Recipient::from_row(&row)?,
            row.try_get("owner_email")?,
            row.try_get("owner_name")?,
        ));
    }
    warn_if_list_truncated("recipients", &result);
    Ok(result)
}

/// 同一所有者下是否已有同名接收人。
pub async fn name_taken<'e, E>(
    executor: E,
    owner_user_id: i64,
    name: &str,
    exclude_id: Option<i64>,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipients \
         WHERE owner_user_id = ? AND name = ? AND (? IS NULL OR id <> ?)",
    )
    .bind(owner_user_id)
    .bind(name)
    .bind(exclude_id)
    .bind(exclude_id)
    .fetch_one(executor)
    .await?;
    Ok(count > 0)
}

/// 插入接收人。
pub async fn insert<'e, E>(executor: E, recipient: &NewRecipient<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(recipient.owner_user_id)
    .bind(recipient.name)
    .bind(recipient.enabled)
    .bind(recipient.created_at)
    .bind(recipient.updated_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 更新名称与启用状态。
pub async fn update_name_enabled<'e, E>(
    executor: E,
    id: i64,
    name: &str,
    enabled: bool,
    updated_at: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result =
        sqlx::query("UPDATE recipients SET name = ?, enabled = ?, updated_at = ? WHERE id = ?")
            .bind(name)
            .bind(enabled)
            .bind(updated_at)
            .bind(id)
            .execute(executor)
            .await?;
    Ok(result.rows_affected())
}

/// 删除接收人；绑定与目标引用由外键处理，调用方应先检查目标引用。
pub async fn delete<'e, E>(executor: E, id: i64) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("DELETE FROM recipients WHERE id = ?")
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}
