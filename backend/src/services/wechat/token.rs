//! 微信 `context_token`、待补发与提醒状态。
//!
//! `context_token` 只能由用户私聊机器人时捕获，不能冷启动生成。明文仅用于短时
//! 构造发送请求，落库前使用现有 Fernet 主密钥加密，并额外保存 SHA-256 哈希供
//! 提醒去重与 stale 清理。待补发明文同样加密保存；本模块的 `Debug` 实现不会
//! 输出 token、用户 ID 或待补发正文。
//!
//! 持久化映射：
//! - [`StoredContextToken`] 对应绑定上的 token 密文、token 哈希、捕获时间与 stale 时间；
//! - `wechat_pending_outbox` 的持久化与状态转换由 `pending_store` 负责；
//! - [`notice_key`] 是 `delivery_notices.dedupe_key` 的唯一键格式。
use std::fmt;

use chrono::{DateTime, Duration, FixedOffset, Utc};
/// 默认估算 token TTL：24 小时。
pub const DEFAULT_TOKEN_TTL_SECONDS: i64 = 24 * 60 * 60;
/// 默认提前提醒窗口：4 小时。
pub const DEFAULT_REMINDER_LEAD_SECONDS: i64 = 4 * 60 * 60;
/// 数据库提醒领取租约；worker 异常退出后过期即可重新领取。
pub const NOTICE_CLAIM_LEASE_SECONDS: i64 = 300;

/// 微信上下文提前失效提醒，时间与额度条件共享同一次提醒资格。
pub const WECHAT_PRE_EXPIRY_NOTICE: &str =
    "微信推送上下文即将失效，请尽快回复微信机器人以保持推送。";
/// 恢复确认正文。
pub const RECOVERY_CONFIRMATION: &str = "微信推送上下文已恢复。";
/// 保活提醒正文；只提示用户回复，不伪造用户消息，也不刷新 token。
pub const KEEPALIVE_NOTICE: &str = WECHAT_PRE_EXPIRY_NOTICE;
/// `context_token` 明文包装。`Debug` 永远不输出明文。
#[derive(Clone, PartialEq, Eq)]
pub struct ContextToken(String);

impl ContextToken {
    /// 包装入站消息中的 token；空值在捕获时会被拒绝。
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 取出明文，仅供发送请求或加密。
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ContextToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ContextToken([redacted])")
    }
}
/// token 加解密与策略错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// 主密钥缺失或密文损坏。
    #[error("微信上下文 token 加解密失败")]
    Crypto,
    /// 账户 TTL 配置非法。
    #[error("微信上下文 TTL 配置非法")]
    InvalidPolicy,
    /// 待补发窗口非法。
    #[error("微信待补发窗口配置非法")]
    InvalidPendingWindow,
}

/// 单个微信账号的上下文估算策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenPolicy {
    /// 估算 TTL（秒）。
    pub estimated_ttl_seconds: i64,
    /// 提前提醒窗口（秒）。
    pub reminder_lead_seconds: i64,
}

impl TokenPolicy {
    /// 校验策略；提前量必须小于 TTL。
    pub fn new(estimated_ttl_seconds: i64, reminder_lead_seconds: i64) -> Result<Self, TokenError> {
        if estimated_ttl_seconds <= 0
            || reminder_lead_seconds < 0
            || reminder_lead_seconds >= estimated_ttl_seconds
        {
            return Err(TokenError::InvalidPolicy);
        }
        Ok(Self {
            estimated_ttl_seconds,
            reminder_lead_seconds,
        })
    }

    /// 进入提醒窗口的时间点。
    pub fn warning_at(self, captured_at: DateTime<Utc>) -> DateTime<Utc> {
        captured_at
            + Duration::seconds(
                self.estimated_ttl_seconds
                    .saturating_sub(self.reminder_lead_seconds),
            )
    }
}

impl Default for TokenPolicy {
    fn default() -> Self {
        Self {
            estimated_ttl_seconds: DEFAULT_TOKEN_TTL_SECONDS,
            reminder_lead_seconds: DEFAULT_REMINDER_LEAD_SECONDS,
        }
    }
}
/// 加密后的上下文 token 及其时间元数据。
#[derive(Clone, PartialEq, Eq)]
pub struct StoredContextToken {
    cipher: String,
    hash: String,
    captured_at: DateTime<Utc>,
    stale_at: Option<DateTime<Utc>>,
}

impl StoredContextToken {
    /// 从数据库字段恢复。
    pub fn from_stored(
        cipher: String,
        hash: String,
        captured_at: DateTime<Utc>,
        stale_at: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            cipher,
            hash,
            captured_at,
            stale_at,
        }
    }

    /// 是否已进入临近失效提醒窗口。
    pub fn is_near_expiry(&self, policy: TokenPolicy, now: DateTime<Utc>) -> bool {
        let expires_at = self.captured_at + Duration::seconds(policy.estimated_ttl_seconds);
        self.stale_at.is_none()
            && !self.cipher.is_empty()
            && !self.hash.is_empty()
            && now >= policy.warning_at(self.captured_at)
            && now < expires_at
    }
}

impl fmt::Debug for StoredContextToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredContextToken")
            .field("has_cipher", &!self.cipher.is_empty())
            .field("hash_present", &!self.hash.is_empty())
            .field("captured_at", &self.captured_at)
            .field("stale_at", &self.stale_at)
            .finish()
    }
}

