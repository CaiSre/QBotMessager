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
    RecipientBinding, SystemAlert, User, WechatIlinkAccount, WechatLoginSession,
    WechatPendingOutbox,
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
        /// 所属机器人。
        pub bot_profile_id: i64,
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
        /// 创建时间。
        pub created_at: NaiveDateTime,
    }

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Channel>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Channel>(
            "SELECT id, bot_profile_id, hook_type, push_source, webhook_token_hash, enabled, extra, created_at \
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
            "SELECT id, bot_profile_id, hook_type, push_source, webhook_token_hash, enabled, extra, created_at \
             FROM channels WHERE webhook_token_hash = ? AND hook_type = ? AND enabled = TRUE",
        )
        .bind(webhook_token_hash)
        .bind(hook_type)
        .fetch_optional(executor)
        .await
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
                    "SELECT c.id AS c_id, c.bot_profile_id AS c_bot_profile_id, \
                     c.hook_type AS c_hook_type, c.push_source AS c_push_source, \
                     c.webhook_token_hash AS c_webhook_token_hash, \
                     c.enabled AS c_enabled, c.extra AS c_extra, c.created_at AS c_created_at, \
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
                    "SELECT c.id AS c_id, c.bot_profile_id AS c_bot_profile_id, \
                     c.hook_type AS c_hook_type, c.push_source AS c_push_source, \
                     c.webhook_token_hash AS c_webhook_token_hash, \
                     c.enabled AS c_enabled, c.extra AS c_extra, c.created_at AS c_created_at, \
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
                bot_profile_id: row.try_get("c_bot_profile_id")?,
                hook_type: row.try_get("c_hook_type")?,
                push_source: row.try_get("c_push_source")?,
                webhook_token_hash: row.try_get("c_webhook_token_hash")?,
                enabled: row.try_get("c_enabled")?,
                extra: row.try_get("c_extra")?,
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
            "INSERT INTO channels (bot_profile_id, hook_type, push_source, webhook_token_hash, \
             enabled, extra, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(channel.bot_profile_id)
        .bind(channel.hook_type)
        .bind(channel.push_source)
        .bind(channel.webhook_token_hash)
        .bind(channel.enabled)
        .bind(channel.extra)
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
}

/// 通用投递账号与 provider 私有配置。
pub mod delivery_accounts {
    use super::*;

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
}

/// QQ 投递账号私有配置。
pub mod qq_accounts {
    use super::*;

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
}

/// 微信 iLink 投递账号私有配置。
pub mod wechat_ilink_accounts {
    use super::*;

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
             poller_state = 'running', last_error_code = NULL, last_error_message = NULL \
             WHERE delivery_account_id = ?",
        )
        .bind(cursor)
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

    /// 按主键查询。
    pub async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Recipient>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, Recipient>(
            "SELECT id, owner_user_id, name, enabled, legacy_identity_hash, created_at, \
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
            "SELECT id, owner_user_id, name, enabled, legacy_identity_hash, created_at, \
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
            "SELECT id, owner_user_id, name, enabled, legacy_identity_hash, created_at, \
             updated_at FROM recipients WHERE owner_user_id = ? ORDER BY id LIMIT ?",
        )
        .bind(owner_user_id)
        .bind(NON_PAGINATED_LIST_LIMIT)
        .fetch_all(executor)
        .await?;
        warn_if_list_truncated("recipients", &rows);
        Ok(rows)
    }
}

/// 平台接收人绑定与微信上下文。
pub mod recipient_bindings {
    use super::*;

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
             context_token_captured_at, context_token_stale_at, created_at, updated_at \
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
             context_token_captured_at, context_token_stale_at, created_at, updated_at \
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
             context_token_captured_at, context_token_stale_at, created_at, updated_at \
             FROM recipient_bindings WHERE recipient_id = ? ORDER BY delivery_account_id, id",
        )
        .bind(recipient_id)
        .fetch_all(executor)
        .await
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
             context_token_captured_at = ?, context_token_stale_at = NULL, updated_at = ? \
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
}

/// 通道到投递账号的映射。
pub mod channel_destinations {
    use super::*;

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
}

/// 通道目标。
pub mod channel_targets {
    use super::*;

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
    ) -> Result<HashMap<i64, (String, i64)>, sqlx::Error>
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
            let bot_profile_id: i64 = row.try_get("bot_profile_id")?;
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

    /// 新 delivery 的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewDelivery<'a> {
        /// 所属用户。
        pub owner_user_id: i64,
        /// 通道。
        pub channel_id: Option<i64>,
        /// 请求幂等标识。
        pub request_id: &'a str,
        /// 插件返回的平台投递 ID。
        pub provider_delivery_id: Option<&'a str>,
        /// 平台投递 ID 哈希。
        pub provider_delivery_hash: Option<&'a str>,
        /// 手动重试来源。
        pub retry_of_delivery_id: Option<i64>,
        /// 通道模式。
        pub mode: &'a str,
        /// 主备主 provider。
        pub primary_provider: Option<&'a str>,
        /// 钩子类型。
        pub hook_type: &'a str,
        /// 推送来源。
        pub push_source: &'a str,
        /// 来源消息类型。
        pub source_msgtype: &'a str,
        /// 原始消息快照。
        pub payload: Option<&'a Value>,
        /// 渲染正文。
        pub content_text: &'a str,
        /// 渲染格式。
        pub content_msg_type: i32,
        /// Markdown 正文。
        pub content_markdown: Option<&'a str>,
        /// 完整正文字符数。
        pub content_len: i32,
        /// 逻辑目标总数。
        pub total_targets: i32,
        /// 创建时间。
        pub created_at: NaiveDateTime,
        /// 最近更新时间。
        pub updated_at: NaiveDateTime,
    }

    /// 插入 delivery，返回自增主键。
    pub async fn insert<'e, E>(executor: E, delivery: &NewDelivery<'_>) -> Result<i64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "INSERT INTO deliveries \
             (owner_user_id, channel_id, request_id, provider_delivery_id, \
              provider_delivery_hash, retry_of_delivery_id, mode, primary_provider, hook_type, \
              push_source, source_msgtype, payload, content_text, content_msg_type, \
              content_markdown, content_len, status, total_targets, created_at, updated_at) \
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

    /// 清除失败投递的平台投递哈希，允许上游用同一投递 ID 重投。
    pub async fn clear_provider_delivery_hash<'e, E>(
        executor: E,
        id: i64,
    ) -> Result<u64, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        let result = sqlx::query(
            "UPDATE deliveries SET provider_delivery_hash = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(chrono::Utc::now().naive_utc())
        .bind(id)
        .execute(executor)
        .await?;
        Ok(result.rows_affected())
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
}

