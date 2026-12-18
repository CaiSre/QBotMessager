use super::{Executor, MySql, NaiveDateTime, RecipientBindSession};

/// 新绑定会话。
#[derive(Debug, Clone)]
pub struct NewRecipientBindSession<'a> {
    /// 绑定码哈希。
    pub code_hash: &'a str,
    /// 发起人。
    pub created_by: i64,
    /// 接收人。
    pub recipient_id: i64,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// provider。
    pub provider: &'a str,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
    /// 过期时间。
    pub expires_at: NaiveDateTime,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<RecipientBindSession>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, RecipientBindSession>(
        "SELECT id, code_hash, created_by, recipient_id, delivery_account_id, provider, \
         status, attempts, binding_id, created_at, updated_at, expires_at, completed_at \
         FROM recipient_bind_sessions WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 在事务中按主键锁定会话。
pub async fn find_by_id_for_update<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<RecipientBindSession>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, RecipientBindSession>(
        "SELECT id, code_hash, created_by, recipient_id, delivery_account_id, provider, \
         status, attempts, binding_id, created_at, updated_at, expires_at, completed_at \
         FROM recipient_bind_sessions WHERE id = ? FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按绑定码哈希查询。
pub async fn find_by_code_hash<'e, E>(
    executor: E,
    code_hash: &str,
) -> Result<Option<RecipientBindSession>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, RecipientBindSession>(
        "SELECT id, code_hash, created_by, recipient_id, delivery_account_id, provider, \
         status, attempts, binding_id, created_at, updated_at, expires_at, completed_at \
         FROM recipient_bind_sessions WHERE code_hash = ?",
    )
    .bind(code_hash)
    .fetch_optional(executor)
    .await
}

/// 在事务中按绑定码哈希锁定会话。
pub async fn find_by_code_hash_for_update<'e, E>(
    executor: E,
    code_hash: &str,
) -> Result<Option<RecipientBindSession>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, RecipientBindSession>(
        "SELECT id, code_hash, created_by, recipient_id, delivery_account_id, provider, \
         status, attempts, binding_id, created_at, updated_at, expires_at, completed_at \
         FROM recipient_bind_sessions WHERE code_hash = ? FOR UPDATE",
    )
    .bind(code_hash)
    .fetch_optional(executor)
    .await
}

/// 插入绑定会话并返回主键。
pub async fn insert<'e, E>(
    executor: E,
    session: &NewRecipientBindSession<'_>,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO recipient_bind_sessions \
         (code_hash, created_by, recipient_id, delivery_account_id, provider, \
          created_at, updated_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(session.code_hash)
    .bind(session.created_by)
    .bind(session.recipient_id)
    .bind(session.delivery_account_id)
    .bind(session.provider)
    .bind(session.created_at)
    .bind(session.updated_at)
    .bind(session.expires_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 同一账号/provider 下尚未使用的会话数。
pub async fn unused_count<'e, E>(
    executor: E,
    delivery_account_id: i64,
    provider: &str,
    now: NaiveDateTime,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions \
         WHERE delivery_account_id = ? AND provider = ? \
         AND status = 'pending' AND expires_at > ?",
    )
    .bind(delivery_account_id)
    .bind(provider)
    .bind(now)
    .fetch_one(executor)
    .await?;
    Ok(count)
}

/// 把指定会话标记为过期。
pub async fn expire_pending<'e, E>(
    executor: E,
    id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bind_sessions SET status = 'expired', completed_at = ?, \
         updated_at = ? WHERE id = ? AND status = 'pending' AND expires_at <= ?",
    )
    .bind(now)
    .bind(now)
    .bind(id)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 条件消费绑定码；成功返回受影响行数。
pub async fn mark_bound<'e, E>(
    executor: E,
    id: i64,
    binding_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bind_sessions SET status = 'bound', binding_id = ?, \
         updated_at = ?, completed_at = ? WHERE id = ? AND status = 'pending' \
         AND expires_at > ?",
    )
    .bind(binding_id)
    .bind(now)
    .bind(now)
    .bind(id)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 标记冲突或阻断。
pub async fn set_status<'e, E>(
    executor: E,
    id: i64,
    status: &str,
    binding_id: Option<i64>,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bind_sessions SET status = ?, binding_id = ?, updated_at = ?, \
         completed_at = ? WHERE id = ? AND status = 'pending'",
    )
    .bind(status)
    .bind(binding_id)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 删除刚创建、尚未交付给用户的绑定会话（如分享链接生成失败）。
pub async fn delete_pending_by_id<'e, E>(executor: E, id: i64) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result =
        sqlx::query("DELETE FROM recipient_bind_sessions WHERE id = ? AND status = 'pending'")
            .bind(id)
            .execute(executor)
            .await?;
    Ok(result.rows_affected())
}

/// 解绑时取消仍在等待的绑定会话。
pub async fn cancel_for_recipient_account_provider<'e, E>(
    executor: E,
    recipient_id: i64,
    delivery_account_id: i64,
    provider: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bind_sessions SET status = 'cancelled', updated_at = ?, \
         completed_at = ? WHERE recipient_id = ? AND delivery_account_id = ? \
         AND provider = ? AND status = 'pending'",
    )
    .bind(now)
    .bind(now)
    .bind(recipient_id)
    .bind(delivery_account_id)
    .bind(provider)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 原子累计一次失败；达到上限时立即失效。
pub async fn record_failure<'e, E>(
    executor: E,
    id: i64,
    now: NaiveDateTime,
    max_failures: i32,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bind_sessions SET \
         status = CASE WHEN attempts + 1 >= ? THEN 'invalidated' ELSE status END, \
         completed_at = CASE WHEN attempts + 1 >= ? THEN ? ELSE completed_at END, \
         attempts = attempts + 1, \
         updated_at = ? WHERE id = ? AND status = 'pending'",
    )
    .bind(max_failures)
    .bind(max_failures)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 未知绑定码到达时，累计该账号/provider 下所有未完成会话的失败次数。
pub async fn increment_pending_failures_for_account<'e, E>(
    executor: E,
    delivery_account_id: i64,
    provider: &str,
    now: NaiveDateTime,
    max_failures: i32,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE recipient_bind_sessions SET \
         status = CASE WHEN attempts + 1 >= ? THEN 'invalidated' ELSE status END, \
         completed_at = CASE WHEN attempts + 1 >= ? THEN ? ELSE completed_at END, \
         attempts = attempts + 1, \
         updated_at = ? \
         WHERE delivery_account_id = ? AND provider = ? AND status = 'pending'",
    )
    .bind(max_failures)
    .bind(max_failures)
    .bind(now)
    .bind(now)
    .bind(delivery_account_id)
    .bind(provider)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}