/// 待补发取消原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingCancelReason {
    /// 同一逻辑接收人已由其他 provider 送达。
    SupersededByProvider,
    /// 接收人/绑定删除。
    BindingRemoved,
    /// 通道或账号停用。
    DeliveryUnavailable,
    /// 手动取消。
    Manual,
}

impl PendingCancelReason {
    /// 取消原因写入数据库时使用的稳定字符串；首项与 design 一致。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SupersededByProvider => "superseded_by_provider",
            Self::BindingRemoved => "binding_removed",
            Self::DeliveryUnavailable => "delivery_unavailable",
            Self::Manual => "manual",
        }
    }

    /// 从数据库取消原因恢复。
    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "superseded_by_provider" => Some(Self::SupersededByProvider),
            "binding_removed" => Some(Self::BindingRemoved),
            "delivery_unavailable" => Some(Self::DeliveryUnavailable),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

/// 为补发正文添加原始时间前缀。
pub fn delayed_body(
    original_created_at: DateTime<Utc>,
    timezone: FixedOffset,
    body: &str,
) -> String {
    format!(
        "延迟送达（原始时间：{}）\n{}",
        original_created_at
            .with_timezone(&timezone)
            .format("%Y-%m-%d %H:%M:%S"),
        body
    )
}

/// 提醒类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoticeType {
    /// 时间或额度触发的上下文提前失效提醒。
    PreExpiry,
    /// token 恢复后的确认。
    RecoveryConfirmed,
}

impl NoticeType {
    /// 数据库去重键中的类型片段。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreExpiry => "pre_expiry",
            Self::RecoveryConfirmed => "recovery_confirmed",
        }
    }
}

/// `delivery_notices.dedupe_key`。
pub fn notice_key(recipient_binding_id: i64, notice_type: NoticeType, token_hash: &str) -> String {
    format!(
        "{recipient_binding_id}:{}:{token_hash}",
        notice_type.as_str()
    )
}

/// 在真实业务消息正文后追加提醒；没有业务消息时调用方不应单独发送。
pub fn append_reminder(body: &str, reminder: &str) -> String {
    if body.trim().is_empty() {
        reminder.to_string()
    } else {
        format!("{body}\n\n{reminder}")
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().unwrap()
    }

    #[test]
    fn stored_token_debug_redacts_sensitive_fields() {
        let token = StoredContextToken::from_stored(
            "enc1:cipher-secret".to_string(),
            "hash-secret".to_string(),
            at(1_000),
            None,
        );
        let rendered = format!("{token:?}");
        assert!(!rendered.contains("cipher-secret"));
        assert!(!rendered.contains("hash-secret"));
    }

    #[test]
    fn context_token_debug_redacts_plaintext() {
        let rendered = format!("{:?}", ContextToken::new("context-secret"));
        assert!(!rendered.contains("context-secret"));
    }

    #[test]
    fn near_expiry_starts_after_ttl_minus_lead() {
        let policy = TokenPolicy::default();
        let stored =
            StoredContextToken::from_stored("cipher".to_string(), "hash".to_string(), at(0), None);
        assert!(!stored.is_near_expiry(
            policy,
            at(DEFAULT_TOKEN_TTL_SECONDS - DEFAULT_REMINDER_LEAD_SECONDS - 1)
        ));
        assert!(stored.is_near_expiry(
            policy,
            at(DEFAULT_TOKEN_TTL_SECONDS - DEFAULT_REMINDER_LEAD_SECONDS)
        ));
    }

    #[test]
    fn stale_or_cleared_token_is_not_near_expiry() {
        let policy = TokenPolicy::default();
        let now = at(DEFAULT_TOKEN_TTL_SECONDS - DEFAULT_REMINDER_LEAD_SECONDS);
        let stale = StoredContextToken::from_stored(
            "cipher".to_string(),
            "hash".to_string(),
            at(0),
            Some(at(1)),
        );
        assert!(!stale.is_near_expiry(policy, now));
        let cleared =
            StoredContextToken::from_stored(String::new(), "hash".to_string(), at(0), None);
        assert!(!cleared.is_near_expiry(policy, now));
    }

    #[test]
    fn invalid_policy_is_rejected() {
        assert!(TokenPolicy::new(0, 0).is_err());
        assert!(TokenPolicy::new(10, -1).is_err());
        assert!(TokenPolicy::new(10, 10).is_err());
        assert!(TokenPolicy::new(10, 9).is_ok());
    }

    #[test]
    fn reminder_is_appended_only_to_real_body() {
        assert_eq!(
            append_reminder("业务消息正文", WECHAT_PRE_EXPIRY_NOTICE),
            format!("业务消息正文\n\n{WECHAT_PRE_EXPIRY_NOTICE}")
        );
        assert_eq!(
            append_reminder("", WECHAT_PRE_EXPIRY_NOTICE),
            WECHAT_PRE_EXPIRY_NOTICE
        );
    }

    #[test]
    fn notice_key_uses_stable_type_suffix() {
        assert_eq!(
            notice_key(7, NoticeType::RecoveryConfirmed, "hash"),
            "7:recovery_confirmed:hash"
        );
        assert_eq!(
            notice_key(7, NoticeType::PreExpiry, "hash"),
            "7:pre_expiry:hash"
        );
    }
}