/// 单个 provider/账号的投递尝试。
pub mod delivery_legs {
    use super::*;

    /// 新 delivery leg 的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewDeliveryLeg<'a> {
        /// delivery。
        pub delivery_id: i64,
        /// 所属用户。
        pub owner_user_id: i64,
        /// provider。
        pub provider: &'a str,
        /// 投递账号。
        pub delivery_account_id: Option<i64>,
        /// leg 角色。
        pub leg_role: &'a str,
        /// 目标数。
        pub target_count: i32,
        /// 初始状态；主备无需执行的备用 leg 使用 `not_needed`。
        pub status: &'a str,
        /// 创建时间。
        pub created_at: NaiveDateTime,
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
            "UPDATE delivery_legs SET dispatch_state = ?, dispatch_attempts = dispatch_attempts + 1, \
             last_dispatched_at = ?, error_code = ?, error_message = ?, updated_at = ? WHERE id = ?",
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
}

/// 单个接收人或 QQ 群的投递结果。
pub mod delivery_leg_targets {
    use super::*;

    /// 新 delivery target 的插入参数。
    #[derive(Debug, Clone)]
    pub struct NewDeliveryLegTarget<'a> {
        /// delivery。
        pub delivery_id: i64,
        /// leg。
        pub delivery_leg_id: i64,
        /// 通道目标 ID。
        pub channel_target_id: Option<i64>,
        /// 逻辑接收人。
        pub recipient_id: Option<i64>,
        /// 创建时绑定。
        pub recipient_binding_id: Option<i64>,
        /// `recipient` / `qq_group`。
        pub target_kind: &'a str,
        /// 平台目标密文。
        pub platform_target: Option<&'a str>,
        /// 平台目标快照哈希。
        pub target_hash: &'a str,
        /// 去标识化展示文本。
        pub target_label: &'a str,
        /// 创建时间。
        pub created_at: NaiveDateTime,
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
             error_code, error_message, duration_ms, provider_request_id, sent_at, \
             completed_at, created_at, updated_at FROM delivery_leg_targets WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(executor)
        .await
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
             error_code, error_message, duration_ms, provider_request_id, sent_at, \
             completed_at, created_at, updated_at FROM delivery_leg_targets \
             WHERE delivery_leg_id = ? ORDER BY id",
        )
        .bind(delivery_leg_id)
        .fetch_all(executor)
        .await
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
             error_code, error_message, duration_ms, provider_request_id, sent_at, \
             completed_at, created_at, updated_at FROM delivery_leg_targets \
             WHERE delivery_id = ? ORDER BY delivery_leg_id, id",
        )
        .bind(delivery_id)
        .fetch_all(executor)
        .await
    }
}

/// 提醒与恢复确认。
pub mod delivery_notices {
    use super::*;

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
             recipient_binding_id, notice_type, dedupe_key, token_hash, status, title, body, \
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
             recipient_binding_id, notice_type, dedupe_key, token_hash, status, title, body, \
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

/// 微信 context_token 待补发队列。
pub mod wechat_pending {
    use super::*;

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

    /// 某个绑定的活跃待补发，按原始时间从旧到新。
    pub async fn list_pending_for_binding<'e, E>(
        executor: E,
        recipient_binding_id: i64,
    ) -> Result<Vec<WechatPendingOutbox>, sqlx::Error>
    where
        E: Executor<'e, Database = MySql>,
    {
        sqlx::query_as::<_, WechatPendingOutbox>(
            "SELECT id, delivery_id, delivery_leg_id, delivery_leg_target_id, channel_id, \
             recipient_id, recipient_binding_id, content, original_created_at, expires_at, \
             status, cancel_reason, completed_at, created_at, updated_at \
             FROM wechat_pending_outbox \
             WHERE recipient_binding_id = ? AND status = 'pending' \
             ORDER BY original_created_at, id",
        )
        .bind(recipient_binding_id)
        .fetch_all(executor)
        .await
    }
}

/// QQ/微信一次性绑定会话。
pub mod recipient_bind_sessions {
    use super::*;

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

    /// 将绑定会话标记为已完成。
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
             completed_at = ?, updated_at = ? WHERE id = ? AND status = 'pending'",
        )
        .bind(binding_id)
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
}

/// 站内告警与邮件去重。
pub mod system_alerts {
    use super::*;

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
            "SELECT p.id, p.owner_user_id, p.channel_id, p.bot_profile_id, p.hook_type, \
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
            "SELECT id, owner_user_id, channel_id, bot_profile_id, hook_type, push_source, \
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
            "SELECT p.id, p.owner_user_id, p.channel_id, p.bot_profile_id, p.hook_type, \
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
