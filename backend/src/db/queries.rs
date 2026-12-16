//! 跨服务复用的参数化 SQL 查询。
//!
//! 按域分模块；行结构体一律复用 [`crate::db::models`] 里的 `FromRow` 结构，
//! 这里不重复定义实体。
//!
//! 约定：
//! - 所有值都通过 `?` 占位符绑定，禁止把外部输入拼进 SQL；
//! - 需要复用的动态过滤条件用 [`sqlx::QueryBuilder`] 组合固定片段与绑定参数；
//! - 查询函数对 `Executor` 泛型，既可直接传 `&MySqlPool`，也可传事务
//!   （`&mut *tx`）以参与调用方的事务。

use chrono::NaiveDateTime;
use serde_json::Value;
use sqlx::{Executor, FromRow, MySql, QueryBuilder, Row};

use crate::db::models::{
    AdminAuditLog, AuthIdentity, BotProfile, Channel, ChannelDeliveryConfig, ChannelDestination,
    ChannelRuntimeState, ChannelTarget, CustomPluginRow, Delivery, DeliveryAccount, DeliveryLeg,
    DeliveryLegTarget, DeliveryNotice, InviteCode, OAuthProvider, PluginRow, PushLog,
    PushLogDeliveryLinks, PushLogDeliveryLinksUpdate, QqAccount, Recipient, RecipientBindSession,
    RecipientBinding, SystemAlert, User, WechatIlinkAccount, WechatKeepaliveCandidate,
    WechatLoginSession, WechatPendingOutbox, WechatPendingStageContext, WechatReminderContext,
};

/// 默认分页大小（与管理端日志接口一致）。
pub const DEFAULT_PAGE_SIZE: i64 = 20;
/// 单页上限（与管理端日志接口一致）。
pub const MAX_PAGE_SIZE: i64 = 200;
/// 页码上限：offset 随页码线性增长，大页码会让索引扫描退化为长距离跳跃。
/// 默认页大小下约 200 万行、上限页大小下约 400 万行，超出正常部署的数据量。
pub const MAX_PAGE: i64 = 10_000;
/// 无分页列表（用户、邀请码、通道、OAuth 提供方等）的硬上限。
///
/// 这些接口一次返回全部行且前端未分页；设置上限避免异常数据规模把响应与内存
/// 拉爆，正常部署远达不到该数量。
pub const NON_PAGINATED_LIST_LIMIT: i64 = 1000;

/// 无分页列表达到硬上限时记录一次 warn，避免结果被静默截断。
///
/// `len == limit` 也可能只是恰好等于上限，无法区分；宁可多报一次。
fn warn_if_list_truncated<T>(list: &str, rows: &[T]) {
    if rows.len() as i64 >= NON_PAGINATED_LIST_LIMIT {
        tracing::warn!(
            list,
            limit = NON_PAGINATED_LIST_LIMIT,
            "无分页列表达到硬上限，结果可能被截断"
        );
    }
}

/// 规范化分页参数，返回 `(page_size, offset)`。
///
/// 页码限制在 1..=[`MAX_PAGE`]，页大小非正数时取默认值、超过上限时截断。
/// 页码封顶决定 offset 的量级，避免调用方传入超大 offset 触发长距离索引扫描。
pub fn normalize_pagination(page: i64, page_size: i64) -> (i64, i64) {
    let page = page.clamp(1, MAX_PAGE);
    let page_size = if page_size <= 0 {
        DEFAULT_PAGE_SIZE
    } else {
        page_size.min(MAX_PAGE_SIZE)
    };
    let offset = page.saturating_sub(1).saturating_mul(page_size);
    (page_size, offset)
}

/// 构造 `LIKE` 的“包含”模式串，并转义 `%`、`_`、`\`。
///
/// 返回值只作为绑定参数使用，不参与 SQL 拼接。
pub fn like_contains(keyword: &str) -> String {
    let mut pattern = String::with_capacity(keyword.len() + 2);
    pattern.push('%');
    for ch in keyword.chars() {
        match ch {
            '%' | '_' | '\\' => {
                pattern.push('\\');
                pattern.push(ch);
            }
            _ => pattern.push(ch),
        }
    }
    pattern.push('%');
    pattern
}

/// 账号。
pub mod users {
    use super::*;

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
    pub async fn find_by_name_ci<'e, E>(
        executor: E,
        name: &str,
    ) -> Result<Option<User>, sqlx::Error>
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

    /// 全部账号，按注册顺序。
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

    /// 锁定全部启用的超管行（按 id 序）并返回 id；须在事务内使用。
    /// 降级检查前的取锁集步骤：并发降级事务按同一顺序竞争同一行集，
    /// 后来者在第一个事务提交、锁释放后重新评估计数。
    pub async fn active_super_admin_ids_for_update<'e, E>(
        executor: E,
    ) -> Result<Vec<i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_scalar(
            "SELECT id FROM users WHERE role = 'super_admin' AND status = 'active' \
             ORDER BY id FOR UPDATE",
        )
        .fetch_all(executor)
        .await
    }

    /// 除指定账号外仍然启用的超级管理员数量。
    pub async fn count_other_active_super_admins<'e, E>(
        executor: E,
        exclude_user_id: i64,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM users \
             WHERE role = 'super_admin' AND status = 'active' AND id <> ?",
        )
        .bind(exclude_user_id)
        .fetch_one(executor)
        .await
    }

    /// 可接收运维告警的 active 超管邮箱。
    pub async fn active_super_admin_emails<'e, E>(executor: E) -> Result<Vec<String>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_scalar(
            "SELECT email FROM users \
             WHERE role = 'super_admin' AND status = 'active' AND email <> '' ORDER BY id",
        )
        .fetch_all(executor)
        .await
    }
}

/// 邀请码。
pub mod invites {
    use super::*;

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
    pub async fn find_by_code<'e, E>(
        executor: E,
        code: &str,
    ) -> Result<Option<InviteCode>, sqlx::Error>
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

    /// 全部邀请码，新创建的在前。
    pub async fn list_desc<'e, E>(executor: E) -> Result<Vec<InviteCode>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows = sqlx::query_as::<_, InviteCode>(
            "SELECT id, code, email, max_uses, used_count, expires_at, revoked_at, created_by, \
             created_at FROM invite_codes ORDER BY id DESC LIMIT ?",
        )
        .bind(NON_PAGINATED_LIST_LIMIT)
        .fetch_all(executor)
        .await?;
        warn_if_list_truncated("invite_codes", &rows);
        Ok(rows)
    }

    /// 撤销邀请码；返回受影响行数，0 表示此前已经撤销过。
    ///
    /// 撤销时间是一次性事件：重复撤销不应改写它，调用方据受影响行数提示已撤销。
    pub async fn revoke<'e, E>(executor: E, id: i64, now: NaiveDateTime) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE invite_codes SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
        )
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }
}

/// 用户 openid 扫码绑定会话。
pub mod qq_bind {
    use super::*;
    use crate::db::models::{BIND_STATUS_BOUND, BIND_STATUS_PENDING, QqBindSession};

    /// 新建绑定会话的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewBindSession<'a> {
        /// 一次性绑定码。
        pub code: &'a str,
        /// 机器人配置。
        pub bot_profile_id: i64,
        /// 发起绑定的用户。
        pub created_by: i64,
        /// 创建时间。
        pub created_at: NaiveDateTime,
        /// 过期时间。
        pub expires_at: NaiveDateTime,
    }

    /// 插入绑定会话，返回自增主键。
    pub async fn insert<'e, E>(
        executor: E,
        session: &NewBindSession<'_>,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO qq_bind_sessions \
             (code, bot_profile_id, created_by, status, created_at, expires_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(session.code)
        .bind(session.bot_profile_id)
        .bind(session.created_by)
        .bind(BIND_STATUS_PENDING)
        .bind(session.created_at)
        .bind(session.expires_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 按绑定码查询会话。
    pub async fn find_by_code<'e, E>(
        executor: E,
        code: &str,
    ) -> Result<Option<QqBindSession>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, QqBindSession>(
            "SELECT id, code, bot_profile_id, created_by, status, bound_openid, \
             created_at, expires_at FROM qq_bind_sessions WHERE code = ?",
        )
        .bind(code)
        .fetch_optional(executor)
        .await
    }

    /// 按机器人与绑定码查询会话（管理台轮询，同时校验归属）。
    pub async fn find_for_bot<'e, E>(
        executor: E,
        bot_profile_id: i64,
        code: &str,
    ) -> Result<Option<QqBindSession>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, QqBindSession>(
            "SELECT id, code, bot_profile_id, created_by, status, bound_openid, \
             created_at, expires_at FROM qq_bind_sessions \
             WHERE bot_profile_id = ? AND code = ?",
        )
        .bind(bot_profile_id)
        .bind(code)
        .fetch_optional(executor)
        .await
    }

    /// 标记绑定完成；仅当会话仍为 `pending` 且未过期时生效。
    pub async fn mark_bound<'e, E>(
        executor: E,
        id: i64,
        openid: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE qq_bind_sessions SET status = ?, bound_openid = ? \
             WHERE id = ? AND status = ? AND expires_at > ?",
        )
        .bind(BIND_STATUS_BOUND)
        .bind(openid)
        .bind(id)
        .bind(BIND_STATUS_PENDING)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 删除指定会话（分享链接生成失败时回滚）。
    pub async fn delete_by_id<'e, E>(executor: E, id: i64) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query("DELETE FROM qq_bind_sessions WHERE id = ?")
            .bind(id)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }

    /// 清理指定机器人的过期会话，避免每次扫码都留下长期残留行。
    pub async fn delete_expired_for_bot<'e, E>(
        executor: E,
        bot_profile_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "DELETE FROM qq_bind_sessions WHERE bot_profile_id = ? AND expires_at <= ?",
        )
        .bind(bot_profile_id)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }
}

/// 机器人配置。
pub mod bots {
    use super::*;

    /// 新机器人配置的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewBotProfile<'a> {
        /// 所属用户。
        pub owner_user_id: i64,
        /// 名称。
        pub name: &'a str,
        /// QQ AppID。
        pub qq_appid: &'a str,
        /// QQ AppSecret（密文）。
        pub qq_app_secret: &'a str,
        /// QQ 接口主机。
        pub qq_host: &'a str,
        /// 默认推送目标（JSON）。
        pub default_openids: &'a Value,
        /// 默认群 openid。
        pub default_group_openid: Option<&'a str>,
        /// 是否启用。
        pub enabled: bool,
        /// 创建时间。
        pub created_at: NaiveDateTime,
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<BotProfile>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, BotProfile>(
            "SELECT id, owner_user_id, name, qq_appid, qq_app_secret, qq_host, default_openids, \
             default_group_openid, enabled, created_at FROM bot_profiles WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按主键查询并加行锁（`FOR UPDATE`）。
    ///
    /// 用于「读出整列后在内存合并再整列写回」的更新：行锁让同一行的并发事务
    /// 串行化，后进入的事务读到的是前一个事务已提交的列值。
    pub async fn find_by_id_for_update<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<BotProfile>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, BotProfile>(
            "SELECT id, owner_user_id, name, qq_appid, qq_app_secret, qq_host, default_openids, \
             default_group_openid, enabled, created_at FROM bot_profiles WHERE id = ? FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按主键查询启用的机器人配置（Webhook 用）。
    pub async fn find_enabled_by_id<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<BotProfile>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, BotProfile>(
            "SELECT id, owner_user_id, name, qq_appid, qq_app_secret, qq_host, default_openids, \
             default_group_openid, enabled, created_at FROM bot_profiles \
             WHERE id = ? AND enabled = TRUE",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按 AppID 查询机器人配置（QQ 回调按 `X-Bot-Appid` 路由）。
    ///
    /// 正常情况下同一个 AppID 只属于一个用户；保留多条并限制数量，是为了兼容
    /// 历史数据里不同用户绑定同一 AppID 的极端情况，验签时逐条尝试。
    pub async fn find_by_appid<'e, E>(
        executor: E,
        app_id: &str,
    ) -> Result<Vec<BotProfile>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, BotProfile>(
            "SELECT id, owner_user_id, name, qq_appid, qq_app_secret, qq_host, default_openids, \
             default_group_openid, enabled, created_at FROM bot_profiles \
             WHERE qq_appid = ? ORDER BY id LIMIT 8",
        )
        .bind(app_id)
        .fetch_all(executor)
        .await
    }

    /// 机器人列表与所属用户邮箱、用户名；`owner_user_id` 为 `None` 时返回全部。
    pub async fn list_with_owner<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
    ) -> Result<Vec<(BotProfile, String, String)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows =
            match owner_user_id {
                Some(owner_user_id) => sqlx::query(
                    "SELECT b.id, b.owner_user_id, b.name, b.qq_appid, b.qq_app_secret, b.qq_host, \
                     b.default_openids, b.default_group_openid, b.enabled, b.created_at, u.email, \
                     u.name AS owner_name FROM bot_profiles b JOIN users u ON u.id = b.owner_user_id \
                     WHERE b.owner_user_id = ? ORDER BY b.id LIMIT ?",
                )
                .bind(owner_user_id)
                .bind(NON_PAGINATED_LIST_LIMIT)
                .fetch_all(executor)
                .await?,
                None => sqlx::query(
                    "SELECT b.id, b.owner_user_id, b.name, b.qq_appid, b.qq_app_secret, b.qq_host, \
                     b.default_openids, b.default_group_openid, b.enabled, b.created_at, u.email, \
                     u.name AS owner_name FROM bot_profiles b JOIN users u ON u.id = b.owner_user_id \
                     ORDER BY b.id LIMIT ?",
                )
                .bind(NON_PAGINATED_LIST_LIMIT)
                .fetch_all(executor)
                .await?,
            };
        warn_if_list_truncated("bot_profiles", &rows);
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let bot = BotProfile::from_row(&row)?;
            let email: String = row.try_get("email")?;
            let name: String = row.try_get("owner_name")?;
            result.push((bot, email, name));
        }
        Ok(result)
    }

    /// 锁定机器人所属用户行，串行化同一用户的 AppID 唯一性检查与写入。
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

    /// 同一用户名下是否已存在该 AppID（忽略指定机器人自身）。
    pub async fn app_id_taken<'e, E>(
        executor: E,
        owner_user_id: i64,
        qq_appid: &str,
        exclude_id: Option<i64>,
    ) -> Result<bool, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let count: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM bot_profiles \
             WHERE owner_user_id = ? AND qq_appid = ? AND (? IS NULL OR id <> ?)",
        )
        .bind(owner_user_id)
        .bind(qq_appid)
        .bind(exclude_id)
        .bind(exclude_id)
        .fetch_one(executor)
        .await?;
        Ok(count > 0)
    }

    /// 插入机器人配置，返回自增主键。
    pub async fn insert<'e, E>(executor: E, bot: &NewBotProfile<'_>) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO bot_profiles (owner_user_id, name, qq_appid, qq_app_secret, qq_host, \
             default_openids, default_group_openid, enabled, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(bot.owner_user_id)
        .bind(bot.name)
        .bind(bot.qq_appid)
        .bind(bot.qq_app_secret)
        .bind(bot.qq_host)
        .bind(bot.default_openids)
        .bind(bot.default_group_openid)
        .bind(bot.enabled)
        .bind(bot.created_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 更新机器人的默认用户 openid 列表。
    pub async fn update_default_openids<'e, E>(
        executor: E,
        id: i64,
        default_openids: &Value,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query("UPDATE bot_profiles SET default_openids = ? WHERE id = ?")
            .bind(default_openids)
            .bind(id)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }

    /// 删除机器人配置。
    pub async fn delete<'e, E>(executor: E, id: i64) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query("DELETE FROM bot_profiles WHERE id = ?")
            .bind(id)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }
}

/// 钩子类型通道。
pub mod channels {
    use super::*;

    /// 新通道的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewChannel<'a> {
        /// 所属用户。
        pub owner_user_id: i64,
        /// legacy 机器人。
        pub bot_profile_id: Option<i64>,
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
            "SELECT id, owner_user_id, bot_profile_id, hook_type, push_source, \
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
            "SELECT id, bot_profile_id, hook_type, push_source, enabled \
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
            "SELECT id, owner_user_id, bot_profile_id, hook_type, push_source, \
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
            "SELECT c.id, c.owner_user_id, c.bot_profile_id, c.hook_type, c.push_source, \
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

