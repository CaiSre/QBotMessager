use super::{ChannelTarget, Executor, MySql, NaiveDateTime};

/// 新通道目标。
#[derive(Debug, Clone)]
pub struct NewChannelTarget<'a> {
    /// 通道。
    pub channel_id: i64,
    /// provider。
    pub provider: &'a str,
    /// 目标类型。
    pub target_kind: &'a str,
    /// 接收人。
    pub recipient_id: Option<i64>,
    /// QQ 群 openid。
    pub qq_group_openid: Option<&'a str>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 列出通道的全部目标。
pub async fn list_for_channel<'e, E>(
    executor: E,
    channel_id: i64,
) -> Result<Vec<ChannelTarget>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, ChannelTarget>(
        "SELECT id, channel_id, provider, target_kind, recipient_id, qq_group_openid, \
         created_at FROM channel_targets WHERE channel_id = ? ORDER BY id",
    )
    .bind(channel_id)
    .fetch_all(executor)
    .await
}

/// 插入通道目标。
pub async fn insert<'e, E>(executor: E, target: &NewChannelTarget<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO channel_targets \
         (channel_id, provider, target_kind, recipient_id, qq_group_openid, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(target.channel_id)
    .bind(target.provider)
    .bind(target.target_kind)
    .bind(target.recipient_id)
    .bind(target.qq_group_openid)
    .bind(target.created_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 删除通道全部目标。
pub async fn delete_for_channel<'e, E>(executor: E, channel_id: i64) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("DELETE FROM channel_targets WHERE channel_id = ?")
        .bind(channel_id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// 列出引用指定接收人的通道。
pub async fn channel_refs_for_recipient<'e, E>(
    executor: E,
    recipient_id: i64,
) -> Result<Vec<(i64, String, String)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as(
        "SELECT DISTINCT c.id, c.hook_type, c.push_source FROM channel_targets t \
         JOIN channels c ON c.id = t.channel_id \
         WHERE t.recipient_id = ? ORDER BY c.id",
    )
    .bind(recipient_id)
    .fetch_all(executor)
    .await
}
