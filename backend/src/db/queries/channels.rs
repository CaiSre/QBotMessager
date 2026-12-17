use super::{
    Channel, ChannelDeliveryConfig, ChannelRuntimeState, Executor, FromRow, MySql,
    NON_PAGINATED_LIST_LIMIT, NaiveDateTime, QueryBuilder, Row, Value, warn_if_list_truncated,
};

/// 新通道的插入参数。
#[derive(Debug, Clone)]
pub struct NewChannel<'a> {
    /// 所属用户。
    pub owner_user_id: i64,
    /// 钩子类型。
    pub hook_type: &'a str,
    /// 推送来源（用户自填）。
    pub push_source: &'a str,
    /// Webhook 凭据哈希。
    pub webhook_token_hash: &'a str,
    /// 是否启用。
    pub enabled: bool,
    /// 钩子附加配置（JSON）。
    pub extra: Option<&'a Value>,
    /// 投递模式。
    pub mode: &'a str,
    /// 主备模式的主 provider。
    pub primary_provider: Option<&'a str>,
    /// 微信待补发窗口（秒）。
    pub wechat_pending_ttl_seconds: i32,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Channel>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, Channel>(
        "SELECT id, owner_user_id, hook_type, push_source, \
         webhook_token_hash, enabled, extra, mode, primary_provider, \
         wechat_pending_ttl_seconds, created_at \
         FROM channels WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按主键读取投递执行所需的通道状态。
pub async fn find_runtime_state<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<ChannelRuntimeState>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, ChannelRuntimeState>(
        "SELECT id, owner_user_id, hook_type, push_source, enabled \
         FROM channels WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按主键读取通道的新投递模式配置。
pub async fn find_delivery_config<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<ChannelDeliveryConfig>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, ChannelDeliveryConfig>(
        "SELECT id, mode, primary_provider, wechat_pending_ttl_seconds \
         FROM channels WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按 webhook token 哈希 + 钩子类型查询启用中的通道（Webhook 鉴权用）。
pub async fn find_enabled_for_hook_type<'e, E>(
    executor: E,
    hook_type: &str,
    webhook_token_hash: &str,
) -> Result<Option<Channel>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, Channel>(
        "SELECT id, owner_user_id, hook_type, push_source, \
         webhook_token_hash, enabled, extra, mode, primary_provider, \
         wechat_pending_ttl_seconds, created_at \
         FROM channels WHERE webhook_token_hash = ? AND hook_type = ? AND enabled = TRUE",
    )
    .bind(webhook_token_hash)
    .bind(hook_type)
    .fetch_optional(executor)
    .await
}

/// 通道列表与所有者展示信息；`owner_user_id` 为 `None` 时返回全部。
pub async fn list_with_owner<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
) -> Result<Vec<(Channel, String, String)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT c.id, c.owner_user_id, c.hook_type, c.push_source, \
         c.webhook_token_hash, c.enabled, c.extra, c.mode, c.primary_provider, \
         c.wechat_pending_ttl_seconds, c.created_at, u.email AS owner_email, \
         u.name AS owner_name FROM channels c JOIN users u ON u.id = c.owner_user_id",
    );
    if let Some(owner_user_id) = owner_user_id {
        qb.push(" WHERE c.owner_user_id = ")
            .push_bind(owner_user_id);
    }
    qb.push(" ORDER BY c.id LIMIT ")
        .push_bind(NON_PAGINATED_LIST_LIMIT);
    let rows = qb.build().fetch_all(executor).await?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        result.push((
            Channel::from_row(&row)?,
            row.try_get("owner_email")?,
            row.try_get("owner_name")?,
        ));
    }
    warn_if_list_truncated("channels", &result);
    Ok(result)
}

/// 插入通道，返回自增主键。
pub async fn insert<'e, E>(executor: E, channel: &NewChannel<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO channels (owner_user_id, hook_type, push_source, \
         webhook_token_hash, enabled, extra, mode, primary_provider, \
         wechat_pending_ttl_seconds, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(channel.owner_user_id)
    .bind(channel.hook_type)
    .bind(channel.push_source)
    .bind(channel.webhook_token_hash)
    .bind(channel.enabled)
    .bind(channel.extra)
    .bind(channel.mode)
    .bind(channel.primary_provider)
    .bind(channel.wechat_pending_ttl_seconds)
    .bind(channel.created_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 停用某个钩子类型下的全部通道；返回受影响行数。
pub async fn disable_for_hook_type<'e, E>(executor: E, hook_type: &str) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("UPDATE channels SET enabled = FALSE WHERE hook_type = ?")
        .bind(hook_type)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// 删除通道。
pub async fn delete<'e, E>(executor: E, id: i64) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("DELETE FROM channels WHERE id = ?")
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// 更新通道的投递模式、主 provider 与微信待补发窗口。
pub async fn update_delivery_config<'e, E>(
    executor: E,
    id: i64,
    mode: &str,
    primary_provider: Option<&str>,
    wechat_pending_ttl_seconds: i32,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE channels SET mode = ?, primary_provider = ?, \
         wechat_pending_ttl_seconds = ? WHERE id = ?",
    )
    .bind(mode)
    .bind(primary_provider)
    .bind(wechat_pending_ttl_seconds)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}