    /// 通道列表与所属机器人；`owner_user_id` 为 `None` 时返回全部。
    pub async fn list_with_bot<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
    ) -> Result<Vec<(Channel, BotProfile)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows = match owner_user_id {
            Some(owner_user_id) => {
                sqlx::query(
                    "SELECT c.id AS c_id, c.owner_user_id AS c_owner_user_id, \
                     c.bot_profile_id AS c_bot_profile_id, \
                     c.hook_type AS c_hook_type, c.push_source AS c_push_source, \
                     c.webhook_token_hash AS c_webhook_token_hash, \
                     c.enabled AS c_enabled, c.extra AS c_extra, c.mode AS c_mode, \
                     c.primary_provider AS c_primary_provider, \
                     c.wechat_pending_ttl_seconds AS c_wechat_pending_ttl_seconds, \
                     c.created_at AS c_created_at, \
                     b.id AS b_id, b.owner_user_id AS b_owner_user_id, b.name AS b_name, \
                     b.qq_appid AS b_qq_appid, b.qq_app_secret AS b_qq_app_secret, \
                     b.qq_host AS b_qq_host, b.default_openids AS b_default_openids, \
                     b.default_group_openid AS b_default_group_openid, b.enabled AS b_enabled, \
                     b.created_at AS b_created_at FROM channels c \
                     JOIN bot_profiles b ON b.id = c.bot_profile_id \
                     WHERE b.owner_user_id = ? ORDER BY c.id LIMIT ?",
                )
                .bind(owner_user_id)
                .bind(NON_PAGINATED_LIST_LIMIT)
                .fetch_all(executor)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT c.id AS c_id, c.owner_user_id AS c_owner_user_id, \
                     c.bot_profile_id AS c_bot_profile_id, \
                     c.hook_type AS c_hook_type, c.push_source AS c_push_source, \
                     c.webhook_token_hash AS c_webhook_token_hash, \
                     c.enabled AS c_enabled, c.extra AS c_extra, c.mode AS c_mode, \
                     c.primary_provider AS c_primary_provider, \
                     c.wechat_pending_ttl_seconds AS c_wechat_pending_ttl_seconds, \
                     c.created_at AS c_created_at, \
                     b.id AS b_id, b.owner_user_id AS b_owner_user_id, b.name AS b_name, \
                     b.qq_appid AS b_qq_appid, b.qq_app_secret AS b_qq_app_secret, \
                     b.qq_host AS b_qq_host, b.default_openids AS b_default_openids, \
                     b.default_group_openid AS b_default_group_openid, b.enabled AS b_enabled, \
                     b.created_at AS b_created_at FROM channels c \
                     JOIN bot_profiles b ON b.id = c.bot_profile_id ORDER BY c.id LIMIT ?",
                )
                .bind(NON_PAGINATED_LIST_LIMIT)
                .fetch_all(executor)
                .await?
            }
        };
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let channel = Channel {
                id: row.try_get("c_id")?,
                owner_user_id: row.try_get("c_owner_user_id")?,
                bot_profile_id: row.try_get("c_bot_profile_id")?,
                hook_type: row.try_get("c_hook_type")?,
                push_source: row.try_get("c_push_source")?,
                webhook_token_hash: row.try_get("c_webhook_token_hash")?,
                enabled: row.try_get("c_enabled")?,
                extra: row.try_get("c_extra")?,
                mode: row.try_get("c_mode")?,
                primary_provider: row.try_get("c_primary_provider")?,
                wechat_pending_ttl_seconds: row.try_get("c_wechat_pending_ttl_seconds")?,
                created_at: row.try_get("c_created_at")?,
            };
            let bot = BotProfile {
                id: row.try_get("b_id")?,
                owner_user_id: row.try_get("b_owner_user_id")?,
                name: row.try_get("b_name")?,
                qq_appid: row.try_get("b_qq_appid")?,
                qq_app_secret: row.try_get("b_qq_app_secret")?,
                qq_host: row.try_get("b_qq_host")?,
                default_openids: row.try_get("b_default_openids")?,
                default_group_openid: row.try_get("b_default_group_openid")?,
                enabled: row.try_get("b_enabled")?,
                created_at: row.try_get("b_created_at")?,
            };
            result.push((channel, bot));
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
            "INSERT INTO channels (owner_user_id, bot_profile_id, hook_type, push_source, \
             webhook_token_hash, enabled, extra, mode, primary_provider, \
             wechat_pending_ttl_seconds, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(channel.owner_user_id)
        .bind(channel.bot_profile_id)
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
    pub async fn disable_for_hook_type<'e, E>(
        executor: E,
        hook_type: &str,
    ) -> Result<u64, sqlx::Error>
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
}

/// 通用投递账号与 provider 私有配置。
pub mod delivery_accounts {
    use super::*;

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
    pub async fn find_by_id<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<DeliveryAccount>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryAccount>(
            "SELECT id, owner_user_id, name, provider, enabled, legacy_bot_profile_id, \
             created_at, updated_at FROM delivery_accounts WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按 legacy 机器人映射查询（回填与迁移核对使用）。
    pub async fn find_by_legacy_bot_profile_id<'e, E>(
        executor: E,
        bot_profile_id: i64,
    ) -> Result<Option<DeliveryAccount>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryAccount>(
            "SELECT id, owner_user_id, name, provider, enabled, legacy_bot_profile_id, \
             created_at, updated_at FROM delivery_accounts WHERE legacy_bot_profile_id = ?",
        )
        .bind(bot_profile_id)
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
            "SELECT id, owner_user_id, name, provider, enabled, legacy_bot_profile_id, \
             created_at, updated_at FROM delivery_accounts WHERE id = ? FOR UPDATE",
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
            "SELECT id, owner_user_id, name, provider, enabled, legacy_bot_profile_id, \
             created_at, updated_at FROM delivery_accounts WHERE owner_user_id = ? \
             ORDER BY id LIMIT ?",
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
             a.legacy_bot_profile_id, a.created_at, a.updated_at, u.email AS owner_email, \
             u.name AS owner_name FROM delivery_accounts a \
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
}

/// QQ 投递账号私有配置。
pub mod qq_accounts {
    use super::*;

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
             a.legacy_bot_profile_id, a.created_at AS a_created_at, \
             a.updated_at AS a_updated_at FROM qq_accounts q \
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
                legacy_bot_profile_id: row.try_get("legacy_bot_profile_id")?,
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
}

/// 微信 iLink 投递账号私有配置。
pub mod wechat_ilink_accounts {
    use super::*;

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
             poller_state = 'stopped', login_state = ?, last_error_code = NULL, last_error_message = NULL, \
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
}

/// 逻辑接收人。
pub mod recipients {
    use super::*;

    /// 新接收人的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewRecipient<'a> {
        /// 所属用户。
        pub owner_user_id: i64,
        /// 名称。
        pub name: &'a str,
        /// 是否启用。
        pub enabled: bool,
        /// 创建时间。
        pub created_at: NaiveDateTime,
        /// 更新时间。
        pub updated_at: NaiveDateTime,
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Recipient>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Recipient>(
            "SELECT id, owner_user_id, name, enabled, keepalive_interval_seconds, \
             legacy_identity_hash, created_at, \
             updated_at FROM recipients WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按 legacy openid 哈希查询同一所有者下的逻辑接收人。
    pub async fn find_by_legacy_identity<'e, E>(
        executor: E,
        owner_user_id: i64,
        legacy_identity_hash: &str,
    ) -> Result<Option<Recipient>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Recipient>(
            "SELECT id, owner_user_id, name, enabled, keepalive_interval_seconds, \
             legacy_identity_hash, created_at, \
             updated_at FROM recipients WHERE owner_user_id = ? AND legacy_identity_hash = ?",
        )
        .bind(owner_user_id)
        .bind(legacy_identity_hash)
        .fetch_optional(executor)
        .await
    }

    /// 列出某个所有者的全部逻辑接收人。
    pub async fn list_for_owner<'e, E>(
        executor: E,
        owner_user_id: i64,
    ) -> Result<Vec<Recipient>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows = sqlx::query_as::<_, Recipient>(
            "SELECT id, owner_user_id, name, enabled, keepalive_interval_seconds, \
             legacy_identity_hash, created_at, \
             updated_at FROM recipients WHERE owner_user_id = ? ORDER BY id LIMIT ?",
        )
        .bind(owner_user_id)
        .bind(NON_PAGINATED_LIST_LIMIT)
        .fetch_all(executor)
        .await?;
        warn_if_list_truncated("recipients", &rows);
        Ok(rows)
    }

    /// 列出开启保活、已进入时间提醒窗口且尚未消费 `pre_expiry` 的微信绑定。
    pub async fn list_due_keepalive<'e, E>(
        executor: E,
        now: NaiveDateTime,
        limit: i64,
    ) -> Result<Vec<WechatKeepaliveCandidate>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, WechatKeepaliveCandidate>(
            "SELECT r.owner_user_id, r.id AS recipient_id, rb.id AS recipient_binding_id, \
             rb.delivery_account_id, rb.context_token_hash \
             FROM recipient_bindings rb \
             JOIN recipients r ON r.id = rb.recipient_id \
             JOIN delivery_accounts a ON a.id = rb.delivery_account_id \
             JOIN wechat_ilink_accounts w ON w.delivery_account_id = rb.delivery_account_id \
             WHERE r.enabled = TRUE AND rb.provider = 'wechat_ilink' \
               AND rb.keepalive_enabled = TRUE \
               AND rb.context_token IS NOT NULL AND rb.context_token_hash IS NOT NULL \
               AND rb.context_token_captured_at IS NOT NULL \
               AND rb.context_token_stale_at IS NULL \
               AND a.enabled = TRUE AND w.login_state = 'active' \
               AND w.context_token_ttl_seconds > 0 \
               AND w.context_token_remind_before_seconds >= 0 \
               AND w.context_token_remind_before_seconds < w.context_token_ttl_seconds \
               AND TIMESTAMPADD( \
                     SECOND, \
                     w.context_token_ttl_seconds - w.context_token_remind_before_seconds, \
                     rb.context_token_captured_at) <= ? \
               AND TIMESTAMPADD( \
                     SECOND, \
                     w.context_token_ttl_seconds, \
                     rb.context_token_captured_at) > ? \
               AND NOT EXISTS ( \
                 SELECT 1 FROM delivery_notices n \
                 WHERE n.recipient_binding_id = rb.id \
                   AND n.notice_type = 'pre_expiry' \
                   AND n.token_hash = rb.context_token_hash \
                   AND (n.status IN ('sent', 'failed') \
                     OR (n.status = 'claimed' \
                       AND (n.lease_until IS NULL OR n.lease_until > ?))) \
               ) \
             ORDER BY rb.id LIMIT ?",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(limit)
        .fetch_all(executor)
        .await
    }

    /// 接收人列表与所有者展示信息；`owner_user_id` 为 `None` 时返回全部。
    pub async fn list_with_owner<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
    ) -> Result<Vec<(Recipient, String, String)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT r.id, r.owner_user_id, r.name, r.enabled, \
             r.keepalive_interval_seconds, r.legacy_identity_hash, \
             r.created_at, r.updated_at, u.email AS owner_email, u.name AS owner_name \
             FROM recipients r JOIN users u ON u.id = r.owner_user_id",
        );
        if let Some(owner_user_id) = owner_user_id {
            qb.push(" WHERE r.owner_user_id = ")
                .push_bind(owner_user_id);
        }
        qb.push(" ORDER BY r.id LIMIT ")
            .push_bind(NON_PAGINATED_LIST_LIMIT);
        let rows = qb.build().fetch_all(executor).await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            result.push((
                Recipient::from_row(&row)?,
                row.try_get("owner_email")?,
                row.try_get("owner_name")?,
            ));
        }
        warn_if_list_truncated("recipients", &result);
        Ok(result)
    }

    /// 同一所有者下是否已有同名接收人。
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
            "SELECT CAST(COUNT(*) AS SIGNED) FROM recipients \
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

    /// 插入接收人。
    pub async fn insert<'e, E>(
        executor: E,
        recipient: &NewRecipient<'_>,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO recipients (owner_user_id, name, enabled, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(recipient.owner_user_id)
        .bind(recipient.name)
        .bind(recipient.enabled)
        .bind(recipient.created_at)
        .bind(recipient.updated_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 更新名称与启用状态。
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
        let result =
            sqlx::query("UPDATE recipients SET name = ?, enabled = ?, updated_at = ? WHERE id = ?")
                .bind(name)
                .bind(enabled)
                .bind(updated_at)
                .bind(id)
                .execute(executor)
                .await?;
        Ok(result.rows_affected())
    }

    /// 删除接收人；绑定与目标引用由外键处理，调用方应先检查目标引用。
    pub async fn delete<'e, E>(executor: E, id: i64) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query("DELETE FROM recipients WHERE id = ?")
            .bind(id)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }
}

/// 平台接收人绑定与微信上下文。
pub mod recipient_bindings {
    use super::*;

