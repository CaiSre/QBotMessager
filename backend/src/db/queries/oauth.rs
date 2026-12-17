use super::{
    AuthIdentity, Executor, MySql, NON_PAGINATED_LIST_LIMIT, NaiveDateTime, OAuthProvider,
    warn_if_list_truncated,
};

/// 新 OAuth 绑定的插入参数。
#[derive(Debug, Clone)]
pub struct NewAuthIdentity<'a> {
    /// 本地用户。
    pub user_id: i64,
    /// 提供方标识。
    pub provider: &'a str,
    /// 提供方侧用户 ID。
    pub provider_user_id: &'a str,
    /// 提供方侧登录名。
    pub provider_login: Option<&'a str>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 全部启用的提供方。
pub async fn list_enabled<'e, E>(executor: E) -> Result<Vec<OAuthProvider>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, OAuthProvider>(
        "SELECT id, `key`, display_name, client_id, client_secret, authorization_url, \
         token_url, userinfo_url, scopes, email_field, id_field, name_field, enabled, \
         email_verified, created_at FROM oauth_providers WHERE enabled = TRUE ORDER BY id",
    )
    .fetch_all(executor)
    .await
}

/// 全部提供方（管理端）。
pub async fn list_all<'e, E>(executor: E) -> Result<Vec<OAuthProvider>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query_as::<_, OAuthProvider>(
        "SELECT id, `key`, display_name, client_id, client_secret, authorization_url, \
         token_url, userinfo_url, scopes, email_field, id_field, name_field, enabled, \
         email_verified, created_at FROM oauth_providers ORDER BY id LIMIT ?",
    )
    .bind(NON_PAGINATED_LIST_LIMIT)
    .fetch_all(executor)
    .await?;
    warn_if_list_truncated("oauth_providers", &rows);
    Ok(rows)
}

/// 按标识查询。
pub async fn find_by_key<'e, E>(
    executor: E,
    key: &str,
) -> Result<Option<OAuthProvider>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, OAuthProvider>(
        "SELECT id, `key`, display_name, client_id, client_secret, authorization_url, \
         token_url, userinfo_url, scopes, email_field, id_field, name_field, enabled, \
         email_verified, created_at FROM oauth_providers WHERE `key` = ?",
    )
    .bind(key)
    .fetch_optional(executor)
    .await
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<OAuthProvider>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, OAuthProvider>(
        "SELECT id, `key`, display_name, client_id, client_secret, authorization_url, \
         token_url, userinfo_url, scopes, email_field, id_field, name_field, enabled, \
         email_verified, created_at FROM oauth_providers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按标识查询启用中的提供方。
pub async fn find_enabled_by_key<'e, E>(
    executor: E,
    key: &str,
) -> Result<Option<OAuthProvider>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, OAuthProvider>(
        "SELECT id, `key`, display_name, client_id, client_secret, authorization_url, \
         token_url, userinfo_url, scopes, email_field, id_field, name_field, enabled, \
         email_verified, created_at FROM oauth_providers \
         WHERE `key` = ? AND enabled = TRUE",
    )
    .bind(key)
    .fetch_optional(executor)
    .await
}

/// 按 (provider, provider_user_id) 查询账号绑定。
pub async fn find_identity<'e, E>(
    executor: E,
    provider: &str,
    provider_user_id: &str,
) -> Result<Option<AuthIdentity>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, AuthIdentity>(
        "SELECT id, user_id, provider, provider_user_id, provider_login, created_at \
         FROM auth_identities WHERE provider = ? AND provider_user_id = ?",
    )
    .bind(provider)
    .bind(provider_user_id)
    .fetch_optional(executor)
    .await
}

/// 插入账号绑定，返回自增主键。
pub async fn insert_identity<'e, E>(
    executor: E,
    identity: &NewAuthIdentity<'_>,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO auth_identities (user_id, provider, provider_user_id, provider_login, \
         created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(identity.user_id)
    .bind(identity.provider)
    .bind(identity.provider_user_id)
    .bind(identity.provider_login)
    .bind(identity.created_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 按主键查询账号绑定（校验归属时使用）。
pub async fn find_identity_by_id<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<AuthIdentity>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, AuthIdentity>(
        "SELECT id, user_id, provider, provider_user_id, provider_login, created_at \
         FROM auth_identities WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 列出用户在全部提供方下的账号绑定。
pub async fn list_identities_for_user<'e, E>(
    executor: E,
    user_id: i64,
) -> Result<Vec<AuthIdentity>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, AuthIdentity>(
        "SELECT id, user_id, provider, provider_user_id, provider_login, created_at \
         FROM auth_identities WHERE user_id = ? ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(executor)
    .await
}

/// 按主键删除账号绑定，返回是否删除了记录。
pub async fn delete_identity<'e, E>(executor: E, id: i64) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("DELETE FROM auth_identities WHERE id = ?")
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// 统计用户名下账号绑定的数量（与通行密钥计数同型）。
pub async fn count_identities_for_user<'e, E>(executor: E, user_id: i64) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM auth_identities WHERE user_id = ?")
        .bind(user_id)
        .fetch_one(executor)
        .await?;
    Ok(count)
}
