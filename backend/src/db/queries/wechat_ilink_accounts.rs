use super::{Executor, MySql, NaiveDateTime, WechatIlinkAccount};

/// 新微信 iLink 账号私有配置。
#[derive(Debug, Clone)]
pub struct NewWechatIlinkAccount<'a> {
    /// 投递账号。
    pub delivery_account_id: i64,
    /// iLink 机器人标识。
    pub ilink_bot_id: &'a str,
    /// 扫码者（密文）。
    pub ilink_user_id: Option<&'a str>,
    /// Bot token（密文）。
    pub bot_token: &'a str,
    /// API 基地址。
    pub base_url: &'a str,
    /// 登录状态。
    pub login_state: &'a str,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 更新时间。
    pub updated_at: NaiveDateTime,
}

/// 按投递账号查询。
pub async fn find_by_delivery_account_id<'e, E>(
    executor: E,
    delivery_account_id: i64,
) -> Result<Option<WechatIlinkAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatIlinkAccount>(
        "SELECT delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, base_url, \
         get_updates_buf, poller_state, login_state, last_success_poll_at, \
         last_error_code, last_error_message, context_token_ttl_seconds, \
         context_token_remind_before_seconds, created_at, updated_at \
         FROM wechat_ilink_accounts WHERE delivery_account_id = ?",
    )
    .bind(delivery_account_id)
    .fetch_optional(executor)
    .await
}

/// 在事务中按投递账号锁定微信私有配置。
pub async fn find_by_delivery_account_id_for_update<'e, E>(
    executor: E,
    delivery_account_id: i64,
) -> Result<Option<WechatIlinkAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatIlinkAccount>(
        "SELECT delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, base_url, \
         get_updates_buf, poller_state, login_state, last_success_poll_at, \
         last_error_code, last_error_message, context_token_ttl_seconds, \
         context_token_remind_before_seconds, created_at, updated_at \
         FROM wechat_ilink_accounts WHERE delivery_account_id = ? FOR UPDATE",
    )
    .bind(delivery_account_id)
    .fetch_optional(executor)
    .await
}

/// 按机器人标识查询。
pub async fn find_by_bot_id<'e, E>(
    executor: E,
    ilink_bot_id: &str,
) -> Result<Option<WechatIlinkAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatIlinkAccount>(
        "SELECT delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, base_url, \
         get_updates_buf, poller_state, login_state, last_success_poll_at, \
         last_error_code, last_error_message, context_token_ttl_seconds, \
         context_token_remind_before_seconds, created_at, updated_at \
         FROM wechat_ilink_accounts WHERE ilink_bot_id = ?",
    )
    .bind(ilink_bot_id)
    .fetch_optional(executor)
    .await
}

/// 在事务中按机器人标识锁定账号私有配置。
pub async fn find_by_bot_id_for_update<'e, E>(
    executor: E,
    ilink_bot_id: &str,
) -> Result<Option<WechatIlinkAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatIlinkAccount>(
        "SELECT delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, base_url, \
         get_updates_buf, poller_state, login_state, last_success_poll_at, \
         last_error_code, last_error_message, context_token_ttl_seconds, \
         context_token_remind_before_seconds, created_at, updated_at \
         FROM wechat_ilink_accounts WHERE ilink_bot_id = ? FOR UPDATE",
    )
    .bind(ilink_bot_id)
    .fetch_optional(executor)
    .await
}

/// 插入微信账号；调用方必须先在事务内检查 `ilink_bot_id` 唯一性。
pub async fn insert<'e, E>(
    executor: E,
    account: &NewWechatIlinkAccount<'_>,
) -> Result<(), sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query(
        "INSERT INTO wechat_ilink_accounts \
         (delivery_account_id, ilink_bot_id, ilink_user_id, bot_token, base_url, \
         poller_state, login_state, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'stopped', ?, ?, ?)",
    )
    .bind(account.delivery_account_id)
    .bind(account.ilink_bot_id)
    .bind(account.ilink_user_id)
    .bind(account.bot_token)
    .bind(account.base_url)
    .bind(account.login_state)
    .bind(account.created_at)
    .bind(account.updated_at)
    .execute(executor)
    .await?;
    Ok(())
}