    /// 新绑定参数。
    #[derive(Debug, Clone)]
    pub struct NewRecipientBinding<'a> {
        /// 接收人。
        pub recipient_id: i64,
        /// 投递账号。
        pub delivery_account_id: i64,
        /// provider。
        pub provider: &'a str,
        /// 平台用户 ID（密文）。
        pub platform_user_id: &'a str,
        /// 平台用户查找哈希。
        pub platform_user_hash: &'a str,
        /// 创建时间。
        pub created_at: NaiveDateTime,
        /// 更新时间。
        pub updated_at: NaiveDateTime,
    }

    /// 锁定接收人绑定行，作为同一绑定的待补发恢复互斥锁。
    pub async fn lock_by_id<'e, E>(executor: E, id: i64) -> Result<Option<i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_scalar("SELECT id FROM recipient_bindings WHERE id = ? FOR UPDATE")
            .bind(id)
            .fetch_optional(executor)
            .await
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<RecipientBinding>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, RecipientBinding>(
            "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
             platform_user_hash, context_token, context_token_hash, \
             context_token_captured_at, context_token_stale_at, context_token_send_count, \
             keepalive_enabled, context_recovery_pending, \
             created_at, updated_at \
             FROM recipient_bindings WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按投递账号与平台用户哈希查询。
    pub async fn find_for_account_identity<'e, E>(
        executor: E,
        delivery_account_id: i64,
        provider: &str,
        platform_user_hash: &str,
    ) -> Result<Option<RecipientBinding>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, RecipientBinding>(
            "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
             platform_user_hash, context_token, context_token_hash, \
             context_token_captured_at, context_token_stale_at, context_token_send_count, \
             keepalive_enabled, context_recovery_pending, \
             created_at, updated_at \
             FROM recipient_bindings \
             WHERE delivery_account_id = ? AND provider = ? AND platform_user_hash = ?",
        )
        .bind(delivery_account_id)
        .bind(provider)
        .bind(platform_user_hash)
        .fetch_optional(executor)
        .await
    }

    /// 列出某个逻辑接收人的全部平台绑定。
    pub async fn list_for_recipient<'e, E>(
        executor: E,
        recipient_id: i64,
    ) -> Result<Vec<RecipientBinding>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, RecipientBinding>(
            "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
             platform_user_hash, context_token, context_token_hash, \
             context_token_captured_at, context_token_stale_at, context_token_send_count, \
             keepalive_enabled, context_recovery_pending, \
             created_at, updated_at \
             FROM recipient_bindings WHERE recipient_id = ? ORDER BY delivery_account_id, id",
        )
        .bind(recipient_id)
        .fetch_all(executor)
        .await
    }

    /// 读取接收人在指定账号与 provider 下的绑定。
    pub async fn find_for_recipient_account_provider<'e, E>(
        executor: E,
        recipient_id: i64,
        delivery_account_id: i64,
        provider: &str,
    ) -> Result<Option<RecipientBinding>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, RecipientBinding>(
            "SELECT id, recipient_id, delivery_account_id, provider, platform_user_id, \
             platform_user_hash, context_token, context_token_hash, \
             context_token_captured_at, context_token_stale_at, context_token_send_count, \
             keepalive_enabled, context_recovery_pending, \
             created_at, updated_at \
             FROM recipient_bindings \
             WHERE recipient_id = ? AND delivery_account_id = ? AND provider = ?",
        )
        .bind(recipient_id)
        .bind(delivery_account_id)
        .bind(provider)
        .fetch_optional(executor)
        .await
    }

    /// 插入绑定。
    pub async fn insert<'e, E>(
        executor: E,
        binding: &NewRecipientBinding<'_>,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO recipient_bindings \
             (recipient_id, delivery_account_id, provider, platform_user_id, \
              platform_user_hash, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(binding.recipient_id)
        .bind(binding.delivery_account_id)
        .bind(binding.provider)
        .bind(binding.platform_user_id)
        .bind(binding.platform_user_hash)
        .bind(binding.created_at)
        .bind(binding.updated_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 删除接收人在指定账号与 provider 下的绑定。
    pub async fn delete_for_recipient_account_provider<'e, E>(
        executor: E,
        recipient_id: i64,
        delivery_account_id: i64,
        provider: &str,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "DELETE FROM recipient_bindings \
             WHERE recipient_id = ? AND delivery_account_id = ? AND provider = ?",
        )
        .bind(recipient_id)
        .bind(delivery_account_id)
        .bind(provider)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 登录轮换后把该账号下微信上下文统一标记 stale。
    pub async fn mark_context_stale_for_account<'e, E>(
        executor: E,
        delivery_account_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bindings SET context_token_stale_at = ?, updated_at = ? \
             WHERE delivery_account_id = ? AND provider = 'wechat_ilink' \
            AND context_token IS NOT NULL AND context_token_stale_at IS NULL",
        )
        .bind(now)
        .bind(now)
        .bind(delivery_account_id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 插入微信绑定并返回主键。
    #[allow(clippy::too_many_arguments)]
    pub async fn insert_wechat<'e, E>(
        executor: E,
        recipient_id: i64,
        delivery_account_id: i64,
        platform_user_id: &str,
        platform_user_hash: &str,
        context_token: Option<&str>,
        context_token_hash: Option<&str>,
        captured_at: Option<NaiveDateTime>,
        now: NaiveDateTime,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO recipient_bindings \
             (recipient_id, delivery_account_id, provider, platform_user_id, \
              platform_user_hash, context_token, context_token_hash, context_token_captured_at, \
              created_at, updated_at) \
             VALUES (?, ?, 'wechat_ilink', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(recipient_id)
        .bind(delivery_account_id)
        .bind(platform_user_id)
        .bind(platform_user_hash)
        .bind(context_token)
        .bind(context_token_hash)
        .bind(captured_at)
        .bind(now)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 刷新微信绑定的上下文 token。
    pub async fn update_context_token<'e, E>(
        executor: E,
        id: i64,
        cipher: &str,
        hash: &str,
        captured_at: NaiveDateTime,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bindings SET context_token = ?, context_token_hash = ?, \
             context_token_captured_at = ?, context_token_stale_at = NULL, \
             context_token_send_count = 0, updated_at = ? \
             WHERE id = ?",
        )
        .bind(cipher)
        .bind(hash)
        .bind(captured_at)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 更新微信绑定级保活提醒开关。
    pub async fn set_keepalive_enabled<'e, E>(
        executor: E,
        recipient_id: i64,
        delivery_account_id: i64,
        enabled: bool,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bindings SET keepalive_enabled = ?, updated_at = ? \
             WHERE recipient_id = ? AND delivery_account_id = ? \
             AND provider = 'wechat_ilink'",
        )
        .bind(enabled)
        .bind(now)
        .bind(recipient_id)
        .bind(delivery_account_id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 微信出站成功后递增当前 token 的出站计数。
    pub async fn increment_context_token_send_count<'e, E>(
        executor: E,
        id: i64,
        expected_hash: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bindings SET context_token_send_count = context_token_send_count + 1, \
             updated_at = ? WHERE id = ? AND provider = 'wechat_ilink' \
             AND context_token_hash = ?",
        )
        .bind(now)
        .bind(id)
        .bind(expected_hash)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 标记当前微信绑定等待恢复确认。
    pub async fn mark_context_recovery_pending<'e, E>(
        executor: E,
        id: i64,
        expected_hash: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bindings SET context_recovery_pending = TRUE, updated_at = ? \
             WHERE id = ? AND provider = 'wechat_ilink' AND context_token_hash = ?",
        )
        .bind(now)
        .bind(id)
        .bind(expected_hash)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 当前微信上下文的恢复确认已结算。
    pub async fn clear_context_recovery_pending<'e, E>(
        executor: E,
        id: i64,
        expected_hash: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bindings SET context_recovery_pending = FALSE, updated_at = ? \
             WHERE id = ? AND provider = 'wechat_ilink' AND context_token_hash = ? \
               AND context_recovery_pending = TRUE",
        )
        .bind(now)
        .bind(id)
        .bind(expected_hash)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 列出超过 30 天未刷新或 stale 超过 30 天的微信 context token。
    pub async fn list_context_tokens_to_clear<'e, E>(
        executor: E,
        cutoff: NaiveDateTime,
        limit: i64,
    ) -> Result<Vec<i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_scalar(
            "SELECT id FROM recipient_bindings \
             WHERE provider = 'wechat_ilink' \
             AND (context_token IS NOT NULL OR context_token_hash IS NOT NULL) \
             AND ((context_token_captured_at IS NOT NULL AND context_token_captured_at <= ?) \
               OR (context_token_stale_at IS NOT NULL AND context_token_stale_at <= ?)) \
             ORDER BY id LIMIT ?",
        )
        .bind(cutoff)
        .bind(cutoff)
        .bind(limit)
        .fetch_all(executor)
        .await
    }

    /// 清空 context token 密文与哈希，保留绑定本身。
    pub async fn clear_context_token<'e, E>(
        executor: E,
        id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bindings SET context_token = NULL, context_token_hash = NULL, \
             context_token_stale_at = COALESCE(context_token_stale_at, ?), updated_at = ? \
             WHERE id = ?",
        )
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 账号被通道、绑定或待完成绑定会话引用的数量。
    pub async fn reference_counts<'e, E>(
        executor: E,
        delivery_account_id: i64,
    ) -> Result<(i64, i64, i64), sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let row: (i64, i64, i64) = sqlx::query_as(
            "SELECT \
             (SELECT CAST(COUNT(*) AS SIGNED) FROM channel_destinations \
              WHERE delivery_account_id = ?) AS channels, \
             (SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bindings \
              WHERE delivery_account_id = ?) AS bindings, \
             (SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions \
              WHERE delivery_account_id = ? AND status = 'pending' AND expires_at > NOW()) \
              AS sessions",
        )
        .bind(delivery_account_id)
        .bind(delivery_account_id)
        .bind(delivery_account_id)
        .fetch_one(executor)
        .await?;
        Ok(row)
    }
}

/// 通道到投递账号的映射。
pub mod channel_destinations {
    use super::*;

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
}

/// 通道目标。
pub mod channel_targets {
    use super::*;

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
    pub async fn insert<'e, E>(
        executor: E,
        target: &NewChannelTarget<'_>,
    ) -> Result<i64, sqlx::Error>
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

    /// 接收人被通道目标引用的数量。
    pub async fn recipient_reference_count<'e, E>(
        executor: E,
        recipient_id: i64,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let count: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM channel_targets WHERE recipient_id = ?",
        )
        .bind(recipient_id)
        .fetch_one(executor)
        .await?;
        Ok(count)
    }
}

/// 入站插件安装状态。
pub mod plugins {
    use std::collections::HashMap;

    use super::*;

    /// 按 ID 查询安装状态。
    pub async fn find<'e, E>(executor: E, id: &str) -> Result<Option<PluginRow>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, PluginRow>(
            "SELECT id, source, enabled, installed_at, updated_at FROM plugins WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 全部安装记录。
    pub async fn list<'e, E>(executor: E) -> Result<Vec<PluginRow>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, PluginRow>(
            "SELECT id, source, enabled, installed_at, updated_at FROM plugins ORDER BY id",
        )
        .fetch_all(executor)
        .await
    }

    /// 安装内置插件；已存在时不覆盖启停状态。返回新增行数。
    pub async fn insert_if_missing<'e, E>(
        executor: E,
        id: &str,
        enabled: bool,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT IGNORE INTO plugins (id, source, enabled, installed_at, updated_at) \
             VALUES (?, 'builtin', ?, ?, ?)",
        )
        .bind(id)
        .bind(enabled)
        .bind(now)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 插件是否已安装且启用。
    pub async fn is_enabled<'e, E>(executor: E, id: &str) -> Result<bool, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let enabled: Option<bool> = sqlx::query_scalar("SELECT enabled FROM plugins WHERE id = ?")
            .bind(id)
            .fetch_optional(executor)
            .await?;
        Ok(enabled.unwrap_or(false))
    }

    /// 启停插件；返回是否命中安装记录。
    pub async fn set_enabled<'e, E>(
        executor: E,
        id: &str,
        enabled: bool,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query("UPDATE plugins SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled)
            .bind(now)
            .bind(id)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }

    /// 每个钩子类型的通道数量。
    pub async fn channel_counts<'e, E>(executor: E) -> Result<HashMap<String, i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT hook_type, COUNT(*) FROM channels GROUP BY hook_type")
                .fetch_all(executor)
                .await?;
        Ok(rows.into_iter().collect())
    }

    /// 指定用户拥有的通道数；用于普通用户的插件列表，避免泄露全站统计。
    pub async fn channel_counts_for_owner<'e, E>(
        executor: E,
        owner_user_id: i64,
    ) -> Result<HashMap<String, i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT c.hook_type, COUNT(*) FROM channels c \
             JOIN bot_profiles b ON b.id = c.bot_profile_id \
             WHERE b.owner_user_id = ? GROUP BY c.hook_type",
        )
        .bind(owner_user_id)
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// 安装自定义插件；`source` 固定为 `custom`，已存在时不覆盖启停状态。
    pub async fn insert_custom_if_missing<'e, E>(
        executor: E,
        id: &str,
        enabled: bool,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT IGNORE INTO plugins (id, source, enabled, installed_at, updated_at) \
             VALUES (?, 'custom', ?, ?, ?)",
        )
        .bind(id)
        .bind(enabled)
        .bind(now)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 删除安装记录。
    pub async fn delete<'e, E>(executor: E, id: &str) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query("DELETE FROM plugins WHERE id = ?")
            .bind(id)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }
}

/// 用户自定义入站插件定义。
pub mod custom_plugins {
    use super::*;

    /// 新自定义插件的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewCustomPlugin<'a> {
        /// URL 片段。
        pub slug: &'a str,
        /// 展示名称。
        pub name: &'a str,
        /// 说明。
        pub description: &'a str,
        /// 是否启用。
        pub enabled: bool,
        /// 覆盖全局请求体上限。
        pub body_limit: Option<i32>,
        /// 投递 ID 请求头数组。
        pub delivery_headers: &'a Value,
        /// 字段映射。
        pub message_rules: &'a Value,
        /// 创建者。
        pub created_by: i64,
        /// 创建时间。
        pub created_at: NaiveDateTime,
    }

    /// 自定义插件更新参数；`None` 表示保持原值。
    #[derive(Debug, Clone)]
    pub struct CustomPluginPatch<'a> {
        /// 展示名称。
        pub name: Option<&'a str>,
        /// 说明。
        pub description: Option<&'a str>,
        /// 是否启用。
        pub enabled: Option<bool>,
        /// 请求体上限；`Some(None)` 表示清除覆盖。
        pub body_limit: Option<Option<i32>>,
        /// 投递 ID 请求头数组。
        pub delivery_headers: Option<&'a Value>,
        /// 字段映射。
        pub message_rules: Option<&'a Value>,
        /// 更新时间。
        pub updated_at: NaiveDateTime,
    }

    /// 全部自定义插件，受无分页列表硬上限约束。
    pub async fn list<'e, E>(executor: E) -> Result<Vec<CustomPluginRow>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows = sqlx::query_as::<_, CustomPluginRow>(
            "SELECT id, slug, name, description, enabled, body_limit, delivery_headers, \
             message_rules, created_by, created_at, updated_at FROM custom_plugins \
             ORDER BY id LIMIT ?",
        )
        .bind(NON_PAGINATED_LIST_LIMIT)
        .fetch_all(executor)
        .await?;
        warn_if_list_truncated("custom_plugins", &rows);
        Ok(rows)
    }

    /// 启用中的自定义插件（注册表热加载用），受无分页列表硬上限约束。
    pub async fn list_enabled<'e, E>(executor: E) -> Result<Vec<CustomPluginRow>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows = sqlx::query_as::<_, CustomPluginRow>(
            "SELECT id, slug, name, description, enabled, body_limit, delivery_headers, \
             message_rules, created_by, created_at, updated_at FROM custom_plugins \
             WHERE enabled = TRUE ORDER BY id LIMIT ?",
        )
        .bind(NON_PAGINATED_LIST_LIMIT)
        .fetch_all(executor)
        .await?;
        warn_if_list_truncated("custom_plugins_enabled", &rows);
        Ok(rows)
    }

    /// 按 slug 查询。
    pub async fn find_by_slug<'e, E>(
        executor: E,
        slug: &str,
    ) -> Result<Option<CustomPluginRow>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, CustomPluginRow>(
            "SELECT id, slug, name, description, enabled, body_limit, delivery_headers, \
             message_rules, created_by, created_at, updated_at FROM custom_plugins WHERE slug = ?",
        )
        .bind(slug)
        .fetch_optional(executor)
        .await
    }

    /// 插入自定义插件，返回自增主键。
    pub async fn insert<'e, E>(
        executor: E,
        plugin: &NewCustomPlugin<'_>,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO custom_plugins (slug, name, description, enabled, body_limit, \
             delivery_headers, message_rules, created_by, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(plugin.slug)
        .bind(plugin.name)
        .bind(plugin.description)
        .bind(plugin.enabled)
        .bind(plugin.body_limit)
        .bind(plugin.delivery_headers)
        .bind(plugin.message_rules)
        .bind(plugin.created_by)
        .bind(plugin.created_at)
        .bind(plugin.created_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 按 slug 更新；返回受影响行数。
    pub async fn update<'e, E>(
        executor: E,
        slug: &str,
        patch: &CustomPluginPatch<'_>,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut query = QueryBuilder::<MySql>::new("UPDATE custom_plugins SET ");
        query.push("updated_at = ").push_bind(patch.updated_at);
        if let Some(value) = patch.name {
            query.push(", name = ").push_bind(value);
        }
        if let Some(value) = patch.description {
            query.push(", description = ").push_bind(value);
        }
        if let Some(value) = patch.enabled {
            query.push(", enabled = ").push_bind(value);
        }
        if let Some(value) = patch.body_limit {
            query.push(", body_limit = ").push_bind(value);
        }
        if let Some(value) = patch.delivery_headers {
            query.push(", delivery_headers = ").push_bind(value);
        }
        if let Some(value) = patch.message_rules {
            query.push(", message_rules = ").push_bind(value);
        }
        query.push(" WHERE slug = ").push_bind(slug);
        let result = query.build().execute(executor).await?;
        Ok(result.rows_affected())
    }

    /// 按 slug 删除；返回受影响行数。
    pub async fn delete<'e, E>(executor: E, slug: &str) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query("DELETE FROM custom_plugins WHERE slug = ?")
            .bind(slug)
            .execute(executor)
            .await?;
        Ok(result.rows_affected())
    }
}

/// OAuth2 提供方与账号绑定。
pub mod oauth {
    use super::*;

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
    pub async fn find_by_id<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<OAuthProvider>, sqlx::Error>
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
    pub async fn count_identities_for_user<'e, E>(
        executor: E,
        user_id: i64,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM auth_identities WHERE user_id = ?")
                .bind(user_id)
                .fetch_one(executor)
                .await?;
        Ok(count)
    }
}

/// 后台审计日志。
pub mod audit {
    use std::collections::HashMap;

    use super::*;

