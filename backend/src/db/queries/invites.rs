use super::{
    Executor, InviteCode, MySql, NON_PAGINATED_LIST_LIMIT, NaiveDateTime, warn_if_list_truncated,
};

/// 新邀请码的插入参数。
#[derive(Debug, Clone)]
pub struct NewInviteCode<'a> {
    /// 邀请码。
    pub code: &'a str,
    /// 限定邮箱；`None` 表示不限。
    pub email: Option<&'a str>,
    /// 最大可用次数。
    pub max_uses: i32,
    /// 过期时间。
    pub expires_at: Option<NaiveDateTime>,
    /// 创建者。
    pub created_by: Option<i64>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 按邀请码查询。
pub async fn find_by_code<'e, E>(executor: E, code: &str) -> Result<Option<InviteCode>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, InviteCode>(
        "SELECT id, code, email, max_uses, used_count, expires_at, revoked_at, created_by, \
         created_at FROM invite_codes WHERE code = ?",
    )
    .bind(code)
    .fetch_optional(executor)
    .await
}

/// 原子占用一次名额；返回受影响行数（1 表示占用成功）。
pub async fn consume_slot<'e, E>(
    executor: E,
    id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE invite_codes SET used_count = used_count + 1 \
         WHERE id = ? AND revoked_at IS NULL AND used_count < max_uses \
         AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(id)
    .bind(now)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 插入邀请码，返回自增主键。
pub async fn insert<'e, E>(executor: E, invite: &NewInviteCode<'_>) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO invite_codes (code, email, max_uses, used_count, expires_at, created_by, \
         created_at) VALUES (?, ?, ?, 0, ?, ?, ?)",
    )
    .bind(invite.code)
    .bind(invite.email)
    .bind(invite.max_uses)
    .bind(invite.expires_at)
    .bind(invite.created_by)
    .bind(invite.created_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 全部邀请码，新创建的在前；供无分页参数的旧调用方兼容。
pub async fn list_desc<'e, E>(executor: E) -> Result<Vec<InviteCode>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let rows = sqlx::query_as::<_, InviteCode>(
        "SELECT id, code, email, max_uses, used_count, expires_at, revoked_at, created_by, \
         created_at FROM invite_codes ORDER BY created_at DESC, id DESC LIMIT ?",
    )
    .bind(NON_PAGINATED_LIST_LIMIT)
    .fetch_all(executor)
    .await?;
    warn_if_list_truncated("invite_codes", &rows);
    Ok(rows)
}

/// 邀请码总数。
pub async fn count<'e, E>(executor: E) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_scalar("SELECT COUNT(*) FROM invite_codes")
        .fetch_one(executor)
        .await
}

/// 一页邀请码，新创建的在前。
pub async fn list_desc_page<'e, E>(
    executor: E,
    limit: i64,
    offset: i64,
) -> Result<Vec<InviteCode>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, InviteCode>(
        "SELECT id, code, email, max_uses, used_count, expires_at, revoked_at, created_by, \
         created_at FROM invite_codes ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(executor)
    .await
}

/// 撤销邀请码；返回受影响行数，0 表示此前已经撤销过。
///
/// 撤销时间是一次性事件：重复撤销不应改写它，调用方据受影响行数提示已撤销。
pub async fn revoke<'e, E>(executor: E, id: i64, now: NaiveDateTime) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result =
        sqlx::query("UPDATE invite_codes SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(now)
            .bind(id)
            .execute(executor)
            .await?;
    Ok(result.rows_affected())
}
