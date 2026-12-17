use super::{ChannelDestination, Executor, MySql, NaiveDateTime};

/// 新通道 destination。
#[derive(Debug, Clone)]
pub struct NewChannelDestination<'a> {
    /// 通道。
    pub channel_id: i64,
    /// provider。
    pub provider: &'a str,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
}

/// 列出通道的全部 provider destination。
pub async fn list_for_channel<'e, E>(
    executor: E,
    channel_id: i64,
) -> Result<Vec<ChannelDestination>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, ChannelDestination>(
        "SELECT id, channel_id, provider, delivery_account_id, created_at, updated_at \
         FROM channel_destinations WHERE channel_id = ? ORDER BY provider, id",
    )
    .bind(channel_id)
    .fetch_all(executor)
    .await
}

/// 查询通道在指定 provider 下的 destination。
pub async fn find_for_channel_provider<'e, E>(
    executor: E,
    channel_id: i64,
    provider: &str,
) -> Result<Option<ChannelDestination>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, ChannelDestination>(
        "SELECT id, channel_id, provider, delivery_account_id, created_at, updated_at \
         FROM channel_destinations WHERE channel_id = ? AND provider = ?",
    )
    .bind(channel_id)
    .bind(provider)
    .fetch_optional(executor)
    .await
}

/// 插入 destination。
pub async fn insert<'e, E>(
    executor: E,
    destination: &NewChannelDestination<'_>,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO channel_destinations \
         (channel_id, provider, delivery_account_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(destination.channel_id)
    .bind(destination.provider)
    .bind(destination.delivery_account_id)
    .bind(destination.created_at)
    .bind(destination.updated_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 删除通道全部 destination。
pub async fn delete_for_channel<'e, E>(executor: E, channel_id: i64) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("DELETE FROM channel_destinations WHERE channel_id = ?")
        .bind(channel_id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// 列出引用指定投递账号的通道。
pub async fn channel_refs_for_account<'e, E>(
    executor: E,
    delivery_account_id: i64,
) -> Result<Vec<(i64, String, String)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as(
        "SELECT c.id, c.hook_type, c.push_source FROM channel_destinations d \
         JOIN channels c ON c.id = d.channel_id \
         WHERE d.delivery_account_id = ? ORDER BY c.id",
    )
    .bind(delivery_account_id)
    .fetch_all(executor)
    .await
}