    /// 一条审计记录的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewAuditLog<'a> {
        /// 操作者。
        pub actor_user_id: Option<i64>,
        /// 动作。
        pub action: &'a str,
        /// 目标类型。
        pub target_type: Option<&'a str>,
        /// 目标 ID。
        pub target_id: Option<&'a str>,
        /// 详情（JSON）。
        pub detail: Option<&'a Value>,
        /// 客户端 IP。
        pub ip: Option<&'a str>,
        /// 创建时间。
        pub created_at: NaiveDateTime,
    }

    /// 查询过滤条件；所有字段均为可选。
    #[derive(Debug, Clone, Default)]
    pub struct AuditFilter<'a> {
        /// 动作精确匹配。
        pub action: Option<&'a str>,
        /// 操作者。
        pub actor_user_id: Option<i64>,
        /// 目标类型精确匹配。
        pub target_type: Option<&'a str>,
        /// 目标 ID 精确匹配。
        pub target_id: Option<&'a str>,
        /// 关键词（动作 / 目标 / IP 的模糊匹配）。
        pub keyword: Option<&'a str>,
        /// 起始时间（含）。
        pub since: Option<NaiveDateTime>,
        /// 结束时间（不含）。
        pub until: Option<NaiveDateTime>,
    }

    /// 插入审计记录。
    pub async fn insert<'e, E>(executor: E, entry: &NewAuditLog<'_>) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO admin_audit_logs (actor_user_id, action, target_type, target_id, detail, \
             ip, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(entry.actor_user_id)
        .bind(entry.action)
        .bind(entry.target_type)
        .bind(entry.target_id)
        .bind(entry.detail)
        .bind(entry.ip)
        .bind(entry.created_at)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 追加过滤条件（固定 SQL 片段 + 绑定参数）。
    fn push_filters(qb: &mut QueryBuilder<MySql>, filter: &AuditFilter<'_>) {
        qb.push(" WHERE 1 = 1");
        if let Some(action) = filter.action {
            qb.push(" AND l.action = ").push_bind(action);
        }
        if let Some(actor_user_id) = filter.actor_user_id {
            qb.push(" AND l.actor_user_id = ").push_bind(actor_user_id);
        }
        if let Some(target_type) = filter.target_type {
            qb.push(" AND l.target_type = ").push_bind(target_type);
        }
        if let Some(target_id) = filter.target_id {
            qb.push(" AND l.target_id = ").push_bind(target_id);
        }
        if let Some(keyword) = filter.keyword {
            let pattern = like_contains(keyword);
            qb.push(" AND (l.action LIKE ")
                .push_bind(pattern.clone())
                .push(" OR l.target_type LIKE ")
                .push_bind(pattern.clone())
                .push(" OR l.target_id LIKE ")
                .push_bind(pattern.clone())
                .push(" OR l.ip LIKE ")
                .push_bind(pattern)
                .push(")");
        }
        if let Some(since) = filter.since {
            qb.push(" AND l.created_at >= ").push_bind(since);
        }
        if let Some(until) = filter.until {
            qb.push(" AND l.created_at < ").push_bind(until);
        }
    }

    /// 统计满足条件的记录数。
    pub async fn count<'e, E>(executor: E, filter: &AuditFilter<'_>) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb =
            QueryBuilder::<MySql>::new("SELECT CAST(COUNT(*) AS SIGNED) FROM admin_audit_logs l");
        push_filters(&mut qb, filter);
        qb.build_query_scalar::<i64>().fetch_one(executor).await
    }

    /// 分页查询审计记录与操作者用户名（按 id 倒序）。
    ///
    /// 操作者为系统时用户名为 `None`；用户名为空的账号回退到邮箱。
    pub async fn list<'e, E>(
        executor: E,
        filter: &AuditFilter<'_>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<(AdminAuditLog, Option<String>)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT l.id, l.actor_user_id, l.action, l.target_type, l.target_id, l.detail, l.ip, \
             l.created_at, COALESCE(NULLIF(u.name, ''), u.email) AS actor_name \
             FROM admin_audit_logs l LEFT JOIN users u ON u.id = l.actor_user_id",
        );
        push_filters(&mut qb, filter);
        qb.push(" ORDER BY l.id DESC LIMIT ")
            .push_bind(limit)
            .push(" OFFSET ")
            .push_bind(offset);
        let rows = qb.build().fetch_all(executor).await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let log = AdminAuditLog::from_row(&row)?;
            let actor_name: Option<String> = row.try_get("actor_name")?;
            result.push((log, actor_name));
        }
        Ok(result)
    }

    /// 批量取用户显示名（用户名为空时回退邮箱），供目标描述使用。
    pub async fn user_names<'e, E>(
        executor: E,
        ids: &[i64],
    ) -> Result<HashMap<i64, String>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT id, COALESCE(NULLIF(name, ''), email) AS label FROM users WHERE id IN (",
        );
        let mut separated = qb.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
        qb.push(")");
        let rows = qb.build().fetch_all(executor).await?;
        let mut result = HashMap::with_capacity(rows.len());
        for row in rows {
            result.insert(row.try_get("id")?, row.try_get("label")?);
        }
        Ok(result)
    }

    /// 批量取机器人名称。
    pub async fn bot_names<'e, E>(
        executor: E,
        ids: &[i64],
    ) -> Result<HashMap<i64, String>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb =
            QueryBuilder::<MySql>::new("SELECT id, name AS label FROM bot_profiles WHERE id IN (");
        let mut separated = qb.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
        qb.push(")");
        let rows = qb.build().fetch_all(executor).await?;
        let mut result = HashMap::with_capacity(rows.len());
        for row in rows {
            result.insert(row.try_get("id")?, row.try_get("label")?);
        }
        Ok(result)
    }

    /// 批量取通道的接入平台与所属机器人 ID。
    pub async fn channel_refs<'e, E>(
        executor: E,
        ids: &[i64],
    ) -> Result<HashMap<i64, (String, Option<i64>)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT id, hook_type, bot_profile_id FROM channels WHERE id IN (",
        );
        let mut separated = qb.separated(", ");
        for id in ids {
            separated.push_bind(id);
        }
        qb.push(")");
        let rows = qb.build().fetch_all(executor).await?;
        let mut result = HashMap::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("id")?;
            let hook_type: String = row.try_get("hook_type")?;
            let bot_profile_id: Option<i64> = row.try_get("bot_profile_id")?;
            result.insert(id, (hook_type, bot_profile_id));
        }
        Ok(result)
    }

    /// 批量取自定义插件名称（按 slug）。
    pub async fn custom_plugin_names<'e, E>(
        executor: E,
        slugs: &[&str],
    ) -> Result<HashMap<String, String>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        if slugs.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT slug, name AS label FROM custom_plugins WHERE slug IN (",
        );
        let mut separated = qb.separated(", ");
        for slug in slugs {
            separated.push_bind(slug);
        }
        qb.push(")");
        let rows = qb.build().fetch_all(executor).await?;
        let mut result = HashMap::with_capacity(rows.len());
        for row in rows {
            result.insert(row.try_get("slug")?, row.try_get("label")?);
        }
        Ok(result)
    }

    /// 批量取 OAuth 提供方展示名（按 key）。
    pub async fn oauth_provider_names<'e, E>(
        executor: E,
        keys: &[&str],
    ) -> Result<HashMap<String, String>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT `key`, display_name AS label FROM oauth_providers WHERE `key` IN (",
        );
        let mut separated = qb.separated(", ");
        for key in keys {
            separated.push_bind(key);
        }
        qb.push(")");
        let rows = qb.build().fetch_all(executor).await?;
        let mut result = HashMap::with_capacity(rows.len());
        for row in rows {
            result.insert(row.try_get("key")?, row.try_get("label")?);
        }
        Ok(result)
    }
}

/// 逻辑 delivery 与 leg/target 明细。
pub mod deliveries {
    use super::*;

    /// 新 delivery 插入参数。
    #[derive(Debug, Clone)]
    pub struct NewDelivery<'a> {
        /// 所有者。
        pub owner_user_id: i64,
        /// 通道。
        pub channel_id: Option<i64>,
        /// 幂等请求 ID。
        pub request_id: &'a str,
        /// 平台投递 ID 原文。
        pub provider_delivery_id: Option<&'a str>,
        /// 平台投递 ID 哈希。
        pub provider_delivery_hash: Option<&'a str>,
        /// 重试来源。
        pub retry_of_delivery_id: Option<i64>,
        /// 模式。
        pub mode: &'a str,
        /// 主 provider。
        pub primary_provider: Option<&'a str>,
        /// 钩子类型。
        pub hook_type: &'a str,
        /// 推送来源。
        pub push_source: &'a str,
        /// 来源消息类型。
        pub source_msgtype: &'a str,
        /// 原始请求体。
        pub payload: Option<&'a Value>,
        /// 渲染正文。
        pub content_text: &'a str,
        /// 渲染格式：0 纯文本 / 2 Markdown。
        pub content_msg_type: i32,
        /// Markdown 正文；纯文本消息为空。
        pub content_markdown: Option<&'a str>,
        /// 正文字符数。
        pub content_len: i32,
        /// 目标总数。
        pub total_targets: i32,
        /// 创建时间。
        pub created_at: NaiveDateTime,
        /// 更新时间。
        pub updated_at: NaiveDateTime,
    }

    /// delivery 列表过滤条件。
    #[derive(Debug, Clone, Default)]
    pub struct DeliveryFilter<'a> {
        /// 所有者；`None` 表示全站。
        pub owner_user_id: Option<i64>,
        /// 钩子类型。
        pub hook_type: Option<&'a str>,
        /// 状态。
        pub status: Option<&'a str>,
        /// 请求 ID / 正文关键词。
        pub keyword: Option<&'a str>,
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Delivery>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Delivery>(
            "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
             provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
             push_source, source_msgtype, payload, content_text, content_msg_type, \
             content_markdown, content_len, status, \
             total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
             pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
             completed_at FROM deliveries WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按请求幂等键查询。
    pub async fn find_by_request_id<'e, E>(
        executor: E,
        request_id: &str,
    ) -> Result<Option<Delivery>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Delivery>(
            "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
             provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
             push_source, source_msgtype, payload, content_text, content_msg_type, \
             content_markdown, content_len, status, \
             total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
             pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
             completed_at FROM deliveries WHERE request_id = ?",
        )
        .bind(request_id)
        .fetch_optional(executor)
        .await
    }

    /// 按通道与平台投递 ID 哈希查询，供 Webhook 幂等判重。
    pub async fn find_by_provider_delivery_hash<'e, E>(
        executor: E,
        channel_id: i64,
        provider_delivery_hash: &str,
    ) -> Result<Option<Delivery>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Delivery>(
            "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
             provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
             push_source, source_msgtype, payload, content_text, content_msg_type, \
             content_markdown, content_len, status, \
             total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
             pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
             completed_at FROM deliveries \
             WHERE channel_id = ? AND provider_delivery_hash = ?",
        )
        .bind(channel_id)
        .bind(provider_delivery_hash)
        .fetch_optional(executor)
        .await
    }

    /// 最近 delivery；`owner_user_id` 为 `None` 时返回全站。
    pub async fn list_recent_for_owner<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Delivery>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Delivery>(
            "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
             provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
             push_source, source_msgtype, payload, content_text, content_msg_type, \
             content_markdown, content_len, status, \
             total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
             pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
             completed_at FROM deliveries \
             WHERE (? IS NULL OR owner_user_id = ?) ORDER BY id DESC LIMIT ?",
        )
        .bind(owner_user_id)
        .bind(owner_user_id)
        .bind(limit)
        .fetch_all(executor)
        .await
    }

    /// 插入 delivery。
    pub async fn insert<'e, E>(executor: E, delivery: &NewDelivery<'_>) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, channel_id, request_id, provider_delivery_id, \
              provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, \
              hook_type, push_source, source_msgtype, payload, content_text, \
              content_msg_type, content_markdown, content_len, status, total_targets, \
              created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?)",
        )
        .bind(delivery.owner_user_id)
        .bind(delivery.channel_id)
        .bind(delivery.request_id)
        .bind(delivery.provider_delivery_id)
        .bind(delivery.provider_delivery_hash)
        .bind(delivery.retry_of_delivery_id)
        .bind(delivery.mode)
        .bind(delivery.primary_provider)
        .bind(delivery.hook_type)
        .bind(delivery.push_source)
        .bind(delivery.source_msgtype)
        .bind(delivery.payload)
        .bind(delivery.content_text)
        .bind(delivery.content_msg_type)
        .bind(delivery.content_markdown)
        .bind(delivery.content_len)
        .bind(delivery.total_targets)
        .bind(delivery.created_at)
        .bind(delivery.updated_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 在事务中锁定 delivery 行，供并行 leg 安全汇总。
    pub async fn lock_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Delivery>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Delivery>(
            "SELECT id, owner_user_id, channel_id, request_id, provider_delivery_id, \
             provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
             push_source, source_msgtype, payload, content_text, content_msg_type, \
             content_markdown, content_len, status, \
             total_targets, delivered_targets, unconfirmed_targets, failed_targets, \
             pending_targets, cancelled_targets, expired_targets, created_at, updated_at, \
             completed_at FROM deliveries WHERE id = ? FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 更新 delivery 汇总状态与计数。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_summary<'e, E>(
        executor: E,
        id: i64,
        status: &str,
        summary: &crate::services::delivery::domain::DeliverySummary,
        completed_at: Option<NaiveDateTime>,
        updated_at: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE deliveries SET status = ?, total_targets = ?, delivered_targets = ?, \
             unconfirmed_targets = ?, failed_targets = ?, pending_targets = ?, \
             cancelled_targets = ?, expired_targets = ?, completed_at = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(status)
        .bind(summary.total_targets)
        .bind(summary.delivered_targets)
        .bind(summary.unconfirmed_targets)
        .bind(summary.failed_targets)
        .bind(summary.pending_targets)
        .bind(summary.cancelled_targets)
        .bind(summary.expired_targets)
        .bind(completed_at)
        .bind(updated_at)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 同步回退失败后清除平台投递哈希，允许同一投递 ID 重投。
    pub async fn clear_provider_delivery_hash<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result =
            sqlx::query("UPDATE deliveries SET provider_delivery_hash = NULL WHERE id = ?")
                .bind(id)
                .execute(executor)
                .await?;
        Ok(result.rows_affected())
    }

    /// 统计满足过滤条件的 delivery 数。
    pub async fn count<'e, E>(executor: E, filter: &DeliveryFilter<'_>) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new("SELECT COUNT(*) FROM deliveries d");
        push_delivery_filters(&mut qb, filter);
        qb.build_query_scalar().fetch_one(executor).await
    }

    /// 分页列出 delivery。
    pub async fn list<'e, E>(
        executor: E,
        filter: &DeliveryFilter<'_>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Delivery>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT d.id, d.owner_user_id, d.channel_id, d.request_id, \
             d.provider_delivery_id, d.provider_delivery_hash, d.retry_of_delivery_id, \
             d.mode, d.primary_provider, d.hook_type, d.push_source, d.source_msgtype, \
             d.payload, d.content_text, d.content_msg_type, d.content_markdown, \
             d.content_len, d.status, d.total_targets, \
             d.delivered_targets, d.unconfirmed_targets, d.failed_targets, \
             d.pending_targets, d.cancelled_targets, d.expired_targets, d.created_at, \
             d.updated_at, d.completed_at FROM deliveries d",
        );
        push_delivery_filters(&mut qb, filter);
        qb.push(" ORDER BY d.id DESC LIMIT ")
            .push_bind(limit)
            .push(" OFFSET ")
            .push_bind(offset);
        qb.build_query_as().fetch_all(executor).await
    }

    fn push_delivery_filters(qb: &mut QueryBuilder<MySql>, filter: &DeliveryFilter<'_>) {
        let mut separator = " WHERE ";
        if let Some(owner_user_id) = filter.owner_user_id {
            qb.push(separator)
                .push("d.owner_user_id = ")
                .push_bind(owner_user_id);
            separator = " AND ";
        }
        if let Some(hook_type) = filter.hook_type {
            qb.push(separator)
                .push("d.hook_type = ")
                .push_bind(hook_type);
            separator = " AND ";
        }
        if let Some(status) = filter.status {
            qb.push(separator).push("d.status = ").push_bind(status);
            separator = " AND ";
        }
        if let Some(keyword) = filter.keyword {
            let pattern = like_contains(keyword);
            qb.push(separator)
                .push("(d.request_id LIKE ")
                .push_bind(pattern.clone())
                .push(" ESCAPE '\\\\' OR d.content_text LIKE ")
                .push_bind(pattern)
                .push(" ESCAPE '\\\\')");
        }
    }

    /// 业务 delivery 统计。
    #[derive(Debug, Clone, Default)]
    pub struct DeliveryStatusCounts {
        /// 总数。
        pub total: i64,
        /// 已送达。
        pub delivered: i64,
        /// 部分送达。
        pub partial: i64,
        /// 失败。
        pub failed: i64,
        /// 等待微信上下文。
        pub waiting_token: i64,
        /// 已过期。
        pub expired: i64,
        /// 已取消。
        pub cancelled: i64,
        /// 待执行。
        pub pending: i64,
        /// 执行中。
        pub running: i64,
    }

    /// 指定时间区间内的 delivery 状态计数。
    pub async fn status_counts_between<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
        start: NaiveDateTime,
        end: NaiveDateTime,
    ) -> Result<DeliveryStatusCounts, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let row = sqlx::query(
            "SELECT CAST(COUNT(*) AS SIGNED) AS total, \
             COALESCE(CAST(SUM(status = 'delivered') AS SIGNED), 0) AS delivered, \
             COALESCE(CAST(SUM(status = 'partial') AS SIGNED), 0) AS partial, \
             COALESCE(CAST(SUM(status = 'failed') AS SIGNED), 0) AS failed, \
             COALESCE(CAST(SUM(status = 'waiting_token') AS SIGNED), 0) AS waiting_token, \
             COALESCE(CAST(SUM(status = 'expired') AS SIGNED), 0) AS expired, \
             COALESCE(CAST(SUM(status = 'cancelled') AS SIGNED), 0) AS cancelled, \
             COALESCE(CAST(SUM(status = 'pending') AS SIGNED), 0) AS pending, \
             COALESCE(CAST(SUM(status = 'running') AS SIGNED), 0) AS running \
             FROM deliveries WHERE created_at >= ? AND created_at < ? \
             AND (? IS NULL OR owner_user_id = ?)",
        )
        .bind(start)
        .bind(end)
        .bind(owner_user_id)
        .bind(owner_user_id)
        .fetch_one(executor)
        .await?;
        Ok(DeliveryStatusCounts {
            total: row.try_get("total")?,
            delivered: row.try_get("delivered")?,
            partial: row.try_get("partial")?,
            failed: row.try_get("failed")?,
            waiting_token: row.try_get("waiting_token")?,
            expired: row.try_get("expired")?,
            cancelled: row.try_get("cancelled")?,
            pending: row.try_get("pending")?,
            running: row.try_get("running")?,
        })
    }
}

