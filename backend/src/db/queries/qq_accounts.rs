use super::{DeliveryAccount, Executor, MySql, NaiveDateTime, QqAccount, Row};

/// 新 QQ 账号私有配置。
#[derive(Debug, Clone)]
pub struct NewQqAccount<'a> {
    /// 投递账号。
    pub delivery_account_id: i64,
    /// AppID。
    pub qq_appid: &'a str,
    /// AppSecret（密文）。
    pub qq_app_secret: &'a str,
    /// API 主机。
    pub qq_host: &'a str,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
}

/// 按投递账号查询。
pub async fn find_by_delivery_account_id<'e, E>(
    executor: E,
    delivery_account_id: i64,
) -> Result<Option<QqAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, QqAccount>(
        "SELECT delivery_account_id, qq_appid, qq_app_secret, qq_host, created_at, \
         updated_at FROM qq_accounts WHERE delivery_account_id = ?",
    )
    .bind(delivery_account_id)
    .fetch_optional(executor)
    .await
}

/// 按 AppID 读取启用账号及归属，供 QQ 回调路由。
pub async fn find_enabled_by_appid_with_owner<'e, E>(
    executor: E,
    qq_appid: &str,
) -> Result<Vec<(QqAccount, DeliveryAccount)>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query(
        "SELECT q.delivery_account_id, q.qq_appid, q.qq_app_secret, q.qq_host, \
         q.created_at AS q_created_at, q.updated_at AS q_updated_at, \
         a.id AS a_id, a.owner_user_id, a.name, a.provider, a.enabled, \
         a.created_at AS a_created_at, a.updated_at AS a_updated_at FROM qq_accounts q \
         JOIN delivery_accounts a ON a.id = q.delivery_account_id \
         WHERE q.qq_appid = ? AND a.enabled = TRUE ORDER BY a.id LIMIT 8",
    )
    .bind(qq_appid)
    .fetch_all(executor)
    .await?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let qq = QqAccount {
            delivery_account_id: row.try_get("delivery_account_id")?,
            qq_appid: row.try_get("qq_appid")?,
            qq_app_secret: row.try_get("qq_app_secret")?,
            qq_host: row.try_get("qq_host")?,
            created_at: row.try_get("q_created_at")?,
            updated_at: row.try_get("q_updated_at")?,
        };
        let account = DeliveryAccount {
            id: row.try_get("a_id")?,
            owner_user_id: row.try_get("owner_user_id")?,
            name: row.try_get("name")?,
            provider: row.try_get("provider")?,
            enabled: row.try_get("enabled")?,
            created_at: row.try_get("a_created_at")?,
            updated_at: row.try_get("a_updated_at")?,
        };
        result.push((qq, account));
    }
    Ok(result)
}

/// 同一所有者下是否已有该 AppID。
pub async fn app_id_taken<'e, E>(
    executor: E,
    owner_user_id: i64,
    qq_appid: &str,
    exclude_delivery_account_id: Option<i64>,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM qq_accounts q \
         JOIN delivery_accounts a ON a.id = q.delivery_account_id \
         WHERE a.owner_user_id = ? AND q.qq_appid = ? \
         AND (? IS NULL OR q.delivery_account_id <> ?)",
    )
    .bind(owner_user_id)
    .bind(qq_appid)
    .bind(exclude_delivery_account_id)
    .bind(exclude_delivery_account_id)
    .fetch_one(executor)
    .await?;
    Ok(count > 0)
}

/// 插入 QQ 私有配置。
pub async fn insert<'e, E>(executor: E, account: &NewQqAccount<'_>) -> Result<(), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query(
        "INSERT INTO qq_accounts \
         (delivery_account_id, qq_appid, qq_app_secret, qq_host, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(account.delivery_account_id)
    .bind(account.qq_appid)
    .bind(account.qq_app_secret)
    .bind(account.qq_host)
    .bind(account.created_at)
    .bind(account.updated_at)
    .execute(executor)
    .await?;
    Ok(())
}

/// 更新 QQ 私有配置。
pub async fn update<'e, E>(
    executor: E,
    delivery_account_id: i64,
    qq_appid: &str,
    qq_app_secret: &str,
    qq_host: &str,
    updated_at: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE qq_accounts SET qq_appid = ?, qq_app_secret = ?, qq_host = ?, \
         updated_at = ? WHERE delivery_account_id = ?",
    )
    .bind(qq_appid)
    .bind(qq_app_secret)
    .bind(qq_host)
    .bind(updated_at)
    .bind(delivery_account_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}
