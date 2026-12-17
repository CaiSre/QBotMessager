use super::{Executor, MySql, NaiveDateTime, WechatLoginSession};

/// 新登录会话。
#[derive(Debug, Clone)]
pub struct NewWechatLoginSession<'a> {
    /// 所有者。
    pub owner_user_id: i64,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// 二维码内容。
    pub qrcode: &'a str,
    /// 二维码展示内容/地址。
    pub qrcode_url: Option<&'a str>,
    /// 状态。
    pub status: &'a str,
    /// 当前轮询基地址。
    pub base_url: &'a str,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
    /// 过期时间。
    pub expires_at: NaiveDateTime,
}

/// 按主键查询；调用方仍需校验所有者。
pub async fn find_by_id<'e, E>(
    executor: E,
    id: i64,
) -> Result<Option<WechatLoginSession>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatLoginSession>(
        "SELECT id, owner_user_id, delivery_account_id, qrcode, qrcode_url, status, \
         base_url, pending_base_url, refresh_count, ilink_bot_id, ilink_user_id, \
         bot_token, last_error_code, last_error_message, created_at, updated_at, \
         expires_at, confirmed_at FROM wechat_login_sessions WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(executor)
    .await
}

/// 插入登录会话。
pub async fn insert<'e, E>(
    executor: E,
    session: &NewWechatLoginSession<'_>,
) -> Result<i64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "INSERT INTO wechat_login_sessions \
         (owner_user_id, delivery_account_id, qrcode, qrcode_url, status, base_url, \
          created_at, updated_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(session.owner_user_id)
    .bind(session.delivery_account_id)
    .bind(session.qrcode)
    .bind(session.qrcode_url)
    .bind(session.status)
    .bind(session.base_url)
    .bind(session.created_at)
    .bind(session.updated_at)
    .bind(session.expires_at)
    .execute(executor)
    .await?;
    Ok(result.last_insert_id() as i64)
}

/// 更新一次轮询结果。
#[allow(clippy::too_many_arguments)]
pub async fn update_poll_state<'e, E>(
    executor: E,
    id: i64,
    status: &str,
    qrcode: &str,
    qrcode_url: Option<&str>,
    base_url: Option<&str>,
    pending_base_url: Option<&str>,
    refresh_count: i32,
    last_error_code: Option<&str>,
    last_error_message: Option<&str>,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_login_sessions SET status = ?, qrcode = ?, qrcode_url = ?, \
         base_url = ?, pending_base_url = ?, refresh_count = ?, last_error_code = ?, \
         last_error_message = ?, updated_at = ? WHERE id = ?",
    )
    .bind(status)
    .bind(qrcode)
    .bind(qrcode_url)
    .bind(base_url)
    .bind(pending_base_url)
    .bind(refresh_count)
    .bind(last_error_code)
    .bind(last_error_message)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 保存待所有者二次确认的扫码凭据。
///
/// 凭据与登录成功时一样先加密保存，会话进入待确认状态后不再继续轮询上游。
#[allow(clippy::too_many_arguments)]
pub async fn mark_owner_confirmation_pending<'e, E>(
    executor: E,
    id: i64,
    ilink_bot_id: &str,
    ilink_user_id: &str,
    bot_token: &str,
    base_url: &str,
    error_code: &str,
    error_message: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_login_sessions SET status = 'need_owner_confirm', \
         ilink_bot_id = ?, ilink_user_id = ?, bot_token = ?, base_url = ?, \
         last_error_code = ?, last_error_message = ?, updated_at = ?, \
         confirmed_at = NULL WHERE id = ?",
    )
    .bind(ilink_bot_id)
    .bind(ilink_user_id)
    .bind(bot_token)
    .bind(base_url)
    .bind(error_code)
    .bind(error_message)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 持久化登录成功凭据。
#[allow(clippy::too_many_arguments)]
pub async fn mark_confirmed<'e, E>(
    executor: E,
    id: i64,
    delivery_account_id: i64,
    status: &str,
    ilink_bot_id: &str,
    ilink_user_id: Option<&str>,
    bot_token: &str,
    base_url: &str,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_login_sessions SET delivery_account_id = ?, status = ?, \
         ilink_bot_id = ?, ilink_user_id = ?, bot_token = ?, base_url = ?, \
         last_error_code = NULL, last_error_message = NULL, updated_at = ?, \
         confirmed_at = ? WHERE id = ?",
    )
    .bind(delivery_account_id)
    .bind(status)
    .bind(ilink_bot_id)
    .bind(ilink_user_id)
    .bind(bot_token)
    .bind(base_url)
    .bind(now)
    .bind(now)
    .bind(id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}