/// 单个 provider/账号的投递尝试。
pub mod delivery_legs {
    use super::*;

    /// 新 leg。
    #[derive(Debug, Clone)]
    pub struct NewDeliveryLeg<'a> {
        /// delivery。
        pub delivery_id: i64,
        /// 所有者。
        pub owner_user_id: i64,
        /// provider。
        pub provider: &'a str,
        /// 账号。
        pub delivery_account_id: Option<i64>,
        /// 角色。
        pub leg_role: &'a str,
        /// target 数。
        pub target_count: i32,
        /// 初始状态；主备无需执行的备用 leg 使用 `not_needed`。
        pub status: &'a str,
        /// 创建时间。
        pub created_at: NaiveDateTime,
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<DeliveryLeg>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryLeg>(
            "SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
             dispatch_state, dispatch_attempts, attempt_count, target_count, \
             delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
             error_code, error_message, last_dispatched_at, started_at, completed_at, \
             created_at, updated_at FROM delivery_legs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按 delivery 列出全部 leg。
    pub async fn list_for_delivery<'e, E>(
        executor: E,
        delivery_id: i64,
    ) -> Result<Vec<DeliveryLeg>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryLeg>(
            "SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
             dispatch_state, dispatch_attempts, attempt_count, target_count, \
             delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
             error_code, error_message, last_dispatched_at, started_at, completed_at, \
             created_at, updated_at FROM delivery_legs \
             WHERE delivery_id = ? ORDER BY id",
        )
        .bind(delivery_id)
        .fetch_all(executor)
        .await
    }

    /// worker 恢复派发：未完成的 leg 且派发状态为 ready/failed。
    pub async fn list_ready_for_dispatch<'e, E>(
        executor: E,
        limit: i64,
    ) -> Result<Vec<DeliveryLeg>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryLeg>(
            "SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
             dispatch_state, dispatch_attempts, attempt_count, target_count, \
             delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
             error_code, error_message, last_dispatched_at, started_at, completed_at, \
             created_at, updated_at FROM delivery_legs \
             WHERE completed_at IS NULL AND dispatch_state IN ('ready', 'failed') \
             ORDER BY id LIMIT ?",
        )
        .bind(limit)
        .fetch_all(executor)
        .await
    }

    /// 按 delivery 列出 leg 与账号名称，供详情时间线使用。
    pub async fn list_detail_for_delivery<'e, E>(
        executor: E,
        delivery_id: i64,
    ) -> Result<Vec<(DeliveryLeg, Option<String>)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows = sqlx::query(
            "SELECT l.id, l.delivery_id, l.owner_user_id, l.provider, \
             l.delivery_account_id, l.leg_role, l.status, l.dispatch_state, \
             l.dispatch_attempts, l.attempt_count, l.target_count, l.delivered_targets, \
             l.unconfirmed_targets, l.failed_targets, l.pending_targets, l.error_code, \
             l.error_message, l.last_dispatched_at, l.started_at, l.completed_at, \
             l.created_at, l.updated_at, a.name AS delivery_account_name \
             FROM delivery_legs l LEFT JOIN delivery_accounts a ON a.id = l.delivery_account_id \
             WHERE l.delivery_id = ? ORDER BY l.id",
        )
        .bind(delivery_id)
        .fetch_all(executor)
        .await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            result.push((
                DeliveryLeg::from_row(&row)?,
                row.try_get("delivery_account_name")?,
            ));
        }
        Ok(result)
    }

    /// 插入 delivery leg，返回自增主键。
    pub async fn insert<'e, E>(executor: E, leg: &NewDeliveryLeg<'_>) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let dispatch_state = if leg.status == "not_needed" {
            "queued"
        } else {
            "ready"
        };
        let result = sqlx::query(
            "INSERT INTO delivery_legs \
             (delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
              dispatch_state, target_count, created_at, updated_at, completed_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(leg.delivery_id)
        .bind(leg.owner_user_id)
        .bind(leg.provider)
        .bind(leg.delivery_account_id)
        .bind(leg.leg_role)
        .bind(leg.status)
        .bind(dispatch_state)
        .bind(leg.target_count)
        .bind(leg.created_at)
        .bind(leg.created_at)
        .bind((leg.status == "not_needed").then_some(leg.created_at))
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 标记 leg 开始执行并增加尝试次数。
    pub async fn mark_running<'e, E>(
        executor: E,
        id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_legs SET status = 'running', attempt_count = attempt_count + 1, \
             started_at = COALESCE(started_at, ?), error_code = NULL, error_message = NULL, \
             updated_at = ? WHERE id = ?",
        )
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 记录一次派发结果；`queued` 表示队列已接收，`failed` 等待维护补派。
    pub async fn update_dispatch<'e, E>(
        executor: E,
        id: i64,
        dispatch_state: &str,
        error_code: Option<&str>,
        error_message: Option<&str>,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_legs SET dispatch_state = ?, \
             dispatch_attempts = dispatch_attempts + 1, last_dispatched_at = ?, \
             error_code = ?, error_message = ?, updated_at = ? WHERE id = ?",
        )
        .bind(dispatch_state)
        .bind(now)
        .bind(error_code)
        .bind(error_message)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 更新 leg 汇总状态与计数。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_summary<'e, E>(
        executor: E,
        id: i64,
        status: &str,
        target_count: i32,
        delivered: i32,
        unconfirmed: i32,
        failed: i32,
        pending: i32,
        error_code: Option<&str>,
        error_message: Option<&str>,
        completed_at: Option<NaiveDateTime>,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_legs SET status = ?, target_count = ?, delivered_targets = ?, \
             unconfirmed_targets = ?, failed_targets = ?, pending_targets = ?, \
             error_code = ?, error_message = ?, completed_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(target_count)
        .bind(delivered)
        .bind(unconfirmed)
        .bind(failed)
        .bind(pending)
        .bind(error_code)
        .bind(error_message)
        .bind(completed_at)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 按 delivery、provider 与角色查询 leg。
    pub async fn find_by_delivery_provider_role<'e, E>(
        executor: E,
        delivery_id: i64,
        provider: &str,
        leg_role: &str,
    ) -> Result<Option<DeliveryLeg>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryLeg>(
            "SELECT id, delivery_id, owner_user_id, provider, delivery_account_id, leg_role, status, \
             dispatch_state, dispatch_attempts, attempt_count, target_count, \
             delivered_targets, unconfirmed_targets, failed_targets, pending_targets, \
             error_code, error_message, last_dispatched_at, started_at, completed_at, \
             created_at, updated_at FROM delivery_legs \
             WHERE delivery_id = ? AND provider = ? AND leg_role = ?",
        )
        .bind(delivery_id)
        .bind(provider)
        .bind(leg_role)
        .fetch_optional(executor)
        .await
    }

    /// leg 运维统计。
    #[derive(Debug, Clone, Default)]
    pub struct DeliveryLegCounts {
        /// leg 总数，不包含无需执行的备用 leg。
        pub total: i64,
        /// 成功。
        pub succeeded: i64,
        /// 失败。
        pub failed: i64,
        /// 跳过/不需要。
        pub skipped: i64,
        /// 实际进入执行的 fallback leg 数。
        pub fallback: i64,
    }

    /// 指定交付创建时间区间内的 leg 统计。
    pub async fn status_counts_between<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
        start: NaiveDateTime,
        end: NaiveDateTime,
    ) -> Result<DeliveryLegCounts, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let row = sqlx::query(
            "SELECT COALESCE(CAST(SUM(l.status <> 'not_needed') AS SIGNED), 0) AS total, \
             COALESCE(CAST(SUM(l.status = 'succeeded') AS SIGNED), 0) AS succeeded, \
             COALESCE(CAST(SUM(l.status = 'failed') AS SIGNED), 0) AS failed, \
             COALESCE(CAST(SUM(l.status IN ('skipped', 'not_needed')) AS SIGNED), 0) AS skipped, \
             COALESCE( \
               CAST(SUM(l.leg_role = 'fallback' AND l.status <> 'not_needed') AS SIGNED), 0 \
             ) AS fallback \
             FROM delivery_legs l JOIN deliveries d ON d.id = l.delivery_id \
             WHERE d.created_at >= ? AND d.created_at < ? \
             AND (? IS NULL OR l.owner_user_id = ?)",
        )
        .bind(start)
        .bind(end)
        .bind(owner_user_id)
        .bind(owner_user_id)
        .fetch_one(executor)
        .await?;
        Ok(DeliveryLegCounts {
            total: row.try_get("total")?,
            succeeded: row.try_get("succeeded")?,
            failed: row.try_get("failed")?,
            skipped: row.try_get("skipped")?,
            fallback: row.try_get("fallback")?,
        })
    }
}

/// 单个接收人或 QQ 群的投递结果。
pub mod delivery_leg_targets {
    use super::*;

