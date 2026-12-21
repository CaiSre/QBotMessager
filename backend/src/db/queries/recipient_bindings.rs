use super::{Executor, MySql, NaiveDateTime, QueryBuilder, RecipientBinding};

/// 新绑定参数。
#[derive(Debug, Clone)]
pub struct NewRecipientBinding<'a> {
    /// 接收人。
    pub recipient_id: i64,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// provider。
    pub provider: &'a str,
    /// 平台用户 ID（密文）。
    pub platform_user_id: &'a str,
    /// 平台用户查找哈希。
    pub platform_user_hash: &'a str,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
}

/// 锁定接收人绑定行，作为同一绑定的待补发恢复互斥锁。
pub async fn lock_by_id<'e, E>(executor: E, id: i64) -> Result<Option<i64>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar("SELECT id FROM recipient_bindings WHERE id = ? FOR UPDATE")
        .bind(id)
        .fetch_optional(executor)
        .await
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<RecipientBinding>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, RecipientBinding>(
        "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
         platform_user_hash, context_token, context_token_hash, \
         context_token_captured_at, context_token_stale_at, context_token_send_count, \
         keepalive_enabled, context_recovery_pending, \
         created_at, updated_at \
         FROM recipient_bindings WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按主键批量查询。
pub async fn find_by_ids<'e, E>(
    executor: E,
    ids: &[i64],
) -> Result<Vec<RecipientBinding>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
         platform_user_hash, context_token, context_token_hash, \
         context_token_captured_at, context_token_stale_at, context_token_send_count, \
         keepalive_enabled, context_recovery_pending, \
         created_at, updated_at \
         FROM recipient_bindings WHERE id IN (",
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

/// 按投递账号与平台用户哈希查询。
pub async fn find_for_account_identity<'e, E>(
    executor: E,
    delivery_account_id: i64,
    provider: &str,
    platform_user_hash: &str,
) -> Result<Option<RecipientBinding>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, RecipientBinding>(
        "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
         platform_user_hash, context_token, context_token_hash, \
         context_token_captured_at, context_token_stale_at, context_token_send_count, \
         keepalive_enabled, context_recovery_pending, \
         created_at, updated_at \
         FROM recipient_bindings \
         WHERE delivery_account_id = ? AND provider = ? AND platform_user_hash = ?",
    )
    .bind(delivery_account_id)
    .bind(provider)
    .bind(platform_user_hash)
    .fetch_optional(executor)
    .await
}

/// 列出某个逻辑接收人的全部平台绑定。
pub async fn list_for_recipient<'e, E>(
    executor: E,
    recipient_id: i64,
) -> Result<Vec<RecipientBinding>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, RecipientBinding>(
        "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
         platform_user_hash, context_token, context_token_hash, \
         context_token_captured_at, context_token_stale_at, context_token_send_count, \
         keepalive_enabled, context_recovery_pending, \
         created_at, updated_at \
         FROM recipient_bindings WHERE recipient_id = ? ORDER BY delivery_account_id, id",
    )
    .bind(recipient_id)
    .fetch_all(executor)
    .await
}

/// 读取接收人在指定账号与 provider 下的绑定。
pub async fn find_for_recipient_account_provider<'e, E>(
    executor: E,
    recipient_id: i64,
    delivery_account_id: i64,
    provider: &str,
) -> Result<Option<RecipientBinding>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, RecipientBinding>(
        "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
         platform_user_hash, context_token, context_token_hash, \
         context_token_captured_at, context_token_stale_at, context_token_send_count, \
         keepalive_enabled, context_recovery_pending, \
         created_at, updated_at \
         FROM recipient_bindings \
         WHERE recipient_id = ? AND delivery_account_id = ? AND provider = ?",
    )
    .bind(recipient_id)
    .bind(delivery_account_id)
    .bind(provider)
    .fetch_optional(executor)
    .await
}

/// 批量读取一组接收人在指定投递账号与 provider 下的绑定。
pub async fn list_for_recipient_accounts<'e, E>(
    executor: E,
    recipient_ids: &[i64],
    accounts: &[(i64, &str)],
) -> Result<Vec<RecipientBinding>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    if recipient_ids.is_empty() || accounts.is_empty() {
        return Ok(Vec::new());
    }
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
         platform_user_hash, context_token, context_token_hash, \
         context_token_captured_at, context_token_stale_at, context_token_send_count, \
         keepalive_enabled, context_recovery_pending, \
         created_at, updated_at \
         FROM recipient_bindings WHERE recipient_id IN (",
    );
    {
        let mut separated = qb.separated(", ");
        for recipient_id in recipient_ids {
            separated.push_bind(recipient_id);
        }
    }
    qb.push(") AND (delivery_account_id, provider) IN (");
    {
        let mut separated = qb.separated(", ");
        for (account_id, provider) in accounts {
            separated
                .push("(")
                .push_bind_unseparated(*account_id)
                .push_unseparated(", ")
                .push_bind_unseparated(*provider)
                .push_unseparated(")");
        }
    }
    qb.push(")");
    qb.build_query_as().fetch_all(executor).await
}

