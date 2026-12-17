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
    AdminAuditLog, AuthIdentity, Channel, ChannelDeliveryConfig, ChannelDestination,
    ChannelRuntimeState, ChannelTarget, CustomPluginRow, Delivery, DeliveryAccount, DeliveryLeg,
    DeliveryLegTarget, DeliveryNotice, InviteCode, OAuthProvider, PluginRow, QqAccount, Recipient,
    RecipientBindSession, RecipientBinding, SystemAlert, User, WechatIlinkAccount,
    WechatKeepaliveCandidate, WechatLoginSession, WechatPendingOutbox, WechatPendingStageContext,
    WechatReminderContext,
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
pub mod users;

/// 邀请码。
pub mod invites;

/// 钩子类型通道。
pub mod channels;

/// 通用投递账号与 provider 私有配置。
pub mod delivery_accounts;

/// QQ 投递账号私有配置。
pub mod qq_accounts;

/// 微信 iLink 投递账号私有配置。
pub mod wechat_ilink_accounts;

/// 逻辑接收人。
pub mod recipients;

/// 平台接收人绑定与微信上下文。
pub mod recipient_bindings;

/// 通道到投递账号的映射。
pub mod channel_destinations;

/// 通道目标。
pub mod channel_targets;

/// 入站插件安装状态。
pub mod plugins;

/// 用户自定义入站插件定义。
pub mod custom_plugins;

/// OAuth2 提供方与账号绑定。
pub mod oauth;

/// 后台审计日志。
pub mod audit;

/// 逻辑 delivery 与 leg/target 明细。
pub mod deliveries;

/// 单个 provider/账号的投递尝试。
pub mod delivery_legs;

/// 单个接收人或 QQ 群的投递结果。
pub mod delivery_leg_targets;

/// 基于 target 最终结果的投递统计。
pub mod delivery_stats;

/// 提醒与恢复确认。
pub mod delivery_notices;

/// 微信提醒所需的投递上下文。
pub mod wechat_notices;

/// 微信 context_token 待补发队列。
pub mod wechat_pending;

/// QQ/微信一次性绑定会话。
pub mod recipient_bind_sessions;

/// 微信 iLink 二维码登录会话。
pub mod wechat_login_sessions;

/// 站内告警与邮件去重。
pub mod system_alerts;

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
    }
}