    /// 新 target。
    #[derive(Debug, Clone)]
    pub struct NewDeliveryLegTarget<'a> {
        /// delivery。
        pub delivery_id: i64,
        /// leg。
        pub delivery_leg_id: i64,
        /// 通道目标 ID，同一 delivery 内的逻辑 target 键。
        pub channel_target_id: Option<i64>,
        /// 接收人。
        pub recipient_id: Option<i64>,
        /// 创建时绑定。
        pub recipient_binding_id: Option<i64>,
        /// 类型。
        pub target_kind: &'a str,
        /// 平台目标（密文）。
        pub platform_target: Option<&'a str>,
        /// 平台目标哈希。
        pub target_hash: &'a str,
        /// 展示文本。
        pub target_label: &'a str,
        /// 创建时间。
        pub created_at: NaiveDateTime,
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<DeliveryLegTarget>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryLegTarget>(
            "SELECT id, delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
             recipient_binding_id, \
             target_kind, platform_target, target_hash, target_label, status, attempts, \
             error_code, error_message, cancel_reason, duration_ms, provider_request_id, sent_at, \
             completed_at, created_at, updated_at FROM delivery_leg_targets WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 更新单个 target 的执行结果。
    #[allow(clippy::too_many_arguments)]
    pub async fn update_result<'e, E>(
        executor: E,
        id: i64,
        status: &str,
        error_code: Option<&str>,
        error_message: Option<&str>,
        duration_ms: f64,
        provider_request_id: Option<&str>,
        sent_at: Option<NaiveDateTime>,
        completed_at: Option<NaiveDateTime>,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_leg_targets SET status = ?, attempts = attempts + 1, \
             error_code = ?, error_message = ?, duration_ms = ?, provider_request_id = ?, \
             sent_at = COALESCE(?, sent_at), completed_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(error_code)
        .bind(error_message)
        .bind(duration_ms)
        .bind(provider_request_id)
        .bind(sent_at)
        .bind(completed_at)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 列出 leg 中仍需执行的 target ID；已送达、终止失败、取消与过期均不重试。
    pub async fn list_retryable_ids_for_leg<'e, E>(
        executor: E,
        delivery_leg_id: i64,
    ) -> Result<Vec<i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_scalar(
            "SELECT id FROM delivery_leg_targets \
             WHERE delivery_leg_id = ? AND status IN ('pending', 'running') ORDER BY id",
        )
        .bind(delivery_leg_id)
        .fetch_all(executor)
        .await
    }

    /// 把 leg 中尚未完成的 target 标记为过期。
    pub async fn expire_pending<'e, E>(
        executor: E,
        delivery_leg_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_leg_targets SET status = 'expired', error_code = 'expired', \
             error_message = '任务已过期', completed_at = ?, updated_at = ? \
             WHERE delivery_leg_id = ? AND status IN ('pending', 'running')",
        )
        .bind(now)
        .bind(now)
        .bind(delivery_leg_id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 按 leg 列出全部 target。
    pub async fn list_for_leg<'e, E>(
        executor: E,
        delivery_leg_id: i64,
    ) -> Result<Vec<DeliveryLegTarget>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryLegTarget>(
            "SELECT id, delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
             recipient_binding_id, \
             target_kind, platform_target, target_hash, target_label, status, attempts, \
             error_code, error_message, cancel_reason, duration_ms, provider_request_id, sent_at, \
             completed_at, created_at, updated_at FROM delivery_leg_targets \
             WHERE delivery_leg_id = ? ORDER BY id",
        )
        .bind(delivery_leg_id)
        .fetch_all(executor)
        .await
    }

    /// 列出仍因 `ret=-2` 等待恢复的微信 target 逻辑键，用于 QQ 转投提醒匹配。
    pub async fn list_pending_context_expired_for_delivery<'e, E>(
        executor: E,
        delivery_id: i64,
    ) -> Result<Vec<(Option<i64>, Option<i64>)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as(
            "SELECT wt.channel_target_id, wt.recipient_id \
             FROM delivery_leg_targets wt \
             JOIN delivery_legs wl ON wl.id = wt.delivery_leg_id \
             WHERE wt.delivery_id = ? AND wl.provider = 'wechat_ilink' \
               AND wl.leg_role = 'primary' \
               AND wt.status = 'pending' AND wt.error_code = '-2'",
        )
        .bind(delivery_id)
        .fetch_all(executor)
        .await
    }

    /// 主备 QQ 已送达时，把对应的过期微信 target 收敛为被接管。
    pub async fn cancel_superseded_for_delivery<'e, E>(
        executor: E,
        delivery_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_leg_targets wt \
             JOIN delivery_legs wl ON wl.id = wt.delivery_leg_id \
             JOIN deliveries d ON d.id = wt.delivery_id \
             JOIN delivery_leg_targets qt ON qt.delivery_id = wt.delivery_id \
             JOIN delivery_legs ql ON ql.id = qt.delivery_leg_id \
             SET wt.status = 'cancelled', wt.cancel_reason = 'superseded_by_provider', \
                 wt.completed_at = ?, wt.updated_at = ? \
             WHERE wt.delivery_id = ? AND d.mode = 'failover' \
               AND wl.provider = 'wechat_ilink' AND wl.leg_role = 'primary' \
               AND wt.status = 'pending' AND wt.error_code = '-2' \
               AND ql.provider = 'qq' AND ql.leg_role = 'fallback' \
               AND qt.status IN ('delivered', 'delivered_unconfirmed') \
               AND ((wt.channel_target_id IS NOT NULL \
                     AND wt.channel_target_id = qt.channel_target_id) \
                 OR (wt.channel_target_id IS NULL AND wt.recipient_id IS NOT NULL \
                     AND wt.recipient_id = qt.recipient_id))",
        )
        .bind(now)
        .bind(now)
        .bind(delivery_id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 按 leg 读取全部 target ID，供派发任务以数组形式携带。
    pub async fn list_ids_for_leg<'e, E>(
        executor: E,
        delivery_leg_id: i64,
    ) -> Result<Vec<i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_scalar(
            "SELECT id FROM delivery_leg_targets WHERE delivery_leg_id = ? ORDER BY id",
        )
        .bind(delivery_leg_id)
        .fetch_all(executor)
        .await
    }

    /// 按 delivery 列出全部 target，供时间线读取。
    pub async fn list_for_delivery<'e, E>(
        executor: E,
        delivery_id: i64,
    ) -> Result<Vec<DeliveryLegTarget>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryLegTarget>(
            "SELECT id, delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
             recipient_binding_id, \
             target_kind, platform_target, target_hash, target_label, status, attempts, \
             error_code, error_message, cancel_reason, duration_ms, provider_request_id, sent_at, \
             completed_at, created_at, updated_at FROM delivery_leg_targets \
             WHERE delivery_id = ? ORDER BY delivery_leg_id, id",
        )
        .bind(delivery_id)
        .fetch_all(executor)
        .await
    }

    /// 插入 target，返回自增主键。
    pub async fn insert<'e, E>(
        executor: E,
        target: &NewDeliveryLegTarget<'_>,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO delivery_leg_targets \
             (delivery_id, delivery_leg_id, channel_target_id, recipient_id, \
              recipient_binding_id, target_kind, platform_target, target_hash, target_label, \
              status, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)",
        )
        .bind(target.delivery_id)
        .bind(target.delivery_leg_id)
        .bind(target.channel_target_id)
        .bind(target.recipient_id)
        .bind(target.recipient_binding_id)
        .bind(target.target_kind)
        .bind(target.platform_target)
        .bind(target.target_hash)
        .bind(target.target_label)
        .bind(target.created_at)
        .bind(target.created_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// target 运维统计。
    #[derive(Debug, Clone, Default)]
    pub struct DeliveryTargetCounts {
        /// target 总数。
        pub total: i64,
        /// 已确认送达。
        pub delivered: i64,
        /// 未确认送达。
        pub delivered_unconfirmed: i64,
        /// 失败。
        pub failed: i64,
        /// 过期。
        pub expired: i64,
    }

    /// 指定交付创建时间区间内的 target 统计。
    pub async fn status_counts_between<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
        start: NaiveDateTime,
        end: NaiveDateTime,
    ) -> Result<DeliveryTargetCounts, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let row = sqlx::query(
            "SELECT CAST(COUNT(*) AS SIGNED) AS total, \
             COALESCE(CAST(SUM(t.status = 'delivered') AS SIGNED), 0) AS delivered, \
             COALESCE(CAST(SUM(t.status = 'delivered_unconfirmed') AS SIGNED), 0) \
               AS delivered_unconfirmed, \
             COALESCE(CAST(SUM(t.status = 'failed') AS SIGNED), 0) AS failed, \
             COALESCE(CAST(SUM(t.status = 'expired') AS SIGNED), 0) AS expired \
             FROM delivery_leg_targets t JOIN deliveries d ON d.id = t.delivery_id \
             WHERE d.created_at >= ? AND d.created_at < ? \
             AND (? IS NULL OR d.owner_user_id = ?)",
        )
        .bind(start)
        .bind(end)
        .bind(owner_user_id)
        .bind(owner_user_id)
        .fetch_one(executor)
        .await?;
        Ok(DeliveryTargetCounts {
            total: row.try_get("total")?,
            delivered: row.try_get("delivered")?,
            delivered_unconfirmed: row.try_get("delivered_unconfirmed")?,
            failed: row.try_get("failed")?,
            expired: row.try_get("expired")?,
        })
    }

    /// target 及其 pending 窗口，用于详情时间线。
    pub async fn list_detail_for_delivery<'e, E>(
        executor: E,
        delivery_id: i64,
    ) -> Result<
        Vec<(
            DeliveryLegTarget,
            String,
            Option<String>,
            Option<NaiveDateTime>,
        )>,
        sqlx::Error,
    >
    where
        E: Executor<'e, Database = MySql>,
    {
        let rows = sqlx::query(
            "SELECT t.id, t.delivery_id, t.delivery_leg_id, t.channel_target_id, t.recipient_id, \
             t.recipient_binding_id, t.target_kind, t.platform_target, t.target_hash, \
             t.target_label, t.status, t.attempts, t.error_code, t.error_message, \
             t.cancel_reason, t.duration_ms, t.provider_request_id, t.sent_at, t.completed_at, \
             t.created_at, t.updated_at, l.provider, r.name AS recipient_name, \
             p.expires_at AS pending_expires_at FROM delivery_leg_targets t \
             JOIN delivery_legs l ON l.id = t.delivery_leg_id \
             LEFT JOIN recipients r ON r.id = t.recipient_id \
             LEFT JOIN wechat_pending_outbox p \
               ON p.delivery_leg_target_id = t.id \
              AND t.status = 'pending' \
              AND p.status IN ('pending', 'replaying') \
             WHERE t.delivery_id = ? ORDER BY t.delivery_leg_id, t.id",
        )
        .bind(delivery_id)
        .fetch_all(executor)
        .await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            result.push((
                DeliveryLegTarget::from_row(&row)?,
                row.try_get("provider")?,
                row.try_get("recipient_name")?,
                row.try_get("pending_expires_at")?,
            ));
        }
        Ok(result)
    }
}

/// 提醒与恢复确认。
pub mod delivery_notices {
    use super::*;

    /// 新提醒的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewNotice<'a> {
        /// 所属用户。
        pub owner_user_id: i64,
        /// 逻辑接收人。
        pub recipient_id: Option<i64>,
        /// 相关 delivery。
        pub delivery_id: Option<i64>,
        /// 相关通道。
        pub channel_id: Option<i64>,
        /// 相关绑定。
        pub recipient_binding_id: Option<i64>,
        /// 提醒类型。
        pub notice_type: &'a str,
        /// 去重键。
        pub dedupe_key: &'a str,
        /// token 版本哈希。
        pub token_hash: Option<&'a str>,
        /// 初始状态。
        pub status: &'a str,
        /// 标题。
        pub title: &'a str,
        /// 正文。
        pub body: &'a str,
        /// 当前时间。
        pub now: NaiveDateTime,
    }

    /// 以去重键领取一条提醒；已存在时返回 `None`。
    pub async fn claim<'e, E>(
        executor: E,
        notice: &NewNotice<'_>,
    ) -> Result<Option<i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO delivery_notices \
             (owner_user_id, recipient_id, delivery_id, channel_id, recipient_binding_id, \
              notice_type, dedupe_key, token_hash, status, title, body, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(notice.owner_user_id)
        .bind(notice.recipient_id)
        .bind(notice.delivery_id)
        .bind(notice.channel_id)
        .bind(notice.recipient_binding_id)
        .bind(notice.notice_type)
        .bind(notice.dedupe_key)
        .bind(notice.token_hash)
        .bind(notice.status)
        .bind(notice.title)
        .bind(notice.body)
        .bind(notice.now)
        .bind(notice.now)
        .execute(executor)
        .await;
        match result {
            Ok(result) => Ok(Some(result.last_insert_id() as i64)),
            Err(sqlx::Error::Database(error)) if error.is_unique_violation() => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// 标记提醒已发送。
    pub async fn mark_sent<'e, E>(
        executor: E,
        id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_notices SET status = 'sent', sent_at = ?, error_message = NULL, \
             lease_until = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 标记提醒发送失败。
    pub async fn mark_failed<'e, E>(
        executor: E,
        id: i64,
        error_message: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_notices SET status = 'failed', error_message = ?, \
             lease_until = NULL, updated_at = ? \
             WHERE id = ?",
        )
        .bind(error_message)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 以租约领取提醒；已有记录仅在 pending 或租约过期时可重新领取。
    pub async fn claim_with_lease(
        pool: &sqlx::MySqlPool,
        notice: &NewNotice<'_>,
        lease_until: NaiveDateTime,
    ) -> Result<Option<i64>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT INTO delivery_notices \
             (owner_user_id, recipient_id, delivery_id, channel_id, recipient_binding_id, \
              notice_type, dedupe_key, token_hash, status, lease_until, attempts, title, body, \
              created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'pending', NULL, 0, ?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(id)",
        )
        .bind(notice.owner_user_id)
        .bind(notice.recipient_id)
        .bind(notice.delivery_id)
        .bind(notice.channel_id)
        .bind(notice.recipient_binding_id)
        .bind(notice.notice_type)
        .bind(notice.dedupe_key)
        .bind(notice.token_hash)
        .bind(notice.title)
        .bind(notice.body)
        .bind(notice.now)
        .bind(notice.now)
        .execute(&mut *tx)
        .await?;
        let claimed = sqlx::query(
            "UPDATE delivery_notices SET status = 'claimed', lease_until = ?, \
             attempts = attempts + 1, owner_user_id = ?, recipient_id = ?, delivery_id = ?, \
             channel_id = ?, recipient_binding_id = ?, notice_type = ?, token_hash = ?, \
             title = ?, body = ?, error_message = NULL, updated_at = ? \
             WHERE dedupe_key = ? \
             AND (status = 'pending' \
               OR (status = 'claimed' AND (lease_until IS NULL OR lease_until <= ?)))",
        )
        .bind(lease_until)
        .bind(notice.owner_user_id)
        .bind(notice.recipient_id)
        .bind(notice.delivery_id)
        .bind(notice.channel_id)
        .bind(notice.recipient_binding_id)
        .bind(notice.notice_type)
        .bind(notice.token_hash)
        .bind(notice.title)
        .bind(notice.body)
        .bind(notice.now)
        .bind(notice.dedupe_key)
        .bind(notice.now)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() != 1 {
            tx.commit().await?;
            return Ok(None);
        }
        let id =
            sqlx::query_scalar("SELECT id FROM delivery_notices WHERE dedupe_key = ? FOR UPDATE")
                .bind(notice.dedupe_key)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(Some(id))
    }

    /// 可重试发送未完成时释放领取，允许下一次原子领取。
    pub async fn release_claim<'e, E>(
        executor: E,
        id: i64,
        error_message: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_notices SET status = 'pending', lease_until = NULL, \
             error_message = ?, updated_at = ? WHERE id = ? AND status = 'claimed'",
        )
        .bind(error_message)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 按去重键查询。
    pub async fn find_by_dedupe_key<'e, E>(
        executor: E,
        dedupe_key: &str,
    ) -> Result<Option<DeliveryNotice>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryNotice>(
            "SELECT id, owner_user_id, recipient_id, delivery_id, channel_id, \
             recipient_binding_id, notice_type, dedupe_key, token_hash, status, lease_until, \
             attempts, title, body, \
             error_message, sent_at, created_at, updated_at FROM delivery_notices \
             WHERE dedupe_key = ?",
        )
        .bind(dedupe_key)
        .fetch_optional(executor)
        .await
    }

    /// 最近提醒；`owner_user_id` 为 `None` 时返回全站。
    pub async fn list_recent_for_owner<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<DeliveryNotice>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, DeliveryNotice>(
            "SELECT id, owner_user_id, recipient_id, delivery_id, channel_id, \
             recipient_binding_id, notice_type, dedupe_key, token_hash, status, lease_until, \
             attempts, title, body, \
             error_message, sent_at, created_at, updated_at FROM delivery_notices \
             WHERE (? IS NULL OR owner_user_id = ?) ORDER BY id DESC LIMIT ?",
        )
        .bind(owner_user_id)
        .bind(owner_user_id)
        .bind(limit)
        .fetch_all(executor)
        .await
    }
}

/// 微信提醒所需的投递上下文。
pub mod wechat_notices {
    use super::*;

    /// 读取某个 target 对应的逻辑接收人、微信绑定与当前 provider。
    pub async fn find_reminder_context<'e, E>(
        executor: E,
        delivery_leg_target_id: i64,
    ) -> Result<Option<WechatReminderContext>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, WechatReminderContext>(
            "SELECT d.owner_user_id, t.delivery_id, d.channel_id, t.recipient_id, \
             CASE WHEN l.provider = 'wechat_ilink' THEN t.recipient_binding_id \
                  ELSE wb.id END AS recipient_binding_id, \
             l.provider AS target_provider \
             FROM delivery_leg_targets t \
             JOIN delivery_legs l ON l.id = t.delivery_leg_id \
             JOIN deliveries d ON d.id = t.delivery_id \
             LEFT JOIN channel_destinations cd \
               ON cd.channel_id = d.channel_id AND cd.provider = 'wechat_ilink' \
             LEFT JOIN recipient_bindings wb \
               ON wb.recipient_id = t.recipient_id \
              AND wb.delivery_account_id = cd.delivery_account_id \
              AND wb.provider = 'wechat_ilink' \
             WHERE t.id = ? AND t.target_kind = 'recipient' AND t.recipient_id IS NOT NULL \
               AND ((l.provider = 'wechat_ilink' AND t.recipient_binding_id IS NOT NULL) \
                 OR (l.provider = 'qq' AND wb.id IS NOT NULL))",
        )
        .bind(delivery_leg_target_id)
        .fetch_optional(executor)
        .await
    }
}

/// 微信 context_token 待补发队列。
pub mod wechat_pending {
    use super::*;