/// 插入绑定。
pub async fn insert<'e, E>(
    executor: E,
    binding: &NewRecipientBinding<'_>,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO recipient_bindings \
         (recipient_id, delivery_account_id, provider, platform_user_id, \
          platform_user_hash, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(binding.recipient_id)
    .bind(binding.delivery_account_id)
    .bind(binding.provider)
    .bind(binding.platform_user_id)
    .bind(binding.platform_user_hash)
    .bind(binding.created_at)
    .bind(binding.updated_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 删除接收人在指定账号与 provider 下的绑定。
pub async fn delete_for_recipient_account_provider<'e, E>(
    executor: E,
    recipient_id: i64,
    delivery_account_id: i64,
    provider: &str,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "DELETE FROM recipient_bindings \
         WHERE recipient_id = ? AND delivery_account_id = ? AND provider = ?",
    )
    .bind(recipient_id)
    .bind(delivery_account_id)
    .bind(provider)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 登录轮换后把该账号下微信上下文统一标记 stale。
pub async fn mark_context_stale_for_account<'e, E>(
    executor: E,
    delivery_account_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bindings SET context_token_stale_at = ?, updated_at = ? \
         WHERE delivery_account_id = ? AND provider = 'wechat_ilink' \
        AND context_token IS NOT NULL AND context_token_stale_at IS NULL",
    )
    .bind(now)
    .bind(now)
    .bind(delivery_account_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 插入微信绑定并返回主键。
#[allow(clippy::too_many_arguments)]
pub async fn insert_wechat<'e, E>(
    executor: E,
    recipient_id: i64,
    delivery_account_id: i64,
    platform_user_id: &str,
    platform_user_hash: &str,
    context_token: Option<&str>,
    context_token_hash: Option<&str>,
    captured_at: Option<NaiveDateTime>,
    now: NaiveDateTime,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO recipient_bindings \
         (recipient_id, delivery_account_id, provider, platform_user_id, \
          platform_user_hash, context_token, context_token_hash, context_token_captured_at, \
          created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(recipient_id)
    .bind(delivery_account_id)
    .bind(platform_user_id)
    .bind(platform_user_hash)
    .bind(context_token)
    .bind(context_token_hash)
    .bind(captured_at)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 刷新微信绑定的上下文 token。
pub async fn update_context_token<'e, E>(
    executor: E,
    id: i64,
    cipher: &str,
    hash: &str,
    captured_at: NaiveDateTime,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bindings SET context_token = ?, context_token_hash = ?, \
         context_token_captured_at = ?, context_token_stale_at = NULL, \
         context_token_send_count = 0, updated_at = ? \
         WHERE id = ?",
    )
    .bind(cipher)
    .bind(hash)
    .bind(captured_at)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 更新微信绑定级保活提醒开关。
pub async fn set_keepalive_enabled<'e, E>(
    executor: E,
    recipient_id: i64,
    delivery_account_id: i64,
    enabled: bool,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bindings SET keepalive_enabled = ?, updated_at = ? \
         WHERE recipient_id = ? AND delivery_account_id = ? \
         AND provider = 'wechat_ilink'",
    )
    .bind(enabled)
    .bind(now)
    .bind(recipient_id)
    .bind(delivery_account_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 微信出站成功后递增当前 token 的出站计数。
pub async fn increment_context_token_send_count<'e, E>(
    executor: E,
    id: i64,
    expected_hash: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bindings SET context_token_send_count = context_token_send_count + 1, \
         updated_at = ? WHERE id = ? AND provider = 'wechat_ilink' \
         AND context_token_hash = ?",
    )
    .bind(now)
    .bind(id)
    .bind(expected_hash)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 标记当前微信绑定等待恢复确认。
pub async fn mark_context_recovery_pending<'e, E>(
    executor: E,
    id: i64,
    expected_hash: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bindings SET context_recovery_pending = TRUE, updated_at = ? \
         WHERE id = ? AND provider = 'wechat_ilink' AND context_token_hash = ?",
    )
    .bind(now)
    .bind(id)
    .bind(expected_hash)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 当前微信上下文的恢复确认已结算。
pub async fn clear_context_recovery_pending<'e, E>(
    executor: E,
    id: i64,
    expected_hash: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bindings SET context_recovery_pending = FALSE, updated_at = ? \
         WHERE id = ? AND provider = 'wechat_ilink' AND context_token_hash = ? \
           AND context_recovery_pending = TRUE",
    )
    .bind(now)
    .bind(id)
    .bind(expected_hash)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 账号被通道、绑定或待完成绑定会话引用的数量。
pub async fn reference_counts<'e, E>(
    executor: E,
    delivery_account_id: i64,
) -> Result<(i64, i64, i64), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let row: (i64, i64, i64) = sqlx::query_as(
        "SELECT \
         (SELECT CAST(COUNT(*) AS SIGNED) FROM channel_destinations \
          WHERE delivery_account_id = ?) AS channels, \
         (SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings \
          WHERE delivery_account_id = ?) AS bindings, \
         (SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions \
          WHERE delivery_account_id = ? AND status = 'pending' AND expires_at > NOW()) \
          AS sessions",
    )
    .bind(delivery_account_id)
    .bind(delivery_account_id)
    .bind(delivery_account_id)
    .fetch_one(executor)
    .await?;
    Ok(row)
}
