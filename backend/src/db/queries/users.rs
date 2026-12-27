use super::{
    Executor, MySql, NON_PAGINATED_LIST_LIMIT, NaiveDateTime, User, warn_if_list_truncated,
};

/// 新账号的插入参数。
#[derive(Debug, Clone)]
pub struct NewUser<'a> {
    /// 邮箱（已规范化为小写）。
    pub email: &'a str,
    /// 用户名。
    pub name: &'a str,
    /// 密码哈希；OAuth 创建的账号为 `None`。
    pub password_hash: Option<&'a str>,
    /// 角色。
    pub role: &'a str,
    /// 状态。
    pub status: &'a str,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 按主键查询。
pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<User>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, User>(
        "SELECT id, email, name, password_hash, role, status, last_login_at, created_at \
         FROM users WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 按邮箱查询（邮箱库内均为小写）。
pub async fn find_by_email<'e, E>(executor: E, email: &str) -> Result<Option<User>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, User>(
        "SELECT id, email, name, password_hash, role, status, last_login_at, created_at \
         FROM users WHERE email = ?",
    )
    .bind(email)
    .fetch_optional(executor)
    .await
}

/// 按用户名忽略大小写查询；同名账号理论上可能重复，取最早注册的一个。
pub async fn find_by_name_ci<'e, E>(executor: E, name: &str) -> Result<Option<User>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, User>(
        "SELECT id, email, name, password_hash, role, status, last_login_at, created_at \
         FROM users WHERE LOWER(name) = ? ORDER BY id LIMIT 1",
    )
    .bind(name.to_lowercase())
    .fetch_optional(executor)
    .await
}

/// 邮箱是否已被占用；`exclude_user_id` 用于资料更新时排除自己。
pub async fn email_taken<'e, E>(
    executor: E,
    email: &str,
    exclude_user_id: Option<i64>,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let row: Option<(i64,)> = match exclude_user_id {
        Some(user_id) => {
            sqlx::query_as("SELECT id FROM users WHERE email = ? AND id <> ? LIMIT 1")
                .bind(email)
                .bind(user_id)
                .fetch_optional(executor)
                .await?
        }
        None => {
            sqlx::query_as("SELECT id FROM users WHERE email = ? LIMIT 1")
                .bind(email)
                .fetch_optional(executor)
                .await?
        }
    };
    Ok(row.is_some())
}

/// 用户名是否已被占用（忽略大小写）。
///
/// 条件写成 `LOWER(name) = ?`，与库上的函数唯一索引 `uq_users_name_lower` 对齐。
pub async fn name_taken<'e, E>(
    executor: E,
    name: &str,
    exclude_user_id: Option<i64>,
) -> Result<bool, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let lowered = name.to_lowercase();
    let row: Option<(i64,)> = match exclude_user_id {
        Some(user_id) => {
            sqlx::query_as("SELECT id FROM users WHERE LOWER(name) = ? AND id <> ? LIMIT 1")
                .bind(&lowered)
                .bind(user_id)
                .fetch_optional(executor)
                .await?
        }
        None => {
            sqlx::query_as("SELECT id FROM users WHERE LOWER(name) = ? LIMIT 1")
                .bind(&lowered)
                .fetch_optional(executor)
                .await?
        }
    };
    Ok(row.is_some())
}

/// 全部账号，按注册顺序；供无分页参数的旧调用方兼容。
pub async fn list_all<'e, E>(executor: E) -> Result<Vec<User>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query_as::<_, User>(
        "SELECT id, email, name, password_hash, role, status, last_login_at, created_at \
         FROM users ORDER BY id LIMIT ?",
    )
    .bind(NON_PAGINATED_LIST_LIMIT)
    .fetch_all(executor)
    .await?;
    warn_if_list_truncated("users", &rows);
    Ok(rows)
}

/// 账号总数。
pub async fn count<'e, E>(executor: E) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(executor)
        .await
}

/// 一页账号，按注册顺序。
pub async fn list_page<'e, E>(
    executor: E,
    limit: i64,
    offset: i64,
) -> Result<Vec<User>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, User>(
        "SELECT id, email, name, password_hash, role, status, last_login_at, created_at \
         FROM users ORDER BY id LIMIT ? OFFSET ?",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(executor)
    .await
}