    /// 新待补发记录的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewPending<'a> {
        /// 所属 delivery。
        pub delivery_id: i64,
        /// 所属 leg。
        pub delivery_leg_id: i64,
        /// 所属 target。
        pub delivery_leg_target_id: i64,
        /// 通道。
        pub channel_id: Option<i64>,
        /// 逻辑接收人。
        pub recipient_id: Option<i64>,
        /// 微信绑定。
        pub recipient_binding_id: Option<i64>,
        /// Fernet 密文正文。
        pub content: &'a str,
        /// 原始消息时间。
        pub original_created_at: NaiveDateTime,
        /// 待补发窗口截止时间。
        pub expires_at: NaiveDateTime,
        /// 当前时间。
        pub now: NaiveDateTime,
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<WechatPendingOutbox>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, WechatPendingOutbox>(
            "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
             recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
             status, cancel_reason, completed_at, created_at, updated_at \
             FROM wechat_pending_outbox WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按 target 查询唯一待补发记录。
    pub async fn find_by_target<'e, E>(
        executor: E,
        delivery_leg_target_id: i64,
    ) -> Result<Option<WechatPendingOutbox>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, WechatPendingOutbox>(
            "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
             recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
             status, cancel_reason, completed_at, created_at, updated_at \
             FROM wechat_pending_outbox WHERE delivery_leg_target_id = ?",
        )
        .bind(delivery_leg_target_id)
        .fetch_optional(executor)
        .await
    }

    /// 某个绑定是否仍有活跃待补发。
    pub async fn has_active_for_binding<'e, E>(
        executor: E,
        recipient_binding_id: i64,
        now: NaiveDateTime,
    ) -> Result<bool, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let count: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM wechat_pending_outbox \
             WHERE recipient_binding_id = ? AND status IN ('pending', 'replaying') \
               AND expires_at > ?",
        )
        .bind(recipient_binding_id)
        .bind(now)
        .fetch_one(executor)
        .await?;
        Ok(count > 0)
    }

    /// 查询暂存待补发所需的 target、delivery 与通道快照。
    pub async fn find_stage_context<'e, E>(
        executor: E,
        delivery_leg_target_id: i64,
    ) -> Result<Option<WechatPendingStageContext>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, WechatPendingStageContext>(
            "SELECT t.delivery_id, t.delivery_leg_id, d.channel_id, t.recipient_id, \
             t.recipient_binding_id, d.created_at AS original_created_at, \
             COALESCE(c.wechat_pending_ttl_seconds, 3600) AS pending_ttl_seconds \
             FROM delivery_leg_targets t \
             JOIN delivery_legs l ON l.id = t.delivery_leg_id \
             JOIN deliveries d ON d.id = t.delivery_id \
             LEFT JOIN channels c ON c.id = d.channel_id \
             WHERE t.id = ? AND t.target_kind = 'recipient' \
               AND t.recipient_id IS NOT NULL AND t.recipient_binding_id IS NOT NULL \
               AND l.provider = 'wechat_ilink'",
        )
        .bind(delivery_leg_target_id)
        .fetch_optional(executor)
        .await
    }

    /// 同一逻辑接收人是否已由其他 provider 送达。
    pub async fn other_provider_delivered<'e, E>(
        executor: E,
        delivery_id: i64,
        recipient_id: i64,
    ) -> Result<bool, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let count: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM delivery_leg_targets t \
             JOIN delivery_legs l ON l.id = t.delivery_leg_id \
             WHERE t.delivery_id = ? AND t.recipient_id = ? \
               AND l.provider <> 'wechat_ilink' \
               AND t.status IN ('delivered', 'delivered_unconfirmed')",
        )
        .bind(delivery_id)
        .bind(recipient_id)
        .fetch_one(executor)
        .await?;
        Ok(count > 0)
    }

    /// 插入待补发记录；同一 target 重试时保留已有状态。
    pub async fn insert<'e, E>(executor: E, pending: &NewPending<'_>) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO wechat_pending_outbox \
             (delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, recipient_id, \
              recipient_binding_id, content, original_created_at, expires_at, status, \
              created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?) \
             ON DUPLICATE KEY UPDATE id = LAST_INSERT_ID(id)",
        )
        .bind(pending.delivery_id)
        .bind(pending.delivery_leg_id)
        .bind(pending.delivery_leg_target_id)
        .bind(pending.channel_id)
        .bind(pending.recipient_id)
        .bind(pending.recipient_binding_id)
        .bind(pending.content)
        .bind(pending.original_created_at)
        .bind(pending.expires_at)
        .bind(pending.now)
        .bind(pending.now)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id())
    }

    /// 某个绑定的活跃待补发，按原始时间从旧到新。
    pub async fn list_pending_for_binding<'e, E>(
        executor: E,
        recipient_binding_id: i64,
        now: NaiveDateTime,
    ) -> Result<Vec<WechatPendingOutbox>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, WechatPendingOutbox>(
            "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
             recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
             status, cancel_reason, completed_at, created_at, updated_at \
             FROM wechat_pending_outbox \
             WHERE recipient_binding_id = ? AND status = 'pending' AND expires_at > ? \
             ORDER BY original_created_at, id",
        )
        .bind(recipient_binding_id)
        .bind(now)
        .fetch_all(executor)
        .await
    }

    /// 其他 provider 已送达时取消该 delivery/接收人的待补发。
    pub async fn cancel_superseded_for_delivery_recipient<'e, E>(
        executor: E,
        delivery_id: i64,
        recipient_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox p \
             JOIN delivery_leg_targets t \
               ON t.delivery_id = p.delivery_id AND t.recipient_id = p.recipient_id \
             JOIN delivery_legs l ON l.id = t.delivery_leg_id \
             SET p.status = 'cancelled', p.cancel_reason = 'superseded_by_provider', \
                 p.completed_at = ?, p.updated_at = ? \
             WHERE p.delivery_id = ? AND p.recipient_id = ? \
               AND p.status IN ('pending', 'replaying') \
               AND l.provider <> 'wechat_ilink' \
               AND t.status IN ('delivered', 'delivered_unconfirmed')",
        )
        .bind(now)
        .bind(now)
        .bind(delivery_id)
        .bind(recipient_id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 恢复补发前再次取消已由其他 provider 送达的待补发。
    pub async fn cancel_superseded_for_binding<'e, E>(
        executor: E,
        recipient_binding_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox p \
             JOIN delivery_leg_targets t \
               ON t.delivery_id = p.delivery_id AND t.recipient_id = p.recipient_id \
             JOIN delivery_legs l ON l.id = t.delivery_leg_id \
             SET p.status = 'cancelled', p.cancel_reason = 'superseded_by_provider', \
                 p.completed_at = ?, p.updated_at = ? \
             WHERE p.recipient_binding_id = ? \
               AND p.status IN ('pending', 'replaying') \
               AND p.recipient_id IS NOT NULL \
               AND l.provider <> 'wechat_ilink' \
               AND t.status IN ('delivered', 'delivered_unconfirmed')",
        )
        .bind(now)
        .bind(now)
        .bind(recipient_binding_id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 取消同一 delivery 中已被其他 provider 接管的待补发。
    pub async fn cancel_superseded_for_delivery<'e, E>(
        executor: E,
        delivery_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox p \
             JOIN delivery_leg_targets t ON t.id = p.delivery_leg_target_id \
             SET p.status = 'cancelled', p.cancel_reason = 'superseded_by_provider', \
                 p.completed_at = ?, p.updated_at = ? \
             WHERE p.delivery_id = ? AND p.status IN ('pending', 'replaying') \
               AND t.status = 'cancelled' \
               AND t.cancel_reason = 'superseded_by_provider'",
        )
        .bind(now)
        .bind(now)
        .bind(delivery_id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 查找需要因待补发到期而重新汇总的 delivery。
    pub async fn delivery_ids_needing_expire<'e, E>(
        executor: E,
        now: NaiveDateTime,
    ) -> Result<Vec<i64>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_scalar(
            "SELECT DISTINCT p.delivery_id FROM wechat_pending_outbox p \
             JOIN delivery_leg_targets t ON t.id = p.delivery_leg_target_id \
             WHERE t.status = 'pending' AND t.error_code = '-2' \
               AND (p.status = 'expired' \
                 OR (p.status = 'pending' AND p.expires_at <= ?))",
        )
        .bind(now)
        .fetch_all(executor)
        .await
    }

    /// 把已到期的待补发对应微信 target 标记为过期。
    pub async fn expire_due_targets<'e, E>(
        executor: E,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE delivery_leg_targets t \
             JOIN wechat_pending_outbox p ON p.delivery_leg_target_id = t.id \
             SET t.status = 'expired', t.error_code = 'expired', \
                 t.error_message = '待补发窗口已结束', t.completed_at = ?, t.updated_at = ? \
             WHERE t.status = 'pending' AND t.error_code = '-2' \
               AND (p.status = 'expired' \
                 OR (p.status = 'pending' AND p.expires_at <= ?))",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 把所有到期待补发标记为过期。
    pub async fn expire_due<'e, E>(executor: E, now: NaiveDateTime) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox SET status = 'expired', completed_at = ?, \
             updated_at = ? WHERE status = 'pending' AND expires_at <= ?",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 只处理某个绑定下已到期的待补发。
    pub async fn expire_due_for_binding<'e, E>(
        executor: E,
        recipient_binding_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox SET status = 'expired', completed_at = ?, \
             updated_at = ? \
             WHERE recipient_binding_id = ? AND status = 'pending' AND expires_at <= ?",
        )
        .bind(now)
        .bind(now)
        .bind(recipient_binding_id)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 回收超过租约仍未完成的领取，避免进程崩溃后永久停在 `replaying`。
    pub async fn release_stale_replaying_for_binding<'e, E>(
        executor: E,
        recipient_binding_id: i64,
        stale_before: NaiveDateTime,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox SET status = 'pending', updated_at = ? \
             WHERE recipient_binding_id = ? AND status = 'replaying' AND updated_at <= ?",
        )
        .bind(now)
        .bind(recipient_binding_id)
        .bind(stale_before)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 锁定并返回下一条待补发；必须在事务中调用。
    pub async fn next_pending_for_binding_for_update<'e, E>(
        executor: E,
        recipient_binding_id: i64,
        now: NaiveDateTime,
    ) -> Result<Option<WechatPendingOutbox>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, WechatPendingOutbox>(
            "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
             recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
             status, cancel_reason, completed_at, created_at, updated_at \
             FROM wechat_pending_outbox \
             WHERE recipient_binding_id = ? AND status = 'pending' AND expires_at > ? \
             ORDER BY original_created_at, id LIMIT 1 FOR UPDATE SKIP LOCKED",
        )
        .bind(recipient_binding_id)
        .bind(now)
        .fetch_optional(executor)
        .await
    }

    /// 把已锁定的待补发领取为 `replaying`。
    pub async fn mark_replaying<'e, E>(
        executor: E,
        id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox SET status = 'replaying', updated_at = ? \
             WHERE id = ? AND status = 'pending' AND expires_at > ?",
        )
        .bind(now)
        .bind(id)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 补发成功后标记送达。
    pub async fn mark_delivered<'e, E>(
        executor: E,
        id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox SET status = 'delivered', completed_at = ?, \
             updated_at = ? WHERE id = ? AND status = 'replaying'",
        )
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 补发暂时失败时释放领取，等待下次恢复。
    pub async fn release_replaying<'e, E>(
        executor: E,
        id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox SET status = 'pending', updated_at = ? \
             WHERE id = ? AND status = 'replaying'",
        )
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 取消一条待补发；`pending` 与已经领取的 `replaying` 都可取消。
    pub async fn cancel<'e, E>(
        executor: E,
        id: i64,
        reason: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE wechat_pending_outbox SET status = 'cancelled', cancel_reason = ?, \
             completed_at = ?, updated_at = ? \
             WHERE id = ? AND status IN ('pending', 'replaying')",
        )
        .bind(reason)
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }
}

/// QQ/微信一次性绑定会话。
pub mod recipient_bind_sessions {
    use super::*;

    /// 新绑定会话。
    #[derive(Debug, Clone)]
    pub struct NewRecipientBindSession<'a> {
        /// 绑定码哈希。
        pub code_hash: &'a str,
        /// 发起人。
        pub created_by: i64,
        /// 接收人。
        pub recipient_id: i64,
        /// 投递账号。
        pub delivery_account_id: i64,
        /// provider。
        pub provider: &'a str,
        /// 创建时间。
        pub created_at: NaiveDateTime,
        /// 更新时间。
        pub updated_at: NaiveDateTime,
        /// 过期时间。
        pub expires_at: NaiveDateTime,
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<RecipientBindSession>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, RecipientBindSession>(
            "SELECT id, code_hash, created_by, recipient_id, delivery_account_id, provider, \
             status, attempts, binding_id, created_at, updated_at, expires_at, completed_at \
             FROM recipient_bind_sessions WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 在事务中按主键锁定会话。
    pub async fn find_by_id_for_update<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<RecipientBindSession>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, RecipientBindSession>(
            "SELECT id, code_hash, created_by, recipient_id, delivery_account_id, provider, \
             status, attempts, binding_id, created_at, updated_at, expires_at, completed_at \
             FROM recipient_bind_sessions WHERE id = ? FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 按绑定码哈希查询。
    pub async fn find_by_code_hash<'e, E>(
        executor: E,
        code_hash: &str,
    ) -> Result<Option<RecipientBindSession>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, RecipientBindSession>(
            "SELECT id, code_hash, created_by, recipient_id, delivery_account_id, provider, \
             status, attempts, binding_id, created_at, updated_at, expires_at, completed_at \
             FROM recipient_bind_sessions WHERE code_hash = ?",
        )
        .bind(code_hash)
        .fetch_optional(executor)
        .await
    }

    /// 在事务中按绑定码哈希锁定会话。
    pub async fn find_by_code_hash_for_update<'e, E>(
        executor: E,
        code_hash: &str,
    ) -> Result<Option<RecipientBindSession>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, RecipientBindSession>(
            "SELECT id, code_hash, created_by, recipient_id, delivery_account_id, provider, \
             status, attempts, binding_id, created_at, updated_at, expires_at, completed_at \
             FROM recipient_bind_sessions WHERE code_hash = ? FOR UPDATE",
        )
        .bind(code_hash)
        .fetch_optional(executor)
        .await
    }

    /// 插入绑定会话并返回主键。
    pub async fn insert<'e, E>(
        executor: E,
        session: &NewRecipientBindSession<'_>,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO recipient_bind_sessions \
             (code_hash, created_by, recipient_id, delivery_account_id, provider, \
              created_at, updated_at, expires_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(session.code_hash)
        .bind(session.created_by)
        .bind(session.recipient_id)
        .bind(session.delivery_account_id)
        .bind(session.provider)
        .bind(session.created_at)
        .bind(session.updated_at)
        .bind(session.expires_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 同一账号/provider 下尚未使用的会话数。
    pub async fn unused_count<'e, E>(
        executor: E,
        delivery_account_id: i64,
        provider: &str,
        now: NaiveDateTime,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let count: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM recipient_bind_sessions \
             WHERE delivery_account_id = ? AND provider = ? \
             AND status = 'pending' AND expires_at > ?",
        )
        .bind(delivery_account_id)
        .bind(provider)
        .bind(now)
        .fetch_one(executor)
        .await?;
        Ok(count)
    }

    /// 把指定会话标记为过期。
    pub async fn expire_pending<'e, E>(
        executor: E,
        id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bind_sessions SET status = 'expired', completed_at = ?, \
             updated_at = ? WHERE id = ? AND status = 'pending' AND expires_at <= ?",
        )
        .bind(now)
        .bind(now)
        .bind(id)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 条件消费绑定码；成功返回受影响行数。
    pub async fn mark_bound<'e, E>(
        executor: E,
        id: i64,
        binding_id: i64,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bind_sessions SET status = 'bound', binding_id = ?, \
             updated_at = ?, completed_at = ? WHERE id = ? AND status = 'pending' \
             AND expires_at > ?",
        )
        .bind(binding_id)
        .bind(now)
        .bind(now)
        .bind(id)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 标记冲突或阻断。
    pub async fn set_status<'e, E>(
        executor: E,
        id: i64,
        status: &str,
        binding_id: Option<i64>,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bind_sessions SET status = ?, binding_id = ?, updated_at = ?, \
             completed_at = ? WHERE id = ? AND status = 'pending'",
        )
        .bind(status)
        .bind(binding_id)
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 解绑时取消仍在等待的绑定会话。
    pub async fn cancel_for_recipient_account_provider<'e, E>(
        executor: E,
        recipient_id: i64,
        delivery_account_id: i64,
        provider: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bind_sessions SET status = 'cancelled', updated_at = ?, \
             completed_at = ? WHERE recipient_id = ? AND delivery_account_id = ? \
             AND provider = ? AND status = 'pending'",
        )
        .bind(now)
        .bind(now)
        .bind(recipient_id)
        .bind(delivery_account_id)
        .bind(provider)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 原子累计一次失败；达到上限时立即失效。
    pub async fn record_failure<'e, E>(
        executor: E,
        id: i64,
        now: NaiveDateTime,
        max_failures: i32,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE recipient_bind_sessions SET \
             status = CASE WHEN attempts + 1 >= ? THEN 'invalidated' ELSE status END, \
             completed_at = CASE WHEN attempts + 1 >= ? THEN ? ELSE completed_at END, \
             attempts = attempts + 1, \
             updated_at = ? WHERE id = ? AND status = 'pending'",
        )
        .bind(max_failures)
        .bind(max_failures)
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }
}

/// 微信 iLink 二维码登录会话。
pub mod wechat_login_sessions {
    use super::*;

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
}

/// 站内告警与邮件去重。
pub mod system_alerts {
    use super::*;

