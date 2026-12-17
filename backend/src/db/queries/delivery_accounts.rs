use super::{
    DeliveryAccount, Executor, FromRow, MySql, NON_PAGINATED_LIST_LIMIT, NaiveDateTime,
    QueryBuilder, Row, warn_if_list_truncated,
};

/// 新投递账号的插入参数。
#[derive(Debug, Clone)]
pub struct NewDeliveryAccount<'a> {
    /// 所属用户。
    pub owner_user_id: i64,
    /// 账号名称。
    pub name: &'a str,
    /// `qq` / `wechat_ilink`。
    pub provider: &'a str,
    /// 是否启用。
    pub enabled: bool,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<DeliveryAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryAccount>(
        "SELECT id, owner_user_id, name, provider, enabled, created_at, updated_at \
         FROM delivery_accounts WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 在事务中锁定投递账号行。
pub async fn find_by_id_for_update<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<DeliveryAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, DeliveryAccount>(
        "SELECT id, owner_user_id, name, provider, enabled, created_at, updated_at \
         FROM delivery_accounts WHERE id = ? FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 新建一个微信 iLink 投递账号主体。
pub async fn insert_wechat<'e, E>(
    executor: E,
    owner_user_id: i64,
    name: &str,
    enabled: bool,
    now: NaiveDateTime,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, 'wechat_ilink', ?, ?, ?)",
    )
    .bind(owner_user_id)
    .bind(name)
    .bind(enabled)
    .bind(now)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 更新微信账号归属并重新启用；名称保持不变。
pub async fn update_owner_and_enabled<'e, E>(
    executor: E,
    id: i64,
    owner_user_id: i64,
    enabled: bool,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE delivery_accounts SET owner_user_id = ?, enabled = ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(owner_user_id)
    .bind(enabled)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 列出某个所有者的全部投递账号。
pub async fn list_for_owner<'e, E>(
    executor: E,
    owner_user_id: i64,
) -> Result<Vec<DeliveryAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query_as::<_, DeliveryAccount>(
        "SELECT id, owner_user_id, name, provider, enabled, created_at, updated_at \
         FROM delivery_accounts WHERE owner_user_id = ? ORDER BY id LIMIT ?",
    )
    .bind(owner_user_id)
    .bind(NON_PAGINATED_LIST_LIMIT)
    .fetch_all(executor)
    .await?;
    warn_if_list_truncated("delivery_accounts", &rows);
    Ok(rows)
}

/// 投递账号列表与所有者展示信息；`owner_user_id` 为 `None` 时返回全部。
pub async fn list_with_owner<'e, E>(
    executor: E,
    owner_user_id: Option<i64>,
) -> Result<Vec<(DeliveryAccount, String, String)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT a.id, a.owner_user_id, a.name, a.provider, a.enabled, \
         a.created_at, a.updated_at, u.email AS owner_email, u.name AS owner_name \
         FROM delivery_accounts a \
         JOIN users u ON u.id = a.owner_user_id",
    );
    if let Some(owner_user_id) = owner_user_id {
        qb.push(" WHERE a.owner_user_id = ")
            .push_bind(owner_user_id);
    }
    qb.push(" ORDER BY a.id LIMIT ")
        .push_bind(NON_PAGINATED_LIST_LIMIT);
    let rows = qb.build().fetch_all(executor).await?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        result.push((
            DeliveryAccount::from_row(&row)?,
            row.try_get("owner_email")?,
            row.try_get("owner_name")?,
        ));
    }
    warn_if_list_truncated("delivery_accounts", &result);
    Ok(result)
}

/// 同一所有者下是否已有同名账号。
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
        "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts \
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

/// 串行化同一所有者的账号唯一性检查与写入。
pub async fn lock_owner<'e, E>(executor: E, owner_user_id: i64) -> Result<(), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query("SELECT id FROM users WHERE id = ? FOR UPDATE")
        .bind(owner_user_id)
        .fetch_one(executor)
        .await?;
    Ok(())
}

/// 插入账号并返回主键。
pub async fn insert<'e, E>(
    executor: E,
    account: &NewDeliveryAccount<'_>,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO delivery_accounts \
         (owner_user_id, name, provider, enabled, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(account.owner_user_id)
    .bind(account.name)
    .bind(account.provider)
    .bind(account.enabled)
    .bind(account.created_at)
    .bind(account.updated_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 更新账号名称与启用状态。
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
    let result = sqlx::query(
        "UPDATE delivery_accounts SET name = ?, enabled = ?, updated_at = ? WHERE id = ?",
    )
    .bind(name)
    .bind(enabled)
    .bind(updated_at)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 删除账号。
pub async fn delete<'e, E>(executor: E, id: i64) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("DELETE FROM delivery_accounts WHERE id = ?")
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}