/// 原地更新同一机器人凭据，并把旧上下文标记为 stale。
pub async fn update_login<'e, E>(
    executor: E,
    delivery_account_id: i64,
    ilink_user_id: Option<&str>,
    bot_token: &str,
    base_url: &str,
    login_state: &str,
    updated_at: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_ilink_accounts SET ilink_user_id = ?, bot_token = ?, base_url = ?, \
         poller_state = 'stopped', login_state = ?, get_updates_buf = NULL, \
         last_success_poll_at = NULL, last_error_code = NULL, last_error_message = NULL, \
         updated_at = ? WHERE delivery_account_id = ?",
    )
    .bind(ilink_user_id)
    .bind(bot_token)
    .bind(base_url)
    .bind(login_state)
    .bind(updated_at)
    .bind(delivery_account_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 标记账号登录失效或恢复。
pub async fn set_login_state<'e, E>(
    executor: E,
    delivery_account_id: i64,
    login_state: &str,
    poller_state: &str,
    updated_at: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_ilink_accounts SET login_state = ?, poller_state = ?, updated_at = ? \
         WHERE delivery_account_id = ?",
    )
    .bind(login_state)
    .bind(poller_state)
    .bind(updated_at)
    .bind(delivery_account_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 列出启用且登录有效的微信账号，供 `all`/`web` 模式启动 poller。
pub async fn list_active_for_polling<'e, E>(
    executor: E,
    limit: i64,
) -> Result<Vec<WechatIlinkAccount>, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    sqlx::query_as::<_, WechatIlinkAccount>(
        "SELECT w.delivery_account_id, w.ilink_bot_id, w.ilink_user_id, w.bot_token, \
         w.base_url, w.get_updates_buf, w.poller_state, w.login_state, \
         w.last_success_poll_at, w.last_error_code, w.last_error_message, \
         w.context_token_ttl_seconds, w.context_token_remind_before_seconds, \
         w.created_at, w.updated_at \
         FROM wechat_ilink_accounts w \
         JOIN delivery_accounts a ON a.id = w.delivery_account_id \
         WHERE a.enabled = TRUE AND w.login_state = 'active' \
         ORDER BY w.delivery_account_id LIMIT ?",
    )
    .bind(limit)
    .fetch_all(executor)
    .await
}

/// 持久化长轮询游标与成功时间；不修改账号登录版本。
pub async fn update_cursor_success<'e, E>(
    executor: E,
    delivery_account_id: i64,
    cursor: &str,
    polled_at: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_ilink_accounts SET get_updates_buf = ?, last_success_poll_at = ?, \
         poller_state = 'running', last_error_code = NULL, last_error_message = NULL, \
         updated_at = ? \
         WHERE delivery_account_id = ?",
    )
    .bind(cursor)
    .bind(polled_at)
    .bind(polled_at)
    .bind(delivery_account_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 记录 poller 健康状态。
#[allow(clippy::too_many_arguments)]
pub async fn update_poller_health<'e, E>(
    executor: E,
    delivery_account_id: i64,
    poller_state: &str,
    login_state: Option<&str>,
    last_success_poll_at: Option<NaiveDateTime>,
    error_code: Option<&str>,
    error_message: Option<&str>,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_ilink_accounts SET poller_state = ?, \
         login_state = COALESCE(?, login_state), \
         last_success_poll_at = COALESCE(?, last_success_poll_at), \
         last_error_code = ?, last_error_message = ?, updated_at = ? \
         WHERE delivery_account_id = ?",
    )
    .bind(poller_state)
    .bind(login_state)
    .bind(last_success_poll_at)
    .bind(error_code)
    .bind(error_message)
    .bind(now)
    .bind(delivery_account_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}

/// 标记账号登录失效并停止 poller。
pub async fn mark_login_expired<'e, E>(
    executor: E,
    delivery_account_id: i64,
    now: NaiveDateTime,
) -> Result<u64, sqlx::Error>
where
    E: Executor<'e, Database = MySql>,
{
    let result = sqlx::query(
        "UPDATE wechat_ilink_accounts SET login_state = 'login_expired', \
         poller_state = 'stopped', last_error_code = '-14', \
         last_error_message = '微信机器人登录已失效', updated_at = ? \
         WHERE delivery_account_id = ?",
    )
    .bind(now)
    .bind(delivery_account_id)
    .execute(executor)
    .await?;
    Ok(result.rows_affected())
}