    /// 新建 firing 告警。
    #[derive(Debug, Clone)]
    pub struct NewSystemAlert<'a> {
        /// `P0` / `P1` / `P2`。
        pub severity: &'a str,
        /// 告警类型。
        pub alert_type: &'a str,
        /// 去重键。
        pub dedupe_key: &'a str,
        /// 标题。
        pub title: &'a str,
        /// 正文。
        pub body: &'a str,
        /// 结构化上下文。
        pub detail: Option<&'a Value>,
    }

    /// 写入或刷新 firing 告警；已恢复后再次触发时开启新一次事件。
    pub async fn upsert_firing<'e, E>(
        executor: E,
        alert: &NewSystemAlert<'_>,
        now: NaiveDateTime,
    ) -> Result<(), sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query(
            "INSERT INTO system_alerts \
             (severity, alert_type, dedupe_key, status, title, body, detail, first_seen_at, \
              last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'firing', ?, ?, ?, ?, ?, ?, ?) \
             ON DUPLICATE KEY UPDATE \
               first_seen_at = IF(status = 'resolved', VALUES(first_seen_at), first_seen_at), \
               status = 'firing', severity = VALUES(severity), \
               alert_type = VALUES(alert_type), title = VALUES(title), body = VALUES(body), \
               detail = VALUES(detail), last_seen_at = VALUES(last_seen_at), \
               resolved_at = NULL, updated_at = VALUES(updated_at)",
        )
        .bind(alert.severity)
        .bind(alert.alert_type)
        .bind(alert.dedupe_key)
        .bind(alert.title)
        .bind(alert.body)
        .bind(alert.detail)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(())
    }

    /// 解除一条 firing 告警；不存在或已解除时返回 0。
    pub async fn resolve<'e, E>(
        executor: E,
        dedupe_key: &str,
        now: NaiveDateTime,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE system_alerts SET status = 'resolved', resolved_at = ?, updated_at = ? \
             WHERE dedupe_key = ? AND status = 'firing'",
        )
        .bind(now)
        .bind(now)
        .bind(dedupe_key)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
    }

    /// 按去重键查询。
    pub async fn find_by_dedupe_key<'e, E>(
        executor: E,
        dedupe_key: &str,
    ) -> Result<Option<SystemAlert>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, SystemAlert>(
            "SELECT id, severity, alert_type, dedupe_key, status, title, body, detail, \
             first_seen_at, last_seen_at, resolved_at, last_notified_at, created_at, updated_at \
             FROM system_alerts WHERE dedupe_key = ?",
        )
        .bind(dedupe_key)
        .fetch_optional(executor)
        .await
    }

    /// 最近告警。
    pub async fn list_recent<'e, E>(
        executor: E,
        limit: i64,
    ) -> Result<Vec<SystemAlert>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, SystemAlert>(
            "SELECT id, severity, alert_type, dedupe_key, status, title, body, detail, \
             first_seen_at, last_seen_at, resolved_at, last_notified_at, created_at, updated_at \
             FROM system_alerts ORDER BY id DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(executor)
        .await
    }

    /// 锁定一条告警，供状态转换串行化。
    pub async fn find_by_dedupe_key_for_update<'e, E>(
        executor: E,
        dedupe_key: &str,
    ) -> Result<Option<SystemAlert>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, SystemAlert>(
            "SELECT id, severity, alert_type, dedupe_key, status, title, body, detail, \
             first_seen_at, last_seen_at, resolved_at, last_notified_at, created_at, updated_at \
             FROM system_alerts WHERE dedupe_key = ? FOR UPDATE",
        )
        .bind(dedupe_key)
        .fetch_optional(executor)
        .await
    }

    /// 插入新的 firing 告警。
    pub async fn insert_firing<'e, E>(
        executor: E,
        alert: &NewSystemAlert<'_>,
        now: NaiveDateTime,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO system_alerts \
             (severity, alert_type, dedupe_key, status, title, body, detail, first_seen_at, \
              last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'firing', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(alert.severity)
        .bind(alert.alert_type)
        .bind(alert.dedupe_key)
        .bind(alert.title)
        .bind(alert.body)
        .bind(alert.detail)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 刷新仍在 firing 的告警，不改变首次发生时间与通知时间。
    pub async fn touch_firing<'e, E>(
        executor: E,
        id: i64,
        title: &str,
        body: &str,
        detail: Option<&Value>,
        now: NaiveDateTime,
    ) -> Result<(), sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query(
            "UPDATE system_alerts \
             SET status = 'firing', title = ?, body = ?, detail = ?, last_seen_at = ?, \
                 resolved_at = NULL, updated_at = ? \
             WHERE id = ?",
        )
        .bind(title)
        .bind(body)
        .bind(detail)
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(())
    }

    /// 已恢复的同一告警再次触发时开启新一次事件。
    pub async fn reopen_firing<'e, E>(
        executor: E,
        id: i64,
        title: &str,
        body: &str,
        detail: Option<&Value>,
        now: NaiveDateTime,
    ) -> Result<(), sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query(
            "UPDATE system_alerts \
             SET status = 'firing', title = ?, body = ?, detail = ?, first_seen_at = ?, \
                 last_seen_at = ?, resolved_at = NULL, last_notified_at = NULL, updated_at = ? \
             WHERE id = ?",
        )
        .bind(title)
        .bind(body)
        .bind(detail)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(())
    }

    /// 标记告警恢复。
    pub async fn mark_resolved<'e, E>(
        executor: E,
        id: i64,
        resolved_at: NaiveDateTime,
    ) -> Result<(), sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query(
            "UPDATE system_alerts \
             SET status = 'resolved', resolved_at = ?, updated_at = ? \
             WHERE id = ? AND status = 'firing'",
        )
        .bind(resolved_at)
        .bind(resolved_at)
        .bind(id)
        .execute(executor)
        .await?;
        Ok(())
    }

    /// 记录一次邮件通知尝试，供 P1 冷却与 P0 去重。
    pub async fn mark_notified<'e, E>(
        executor: E,
        id: i64,
        notified_at: NaiveDateTime,
    ) -> Result<(), sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query("UPDATE system_alerts SET last_notified_at = ? WHERE id = ?")
            .bind(notified_at)
            .bind(id)
            .execute(executor)
            .await?;
        Ok(())
    }

    /// 当前仍在 firing 的告警，供指标恢复时自动解除。
    pub async fn list_firing<'e, E>(executor: E) -> Result<Vec<SystemAlert>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, SystemAlert>(
            "SELECT id, severity, alert_type, dedupe_key, status, title, body, detail, \
             first_seen_at, last_seen_at, resolved_at, last_notified_at, created_at, updated_at \
             FROM system_alerts WHERE status = 'firing' ORDER BY id",
        )
        .fetch_all(executor)
        .await
    }
}

/// 推送日志。
pub mod push_logs {
    use super::*;

    /// 一条推送日志的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewPushLog<'a> {
        /// 归属用户。
        pub owner_user_id: i64,
        /// 通道。
        pub channel_id: Option<i64>,
        /// 机器人。
        pub bot_profile_id: Option<i64>,
        /// 钩子类型。
        pub hook_type: &'a str,
        /// 推送来源（用户自填）。
        pub push_source: &'a str,
        /// 钩子原始消息类型。
        pub source_msgtype: &'a str,
        /// 推送目标。
        pub target: &'a str,
        /// QQ 消息类型。
        pub qq_msg_type: Option<i32>,
        /// 内容预览。
        pub content_preview: &'a str,
        /// 内容长度。
        pub content_len: i32,
        /// 推送状态。
        pub status: &'a str,
        /// 错误码。
        pub error_code: Option<&'a str>,
        /// 错误信息。
        pub error_message: Option<&'a str>,
        /// 耗时（毫秒）。
        pub duration_ms: f64,
        /// 请求 ID。
        pub request_id: &'a str,
        /// 创建时间。
        pub created_at: NaiveDateTime,
    }

    /// 查询过滤条件；所有字段均为可选。
    #[derive(Debug, Clone, Default)]
    pub struct PushLogFilter<'a> {
        /// 归属用户；`None` 表示不限（超管视角）。
        pub owner_user_id: Option<i64>,
        /// 钩子类型精确匹配。
        pub hook_type: Option<&'a str>,
        /// 状态精确匹配。
        pub status: Option<&'a str>,
        /// 内容关键词。
        pub keyword: Option<&'a str>,
    }

    /// 插入推送日志，返回自增主键。
    pub async fn insert<'e, E>(executor: E, log: &NewPushLog<'_>) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO push_logs (owner_user_id, channel_id, bot_profile_id, hook_type, \
             push_source, source_msgtype, target, qq_msg_type, content_preview, content_len, \
             status, error_code, error_message, duration_ms, request_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(log.owner_user_id)
        .bind(log.channel_id)
        .bind(log.bot_profile_id)
        .bind(log.hook_type)
        .bind(log.push_source)
        .bind(log.source_msgtype)
        .bind(log.target)
        .bind(log.qq_msg_type)
        .bind(log.content_preview)
        .bind(log.content_len)
        .bind(log.status)
        .bind(log.error_code)
        .bind(log.error_message)
        .bind(log.duration_ms)
        .bind(log.request_id)
        .bind(log.created_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 插入推送日志并同时写入 delivery/leg/target/account 关联。
    ///
    /// 旧调用方继续使用 [`insert`]；新投递链路使用本函数，历史日志关联为空。
    pub async fn insert_with_delivery_links<'e, E>(
        executor: E,
        log: &NewPushLog<'_>,
        links: &PushLogDeliveryLinksUpdate,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO push_logs (owner_user_id, channel_id, bot_profile_id, \
             delivery_id, delivery_leg_id, delivery_leg_target_id, delivery_account_id, \
             hook_type, push_source, source_msgtype, target, qq_msg_type, content_preview, \
             content_len, status, error_code, error_message, duration_ms, request_id, \
             created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(log.owner_user_id)
        .bind(log.channel_id)
        .bind(log.bot_profile_id)
        .bind(links.delivery_id)
        .bind(links.delivery_leg_id)
        .bind(links.delivery_leg_target_id)
        .bind(links.delivery_account_id)
        .bind(log.hook_type)
        .bind(log.push_source)
        .bind(log.source_msgtype)
        .bind(log.target)
        .bind(log.qq_msg_type)
        .bind(log.content_preview)
        .bind(log.content_len)
        .bind(log.status)
        .bind(log.error_code)
        .bind(log.error_message)
        .bind(log.duration_ms)
        .bind(log.request_id)
        .bind(log.created_at)
        .execute(executor)
        .await?;
        Ok(result.last_insert_id() as i64)
    }

    /// 读取一条日志的新投递关联。
    pub async fn find_delivery_links<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<Option<PushLogDeliveryLinks>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, PushLogDeliveryLinks>(
            "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, \
             delivery_account_id FROM push_logs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 追加过滤条件（固定 SQL 片段 + 绑定参数）。
    fn push_filters(qb: &mut QueryBuilder<MySql>, filter: &PushLogFilter<'_>) {
        qb.push(" WHERE 1 = 1");
        if let Some(owner_user_id) = filter.owner_user_id {
            qb.push(" AND p.owner_user_id = ").push_bind(owner_user_id);
        }
        if let Some(hook_type) = filter.hook_type {
            qb.push(" AND p.hook_type = ").push_bind(hook_type);
        }
        if let Some(status) = filter.status {
            qb.push(" AND p.status = ").push_bind(status);
        }
        if let Some(keyword) = filter.keyword {
            qb.push(" AND p.content_preview LIKE ")
                .push_bind(like_contains(keyword));
        }
    }

    /// 统计满足条件的日志数。
    pub async fn count<'e, E>(executor: E, filter: &PushLogFilter<'_>) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new("SELECT CAST(COUNT(*) AS SIGNED) FROM push_logs p");
        push_filters(&mut qb, filter);
        qb.build_query_scalar::<i64>().fetch_one(executor).await
    }

    /// 分页查询日志与归属用户邮箱（按 id 倒序）。
    pub async fn list<'e, E>(
        executor: E,
        filter: &PushLogFilter<'_>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<(PushLog, String)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT p.id, p.owner_user_id, p.channel_id, p.bot_profile_id, p.delivery_id, \
             p.delivery_leg_id, p.delivery_leg_target_id, p.delivery_account_id, p.hook_type, \
             p.push_source, \
             p.source_msgtype, p.target, p.qq_msg_type, p.content_preview, p.content_len, \
             p.status, p.error_code, p.error_message, p.duration_ms, p.request_id, p.created_at, \
             u.email FROM push_logs p JOIN users u ON u.id = p.owner_user_id",
        );
        push_filters(&mut qb, filter);
        qb.push(" ORDER BY p.id DESC LIMIT ")
            .push_bind(limit)
            .push(" OFFSET ")
            .push_bind(offset);
        let rows = qb.build().fetch_all(executor).await?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let log = PushLog::from_row(&row)?;
            let email: String = row.try_get("email")?;
            result.push((log, email));
        }
        Ok(result)
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<PushLog>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, PushLog>(
            "SELECT id, owner_user_id, channel_id, bot_profile_id, delivery_id, delivery_leg_id, \
             delivery_leg_target_id, delivery_account_id, hook_type, push_source, \
             source_msgtype, target, qq_msg_type, content_preview, content_len, status, \
             error_code, error_message, duration_ms, request_id, created_at \
             FROM push_logs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
    }

    /// 统计时间区间内的日志数；`status` 为 `None` 时不区分状态。
    pub async fn count_between<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
        start: NaiveDateTime,
        end: NaiveDateTime,
        status: Option<&str>,
    ) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM push_logs p WHERE p.created_at >= ",
        );
        qb.push_bind(start)
            .push(" AND p.created_at < ")
            .push_bind(end);
        if let Some(owner_user_id) = owner_user_id {
            qb.push(" AND p.owner_user_id = ").push_bind(owner_user_id);
        }
        if let Some(status) = status {
            qb.push(" AND p.status = ").push_bind(status);
        }
        qb.build_query_scalar::<i64>().fetch_one(executor).await
    }

    /// 按推送来源统计时间区间内的日志数。
    pub async fn push_source_counts_between<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
        start: NaiveDateTime,
        end: NaiveDateTime,
    ) -> Result<Vec<(String, i64)>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT p.push_source, CAST(COUNT(*) AS SIGNED) FROM push_logs p \
             WHERE p.created_at >= ",
        );
        qb.push_bind(start)
            .push(" AND p.created_at < ")
            .push_bind(end);
        if let Some(owner_user_id) = owner_user_id {
            qb.push(" AND p.owner_user_id = ").push_bind(owner_user_id);
        }
        qb.push(" GROUP BY p.push_source ORDER BY COUNT(*) DESC");
        qb.build_query_as::<(String, i64)>()
            .fetch_all(executor)
            .await
    }

    /// 最近的失败日志。
    pub async fn recent_failures<'e, E>(
        executor: E,
        owner_user_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<PushLog>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let mut qb = QueryBuilder::<MySql>::new(
            "SELECT p.id, p.owner_user_id, p.channel_id, p.bot_profile_id, p.delivery_id, \
             p.delivery_leg_id, p.delivery_leg_target_id, p.delivery_account_id, p.hook_type, \
             p.push_source, \
             p.source_msgtype, p.target, p.qq_msg_type, p.content_preview, p.content_len, \
             p.status, p.error_code, p.error_message, p.duration_ms, p.request_id, p.created_at \
             FROM push_logs p WHERE p.status = 'failed'",
        );
        if let Some(owner_user_id) = owner_user_id {
            qb.push(" AND p.owner_user_id = ").push_bind(owner_user_id);
        }
        qb.push(" ORDER BY p.id DESC LIMIT ").push_bind(limit);
        qb.build_query_as::<PushLog>().fetch_all(executor).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_defaults_and_clamps() {
        assert_eq!(normalize_pagination(1, 20), (20, 0));
        assert_eq!(normalize_pagination(3, 50), (50, 100));
        // 非法页码与页大小回落到安全值
        assert_eq!(normalize_pagination(0, 0), (DEFAULT_PAGE_SIZE, 0));
        assert_eq!(normalize_pagination(-5, -1), (DEFAULT_PAGE_SIZE, 0));
        // 超过上限时截断
        assert_eq!(normalize_pagination(2, 10_000), (MAX_PAGE_SIZE, 200));
        // 页码封顶：offset 不再随极端页码无界增长
        assert_eq!(
            normalize_pagination(i64::MAX, MAX_PAGE_SIZE),
            (MAX_PAGE_SIZE, (MAX_PAGE - 1) * MAX_PAGE_SIZE)
        );
        assert_eq!(
            normalize_pagination(MAX_PAGE + 1, DEFAULT_PAGE_SIZE),
            (DEFAULT_PAGE_SIZE, (MAX_PAGE - 1) * DEFAULT_PAGE_SIZE)
        );
    }

    #[test]
    fn like_contains_escapes_wildcards() {
        assert_eq!(like_contains("abc"), "%abc%");
        assert_eq!(like_contains("50%"), "%50\\%%");
        assert_eq!(like_contains("a_b"), "%a\\_b%");
        assert_eq!(like_contains("a\\b"), "%a\\\\b%");
    }

    #[test]
    fn filters_default_to_none() {
        let filter = audit::AuditFilter::default();
        assert!(filter.action.is_none());
        assert!(filter.actor_user_id.is_none());
        assert!(filter.since.is_none());
        let filter = push_logs::PushLogFilter::default();
        assert!(filter.owner_user_id.is_none());
        assert!(filter.keyword.is_none());
    }
}