/// 插入账号，返回自增主键。
pub async fn insert<'e, E>(executor: E, user: &NewUser<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO users (email, name, password_hash, role, status, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(user.email)
    .bind(user.name)
    .bind(user.password_hash)
    .bind(user.role)
    .bind(user.status)
    .bind(user.created_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 更新用户名。
pub async fn update_name<'e, E>(executor: E, id: i64, name: &str) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("UPDATE users SET name = ? WHERE id = ?")
        .bind(name)
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// 更新邮箱。
pub async fn update_email<'e, E>(executor: E, id: i64, email: &str) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("UPDATE users SET email = ? WHERE id = ?")
        .bind(email)
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// 更新密码哈希。
pub async fn update_password_hash<'e, E>(
    executor: E,
    id: i64,
    password_hash: &str,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
        .bind(password_hash)
        .bind(id)
        .execute(executor)
        .await?;
    Ok(result.rows_affected())
}

/// 管理端修改角色、状态与用户名；`None` 表示该字段保持不变。
pub async fn update_admin_fields<'e, E>(
    executor: E,
    id: i64,
    role: Option<&str>,
    status: Option<&str>,
    name: Option<&str>,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE users SET role = COALESCE(?, role), status = COALESCE(?, status), \
         name = COALESCE(?, name) WHERE id = ?",
    )
    .bind(role)
    .bind(status)
    .bind(name)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 查询当前所有者（任意状态）；系统最多一位，按 id 兜底排序。
pub async fn find_owner<'e, E>(executor: E) -> Result<Option<User>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, User>(
        "SELECT id, email, name, password_hash, role, status, last_login_at, created_at \
         FROM users WHERE role = 'owner' ORDER BY id LIMIT 1",
    )
    .fetch_optional(executor)
    .await
}

/// 查询状态启用的当前所有者。
pub async fn find_active_owner<'e, E>(executor: E) -> Result<Option<User>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, User>(
        "SELECT id, email, name, password_hash, role, status, last_login_at, created_at \
         FROM users WHERE role = 'owner' AND status = 'active' ORDER BY id LIMIT 1",
    )
    .fetch_optional(executor)
    .await
}

/// 按主键查询并锁定用户行；须在事务内使用，用于串行化角色与状态变更。
pub async fn find_by_id_for_update<'e, E>(executor: E, id: i64) -> Result<Option<User>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, User>(
        "SELECT id, email, name, password_hash, role, status, last_login_at, created_at \
         FROM users WHERE id = ? FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 返回阻止删除用户的通道、投递账号与接收人数量。
pub async fn owned_resource_counts<'e, E>(
    executor: E,
    owner_user_id: i64,
) -> Result<(i64, i64, i64), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as(
        "SELECT \
         (SELECT CAST(COUNT(*) AS SIGNED) FROM channels WHERE owner_user_id = ?), \
         (SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_accounts WHERE owner_user_id = ?), \
         (SELECT CAST(COUNT(*) AS SIGNED) FROM recipients WHERE owner_user_id = ?)",
    )
    .bind(owner_user_id)
    .bind(owner_user_id)
    .bind(owner_user_id)
    .fetch_one(executor)
    .await
}

/// 删除账号及其历史与非级联引用，返回删除的用户行数。
/// 调用方须在同一事务中锁定用户、排除阻塞资源并先清理队列任务。
pub async fn delete_with_references(
    tx: &mut sqlx::Transaction<'_, MySql>,
    target_id: i64,
    actor_id: i64,
) -> Result<u64, sqlx::Error> {
    for sql in [
        // 投递记录级联清理 legs、targets、notices 和 outbox，再兜底清理纯提醒与残余 leg。
        "DELETE FROM deliveries WHERE owner_user_id = ?",
        "DELETE FROM delivery_legs WHERE owner_user_id = ?",
        "DELETE FROM delivery_notices WHERE owner_user_id = ?",
        "DELETE FROM sessions WHERE user_id = ?",
        "DELETE FROM auth_identities WHERE user_id = ?",
        "DELETE FROM webauthn_credentials WHERE user_id = ?",
        "DELETE FROM wechat_login_sessions WHERE owner_user_id = ?",
        "DELETE FROM recipient_bind_sessions WHERE created_by = ?",
        "DELETE FROM admin_audit_logs WHERE actor_user_id = ?",
        "UPDATE invite_codes SET created_by = NULL WHERE created_by = ?",
    ] {
        sqlx::query(sql).bind(target_id).execute(&mut **tx).await?;
    }
    sqlx::query("UPDATE custom_plugins SET created_by = ? WHERE created_by = ?")
        .bind(actor_id)
        .bind(target_id)
        .execute(&mut **tx)
        .await?;
    let result = sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(target_id)
        .execute(&mut **tx)
        .await?;
    Ok(result.rows_affected())
}

/// 可接收运维告警的启用 owner/admin 邮箱。
pub async fn active_owner_admin_emails<'e, E>(executor: E) -> Result<Vec<String>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar(
        "SELECT email FROM users \
         WHERE role IN ('owner', 'admin') AND status = 'active' AND email <> '' ORDER BY id",
    )
    .fetch_all(executor)
    .await
}
