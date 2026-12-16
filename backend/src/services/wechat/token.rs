//! 微信 `context_token`、待补发与提醒状态。
//!
//! `context_token` 只能由用户私聊机器人时捕获，不能冷启动生成。明文仅用于短时
//! 构造发送请求，落库前使用现有 Fernet 主密钥加密，并额外保存 SHA-256 哈希供
//! 提醒去重与 stale 清理。待补发明文同样加密保存；本模块的 `Debug` 实现不会
//! 输出 token、用户 ID 或待补发正文。
//!
//! 持久化映射：
//! - [`StoredContextToken`] 对应绑定上的 token 密文、token 哈希、捕获时间与 stale 时间；
//! - [`PendingMessage`] 对应 `wechat_pending_outbox`，正文只保存密文；
//! - [`notice_key`] 是 `delivery_notices.dedupe_key` 的唯一键格式。

use std::collections::{HashMap, HashSet};
use std::fmt;

use chrono::{DateTime, Duration, FixedOffset, Utc};

use crate::crypto::{decrypt_secret, hash_token, try_encrypt_secret};

/// 默认估算 token TTL：24 小时。
pub const DEFAULT_TOKEN_TTL_SECONDS: i64 = 24 * 60 * 60;
/// 默认提前提醒窗口：4 小时。
pub const DEFAULT_REMINDER_LEAD_SECONDS: i64 = 4 * 60 * 60;
/// 默认待补发窗口：1 小时。
pub const DEFAULT_PENDING_TTL_SECONDS: i64 = 60 * 60;
/// stale token 超过该时长后清空密文与哈希。
pub const STALE_TOKEN_CLEAR_SECONDS: i64 = 30 * 24 * 60 * 60;

/// 微信正文临近失效提醒。
pub const WECHAT_NEAR_EXPIRY_NOTICE: &str =
    "微信推送上下文即将失效，请尽快回复微信机器人以保持推送。";
/// 通过 QQ 正文提醒接收人恢复微信上下文。
pub const QQ_NEAR_EXPIRY_NOTICE: &str =
    "该接收人的微信推送上下文即将失效，请提醒其回复微信机器人以恢复推送。";
/// 恢复确认正文。
pub const RECOVERY_CONFIRMATION: &str = "微信推送上下文已恢复。";
/// 保活提醒正文；只提示用户回复，不伪造用户消息，也不刷新 token。
pub const KEEPALIVE_NOTICE: &str = "请回复微信机器人以保持推送能力。";
/// 微信上下文额度即将耗尽提醒。
pub const WECHAT_CONTEXT_QUOTA_NOTICE: &str =
    "> **本轮 context_token 额度即将用尽，请回复任意消息以保持主动推送能力。**";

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

    fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for ContextToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ContextToken([redacted])")
    }
}

/// token 加解密失败。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// 入站 token 为空。
    #[error("微信上下文 token 为空")]
    Empty,
    /// 主密钥缺失或密文损坏。
    #[error("微信上下文 token 加解密失败")]
    Crypto,
    /// 账户 TTL 配置非法。
    #[error("微信上下文 TTL 配置非法")]
    InvalidPolicy,
    /// 待补发窗口非法。
    #[error("微信待补发窗口配置非法")]
    InvalidPendingWindow,
    /// token 已 stale、已清空或不可用。
    #[error("微信上下文 token 不可用")]
    Unavailable,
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
    /// 捕获一个新的 token。
    pub fn capture(
        token: &ContextToken,
        secret_key: Option<&str>,
        captured_at: DateTime<Utc>,
    ) -> Result<Self, TokenError> {
        if token.is_empty() {
            return Err(TokenError::Empty);
        }
        let cipher =
            try_encrypt_secret(token.expose(), secret_key).map_err(|_| TokenError::Crypto)?;
        Ok(Self {
            cipher,
            hash: hash_token(token.expose()),
            captured_at,
            stale_at: None,
        })
    }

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

    /// 用新入站 token 刷新，同时恢复 stale/cleared 状态。
    pub fn refresh(
        &mut self,
        token: &ContextToken,
        secret_key: Option<&str>,
        captured_at: DateTime<Utc>,
    ) -> Result<(), TokenError> {
        *self = Self::capture(token, secret_key, captured_at)?;
        Ok(())
    }

    /// 重新登录或显式撤销时标记 stale；旧 token 不再用于发送。
    pub fn mark_stale(&mut self, now: DateTime<Utc>) {
        self.stale_at = Some(now);
    }

    /// 删除接收人/绑定或 30 天清理时清空密文与哈希。
    pub fn clear(&mut self, now: DateTime<Utc>) {
        self.cipher.clear();
        self.hash.clear();
        self.stale_at.get_or_insert(now);
    }

    /// 数据库密文。
    pub fn cipher(&self) -> &str {
        &self.cipher
    }

    /// token 的 SHA-256 哈希；明文清理后为空。
    pub fn hash(&self) -> &str {
        &self.hash
    }

    /// 捕获时间。
    pub fn captured_at(&self) -> DateTime<Utc> {
        self.captured_at
    }

    /// stale 时间。
    pub fn stale_at(&self) -> Option<DateTime<Utc>> {
        self.stale_at
    }

    /// 是否已清空。
    pub fn is_cleared(&self) -> bool {
        self.cipher.is_empty() || self.hash.is_empty()
    }

    /// 是否可用于主动发送。
    pub fn is_usable(&self) -> bool {
        self.stale_at.is_none() && !self.is_cleared()
    }

    /// 解密发送用 token；stale、已清空或解密失败均返回不可用。
    pub fn plaintext_for_send(&self, secret_key: Option<&str>) -> Result<ContextToken, TokenError> {
        if !self.is_usable() {
            return Err(TokenError::Unavailable);
        }
        decrypt_secret(&self.cipher, secret_key)
            .map(ContextToken::new)
            .map_err(|_| TokenError::Crypto)
    }

    /// 是否已进入临近失效提醒窗口。
    pub fn is_near_expiry(&self, policy: TokenPolicy, now: DateTime<Utc>) -> bool {
        self.is_usable() && now >= policy.warning_at(self.captured_at)
    }

    /// stale 或超过 30 天未刷新时清空。
    pub fn should_clear(&self, now: DateTime<Utc>) -> bool {
        !self.is_cleared()
            && (self.captured_at + Duration::seconds(STALE_TOKEN_CLEAR_SECONDS) <= now
                || self
                    .stale_at
                    .is_some_and(|at| at + Duration::seconds(STALE_TOKEN_CLEAR_SECONDS) <= now))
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

/// 入站消息有 token 时才生成/刷新；空 token 不改变原绑定。
pub fn capture_inbound_token(
    token: Option<&ContextToken>,
    secret_key: Option<&str>,
    captured_at: DateTime<Utc>,
) -> Result<Option<StoredContextToken>, TokenError> {
    token
        .map(|token| StoredContextToken::capture(token, secret_key, captured_at))
        .transpose()
}

/// 待补发状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingStatus {
    /// 仍在等待用户刷新上下文。
    Pending,
    /// 已被恢复任务原子领取，正在补发。
    Replaying,
    /// 已补发成功。
    Delivered,
    /// 已过期。
    Expired,
    /// 已取消。
    Cancelled,
}

impl PendingStatus {
    /// 状态写入数据库时使用的稳定字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Replaying => "replaying",
            Self::Delivered => "delivered",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    /// 从数据库状态恢复。
    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "replaying" => Some(Self::Replaying),
            "delivered" => Some(Self::Delivered),
            "expired" => Some(Self::Expired),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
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

/// 微信待补发明文。正文只保存密文；`Debug` 不输出正文。
#[derive(Clone, PartialEq, Eq)]
pub struct PendingMessage {
    /// 数据库 ID。
    pub id: i64,
    /// 逻辑 delivery ID。
    pub delivery_id: i64,
    /// 逻辑接收人 ID。
    pub recipient_id: i64,
    /// 微信投递账号 ID。
    pub delivery_account_id: i64,
    /// 原 delivery target ID。
    pub delivery_leg_target_id: Option<i64>,
    body_cipher: String,
    /// 原始消息创建时间。
    pub original_created_at: DateTime<Utc>,
    /// 待补发窗口截止时间。
    pub expires_at: DateTime<Utc>,
    /// 当前状态。
    pub status: PendingStatus,
    /// 终态原因。
    pub cancel_reason: Option<PendingCancelReason>,
    /// 最近状态更新时间。
    pub updated_at: DateTime<Utc>,
}

impl PendingMessage {
    /// 创建待补发记录。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: i64,
        delivery_id: i64,
        recipient_id: i64,
        delivery_account_id: i64,
        delivery_leg_target_id: Option<i64>,
        body: &str,
        secret_key: Option<&str>,
        original_created_at: DateTime<Utc>,
        now: DateTime<Utc>,
        pending_ttl_seconds: i64,
    ) -> Result<Self, TokenError> {
        if pending_ttl_seconds <= 0 {
            return Err(TokenError::InvalidPendingWindow);
        }
        let body_cipher = try_encrypt_secret(body, secret_key).map_err(|_| TokenError::Crypto)?;
        Ok(Self {
            id,
            delivery_id,
            recipient_id,
            delivery_account_id,
            delivery_leg_target_id,
            body_cipher,
            original_created_at,
            expires_at: now + Duration::seconds(pending_ttl_seconds),
            status: PendingStatus::Pending,
            cancel_reason: None,
            updated_at: now,
        })
    }

    /// 从数据库字段恢复。
    #[allow(clippy::too_many_arguments)]
    pub fn from_stored(
        id: i64,
        delivery_id: i64,
        recipient_id: i64,
        delivery_account_id: i64,
        delivery_leg_target_id: Option<i64>,
        body_cipher: String,
        original_created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        status: PendingStatus,
        cancel_reason: Option<PendingCancelReason>,
        updated_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id,
            delivery_id,
            recipient_id,
            delivery_account_id,
            delivery_leg_target_id,
            body_cipher,
            original_created_at,
            expires_at,
            status,
            cancel_reason,
            updated_at,
        }
    }

    /// 数据库正文字段。
    pub fn body_cipher(&self) -> &str {
        &self.body_cipher
    }

    /// 是否仍在待补发窗口内。
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.status == PendingStatus::Pending && now < self.expires_at
    }

    /// 标记过期。
    pub fn expire_if_due(&mut self, now: DateTime<Utc>) -> bool {
        if self.status == PendingStatus::Pending && now >= self.expires_at {
            self.status = PendingStatus::Expired;
            self.updated_at = now;
            return true;
        }
        false
    }

    /// 取消一条活跃记录。
    pub fn cancel(&mut self, reason: PendingCancelReason, now: DateTime<Utc>) -> bool {
        if self.status != PendingStatus::Pending {
            return false;
        }
        self.status = PendingStatus::Cancelled;
        self.cancel_reason = Some(reason);
        self.updated_at = now;
        true
    }

    /// 标记补发成功。
    pub fn mark_delivered(&mut self, now: DateTime<Utc>) -> bool {
        if !matches!(
            self.status,
            PendingStatus::Pending | PendingStatus::Replaying
        ) {
            return false;
        }
        self.status = PendingStatus::Delivered;
        self.updated_at = now;
        true
    }

    /// 解密待补发正文。
    pub fn plaintext_body(&self, secret_key: Option<&str>) -> Result<String, TokenError> {
        decrypt_secret(&self.body_cipher, secret_key).map_err(|_| TokenError::Crypto)
    }
}

impl fmt::Debug for PendingMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingMessage")
            .field("id", &self.id)
            .field("delivery_id", &self.delivery_id)
            .field("recipient_id", &self.recipient_id)
            .field("delivery_account_id", &self.delivery_account_id)
            .field("has_body", &!self.body_cipher.is_empty())
            .field("original_created_at", &self.original_created_at)
            .field("expires_at", &self.expires_at)
            .field("status", &self.status)
            .field("cancel_reason", &self.cancel_reason)
            .finish()
    }
}

/// 暂存决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingStageOutcome {
    /// 已暂存，等待 token 恢复。
    Staged,
    /// 其他 provider 已送达，不写待补发。
    SupersededByProvider,
}

/// 进程内 pending 集合，供纯状态测试；生产持久化由数据库事务实现同样的条件更新。
#[derive(Default)]
pub struct PendingBook {
    messages: HashMap<i64, PendingMessage>,
}

impl PendingBook {
    /// 上下文失效时暂存；其他 provider 已送达则直接取消，不落库。
    pub fn stage(
        &mut self,
        message: PendingMessage,
        other_provider_already_delivered: bool,
        now: DateTime<Utc>,
    ) -> PendingStageOutcome {
        if other_provider_already_delivered {
            let mut cancelled = message;
            cancelled.cancel(PendingCancelReason::SupersededByProvider, now);
            return PendingStageOutcome::SupersededByProvider;
        }
        self.messages.insert(message.id, message);
        PendingStageOutcome::Staged
    }

    /// 其他 provider 稍后送达时立即取消。
    pub fn cancel_for_provider_success(
        &mut self,
        delivery_id: i64,
        recipient_id: i64,
        now: DateTime<Utc>,
    ) -> usize {
        let mut cancelled = 0;
        for message in self.messages.values_mut() {
            if message.delivery_id == delivery_id
                && message.recipient_id == recipient_id
                && message.status == PendingStatus::Pending
                && message.cancel(PendingCancelReason::SupersededByProvider, now)
            {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// 标记所有到期记录，返回数量。
    pub fn expire_due(&mut self, now: DateTime<Utc>) -> usize {
        let mut expired = 0;
        for message in self.messages.values_mut() {
            if message.expire_if_due(now) {
                expired += 1;
            }
        }
        expired
    }

    /// 某个接收人的活跃 pending，按原始时间从旧到新。
    pub fn active_for_recipient(
        &mut self,
        recipient_id: i64,
        now: DateTime<Utc>,
    ) -> Vec<PendingMessage> {
        self.expire_due(now);
        let mut messages: Vec<_> = self
            .messages
            .values()
            .filter(|message| {
                message.recipient_id == recipient_id && message.status == PendingStatus::Pending
            })
            .cloned()
            .collect();
        messages.sort_by_key(|message| (message.original_created_at, message.id));
        messages
    }

    /// 发送成功后标记该 pending 已补发。
    pub fn mark_delivered(&mut self, id: i64, now: DateTime<Utc>) -> bool {
        self.messages
            .get_mut(&id)
            .is_some_and(|message| message.mark_delivered(now))
    }

    /// 获取一条记录，供测试与状态查询。
    pub fn get(&self, id: i64) -> Option<&PendingMessage> {
        self.messages.get(&id)
    }

    /// 记录数量。
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

/// token 恢复后的动作：先补发 pending，否则发一次恢复确认。
#[derive(Debug, Clone)]
pub enum RecoveryAction {
    /// 按顺序补发这些记录；发送成功后再标记 `Delivered`。
    Replay(Vec<PendingMessage>),
    /// 没有待补发消息，发送恢复确认。
    Confirm,
}

impl PendingBook {
    /// 规划恢复动作；不会先把 pending 标记为已补发。
    pub fn recovery_action(&mut self, recipient_id: i64, now: DateTime<Utc>) -> RecoveryAction {
        let messages = self.active_for_recipient(recipient_id, now);
        if messages.is_empty() {
            RecoveryAction::Confirm
        } else {
            RecoveryAction::Replay(messages)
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
    /// 上下文临近失效。
    NearExpiry,
    /// 上下文出站额度即将耗尽。
    ContextQuota,
    /// token 恢复后的确认。
    RecoveryConfirmed,
    /// 定时保活提醒。
    Keepalive,
}

impl NoticeType {
    /// 数据库去重键中的类型片段。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NearExpiry => "near_expiry",
            Self::ContextQuota => "context_quota",
            Self::RecoveryConfirmed => "recovery_confirmed",
            Self::Keepalive => "keepalive",
        }
    }
}

/// `delivery_notices.dedupe_key`。
pub fn notice_key(recipient_id: i64, notice_type: NoticeType, token_hash: &str) -> String {
    format!("{recipient_id}:{}:{token_hash}", notice_type.as_str())
}

/// 进程内提醒去重；数据库用同一字符串作为唯一键。
#[derive(Default)]
pub struct NoticeLedger {
    seen: HashSet<String>,
}

impl NoticeLedger {
    /// 首次出现时返回 true 并登记；之后同一键返回 false。
    pub fn should_emit(
        &mut self,
        recipient_id: i64,
        notice_type: NoticeType,
        token_hash: &str,
    ) -> bool {
        self.seen
            .insert(notice_key(recipient_id, notice_type, token_hash))
    }

    /// 已登记数量。
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

/// 提醒插入的通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderChannel {
    /// 微信正文。
    Wechat,
    /// 该接收人的 QQ 正文。
    Qq,
}

/// 在真实业务消息正文后追加提醒；没有业务消息时调用方不应单独发送。
pub fn append_reminder(body: &str, reminder: &str) -> String {
    if body.trim().is_empty() {
        reminder.to_string()
    } else {
        format!("{body}\n\n{reminder}")
    }
}

/// 判断并消费一次临近失效提醒；相同 token 版本只提醒一次。
pub fn near_expiry_reminder(
    token: &StoredContextToken,
    policy: TokenPolicy,
    recipient_id: i64,
    channel: ReminderChannel,
    now: DateTime<Utc>,
    ledger: &mut NoticeLedger,
) -> Option<&'static str> {
    let reminder = near_expiry_text(token, policy, channel, now)?;
    if !ledger.should_emit(recipient_id, NoticeType::NearExpiry, token.hash()) {
        return None;
    }
    Some(reminder)
}

/// 按上下文状态与提醒通道选择正文；去重由调用方负责。
pub fn near_expiry_text(
    token: &StoredContextToken,
    policy: TokenPolicy,
    channel: ReminderChannel,
    now: DateTime<Utc>,
) -> Option<&'static str> {
    if !token.is_near_expiry(policy, now) {
        return None;
    }
    Some(match channel {
        ReminderChannel::Wechat => WECHAT_NEAR_EXPIRY_NOTICE,
        ReminderChannel::Qq => QQ_NEAR_EXPIRY_NOTICE,
    })
}

/// 恢复确认只对当前 token 版本发送一次。
pub fn recovery_confirmation(
    recipient_id: i64,
    token_hash: &str,
    ledger: &mut NoticeLedger,
) -> Option<&'static str> {
    ledger
        .should_emit(recipient_id, NoticeType::RecoveryConfirmed, token_hash)
        .then_some(RECOVERY_CONFIRMATION)
}

/// 接收人配置的定时保活提醒。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepaliveReminder {
    /// 是否启用。
    pub enabled: bool,
    /// 提醒间隔（秒）。
    pub interval_seconds: i64,
    /// 上次发送时间。
    pub last_sent_at: Option<DateTime<Utc>>,
}

impl KeepaliveReminder {
    /// 是否到达下一次提醒时间。
    pub fn due(&self, now: DateTime<Utc>) -> bool {
        self.enabled
            && self.interval_seconds > 0
            && self
                .last_sent_at
                .is_none_or(|last| last + Duration::seconds(self.interval_seconds) <= now)
    }

    /// 提醒正文只要求用户回复，不会伪造用户消息或刷新 token。
    pub fn text(&self) -> &'static str {
        KEEPALIVE_NOTICE
    }

    /// 记录已发送时间。
    pub fn mark_sent(&mut self, now: DateTime<Utc>) {
        self.last_sent_at = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE;
    use chrono::TimeZone;

    use super::*;

    fn key(seed: u8) -> String {
        URL_SAFE.encode([seed; 32])
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().unwrap()
    }

    #[test]
    fn captured_token_is_encrypted_hashed_and_redacted() {
        let secret_key = key(7);
        let plain = ContextToken::new("context-secret");
        let stored = StoredContextToken::capture(&plain, Some(&secret_key), at(1_000)).unwrap();
        assert!(stored.cipher().starts_with("enc1:"));
        assert_ne!(stored.cipher(), plain.expose());
        assert_eq!(stored.hash(), hash_token(plain.expose()));
        assert_eq!(
            stored
                .plaintext_for_send(Some(&secret_key))
                .unwrap()
                .expose(),
            "context-secret"
        );
        let rendered = format!("{stored:?}");
        assert!(!rendered.contains("context-secret"));
        assert!(!rendered.contains(stored.cipher()));
    }

    #[test]
    fn empty_inbound_token_does_not_refresh() {
        let empty = ContextToken::new(" ");
        assert_eq!(
            StoredContextToken::capture(&empty, None, at(1_000)).unwrap_err(),
            TokenError::Empty
        );
        assert!(
            capture_inbound_token(None, None, at(1_000))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn binding_and_private_messages_share_capture_path() {
        let token = ContextToken::new("same-token");
        let stored = capture_inbound_token(Some(&token), None, at(10))
            .unwrap()
            .unwrap();
        assert!(stored.is_usable());
        assert_eq!(stored.captured_at(), at(10));
    }

    #[test]
    fn stale_and_clear_prevent_send() {
        let mut stored =
            StoredContextToken::capture(&ContextToken::new("token"), None, at(0)).unwrap();
        stored.mark_stale(at(1));
        assert_eq!(
            stored.plaintext_for_send(None).unwrap_err(),
            TokenError::Unavailable
        );
        stored.clear(at(2));
        assert!(stored.is_cleared());
        assert!(stored.cipher().is_empty());
        assert!(stored.hash().is_empty());
    }

    #[test]
    fn stale_token_is_cleared_after_30_days() {
        let mut stored =
            StoredContextToken::capture(&ContextToken::new("token"), None, at(100)).unwrap();
        stored.mark_stale(at(100));
        assert!(!stored.should_clear(at(100 + STALE_TOKEN_CLEAR_SECONDS - 1)));
        assert!(stored.should_clear(at(100 + STALE_TOKEN_CLEAR_SECONDS)));
    }

    #[test]
    fn near_expiry_starts_after_ttl_minus_lead() {
        let policy = TokenPolicy::default();
        let stored = StoredContextToken::capture(&ContextToken::new("token"), None, at(0)).unwrap();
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
    fn invalid_policy_is_rejected() {
        assert!(TokenPolicy::new(0, 0).is_err());
        assert!(TokenPolicy::new(10, -1).is_err());
        assert!(TokenPolicy::new(10, 10).is_err());
        assert!(TokenPolicy::new(10, 9).is_ok());
    }

    #[test]
    fn pending_body_is_encrypted_and_redacted() {
        let secret_key = key(11);
        let pending = PendingMessage::new(
            1,
            2,
            3,
            4,
            Some(5),
            "sensitive alarm",
            Some(&secret_key),
            at(100),
            at(200),
            DEFAULT_PENDING_TTL_SECONDS,
        )
        .unwrap();
        assert!(pending.body_cipher().starts_with("enc1:"));
        assert_eq!(
            pending.plaintext_body(Some(&secret_key)).unwrap(),
            "sensitive alarm"
        );
        assert!(!format!("{pending:?}").contains("sensitive alarm"));
    }

    #[test]
    fn pending_is_cancelled_when_other_provider_already_delivered() {
        let pending =
            PendingMessage::new(1, 2, 3, 4, None, "body", None, at(100), at(200), 3600).unwrap();
        let mut book = PendingBook::default();
        assert_eq!(
            book.stage(pending, true, at(201)),
            PendingStageOutcome::SupersededByProvider
        );
        assert!(book.is_empty());
    }

    #[test]
    fn pending_is_cancelled_when_other_provider_succeeds_later() {
        let pending =
            PendingMessage::new(1, 2, 3, 4, None, "body", None, at(100), at(200), 3600).unwrap();
        let mut book = PendingBook::default();
        book.stage(pending, false, at(200));
        assert_eq!(book.cancel_for_provider_success(2, 3, at(201)), 1);
        assert!(book.active_for_recipient(3, at(202)).is_empty());
        assert_eq!(
            book.get(1).unwrap().cancel_reason,
            Some(PendingCancelReason::SupersededByProvider)
        );
        assert_eq!(
            PendingCancelReason::SupersededByProvider.as_str(),
            "superseded_by_provider"
        );
        assert_eq!(PendingStatus::Pending.as_str(), "pending");
    }

    #[test]
    fn pending_expires_and_is_not_replayed() {
        let pending =
            PendingMessage::new(1, 2, 3, 4, None, "body", None, at(100), at(200), 10).unwrap();
        let mut book = PendingBook::default();
        book.stage(pending, false, at(200));
        assert!(book.active_for_recipient(3, at(210)).is_empty());
        assert_eq!(book.get(1).unwrap().status, PendingStatus::Expired);
    }

    #[test]
    fn replay_is_ordered_and_has_original_time_prefix() {
        let first = PendingMessage::new(1, 1, 3, 4, None, "first", None, at(100), at(1_000), 3_600)
            .unwrap();
        let second =
            PendingMessage::new(2, 2, 3, 4, None, "second", None, at(200), at(1_000), 3_600)
                .unwrap();
        let mut book = PendingBook::default();
        book.stage(second, false, at(1_000));
        book.stage(first, false, at(1_000));
        let RecoveryAction::Replay(messages) = book.recovery_action(3, at(1_001)) else {
            panic!("必须待补发");
        };
        assert_eq!(
            messages
                .iter()
                .map(|message| message.id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        let offset = FixedOffset::east_opt(8 * 3600).unwrap();
        assert_eq!(
            delayed_body(messages[0].original_created_at, offset, "正文"),
            "延迟送达（原始时间：1970-01-01 08:01:40）\n正文"
        );
        assert!(book.mark_delivered(1, at(1_002)));
        assert!(!book.mark_delivered(1, at(1_003)));
    }

    #[test]
    fn recovery_confirms_only_without_active_pending() {
        let mut book = PendingBook::default();
        assert!(matches!(
            book.recovery_action(3, at(1_000)),
            RecoveryAction::Confirm
        ));
        let pending =
            PendingMessage::new(1, 1, 3, 4, None, "body", None, at(100), at(900), 3_600).unwrap();
        book.stage(pending, false, at(900));
        assert!(matches!(
            book.recovery_action(3, at(1_000)),
            RecoveryAction::Replay(_)
        ));
    }

    #[test]
    fn near_expiry_notice_is_deduplicated_per_token() {
        let stored = StoredContextToken::capture(&ContextToken::new("token"), None, at(0)).unwrap();
        let now = at(DEFAULT_TOKEN_TTL_SECONDS - DEFAULT_REMINDER_LEAD_SECONDS);
        let mut ledger = NoticeLedger::default();
        assert_eq!(
            near_expiry_reminder(
                &stored,
                TokenPolicy::default(),
                9,
                ReminderChannel::Wechat,
                now,
                &mut ledger
            ),
            Some(WECHAT_NEAR_EXPIRY_NOTICE)
        );
        assert_eq!(
            near_expiry_reminder(
                &stored,
                TokenPolicy::default(),
                9,
                ReminderChannel::Wechat,
                now,
                &mut ledger
            ),
            None
        );
        assert_eq!(
            near_expiry_reminder(
                &stored,
                TokenPolicy::default(),
                9,
                ReminderChannel::Qq,
                now,
                &mut ledger
            ),
            None
        );
        assert_eq!(ledger.len(), 1);
    }

    #[test]
    fn different_token_version_can_remind_again() {
        let first =
            StoredContextToken::capture(&ContextToken::new("token-1"), None, at(0)).unwrap();
        let second =
            StoredContextToken::capture(&ContextToken::new("token-2"), None, at(0)).unwrap();
        let now = at(DEFAULT_TOKEN_TTL_SECONDS - DEFAULT_REMINDER_LEAD_SECONDS);
        let mut ledger = NoticeLedger::default();
        assert!(
            near_expiry_reminder(
                &first,
                TokenPolicy::default(),
                9,
                ReminderChannel::Wechat,
                now,
                &mut ledger
            )
            .is_some()
        );
        assert!(
            near_expiry_reminder(
                &second,
                TokenPolicy::default(),
                9,
                ReminderChannel::Wechat,
                now,
                &mut ledger
            )
            .is_some()
        );
    }

    #[test]
    fn reminder_is_appended_only_to_real_body() {
        assert_eq!(
            append_reminder("业务消息正文", WECHAT_NEAR_EXPIRY_NOTICE),
            format!("业务消息正文\n\n{WECHAT_NEAR_EXPIRY_NOTICE}")
        );
        assert_eq!(
            append_reminder("", WECHAT_NEAR_EXPIRY_NOTICE),
            WECHAT_NEAR_EXPIRY_NOTICE
        );
    }

    #[test]
    fn recovery_confirmation_is_deduplicated() {
        let mut ledger = NoticeLedger::default();
        assert_eq!(
            recovery_confirmation(7, "hash", &mut ledger),
            Some(RECOVERY_CONFIRMATION)
        );
        assert_eq!(recovery_confirmation(7, "hash", &mut ledger), None);
        assert_eq!(
            notice_key(7, NoticeType::RecoveryConfirmed, "hash"),
            "7:recovery_confirmed:hash"
        );
    }

    #[test]
    fn keepalive_is_scheduled_and_never_refreshes_token() {
        let mut keepalive = KeepaliveReminder {
            enabled: true,
            interval_seconds: 60,
            last_sent_at: None,
        };
        assert!(keepalive.due(at(100)));
        keepalive.mark_sent(at(100));
        assert!(!keepalive.due(at(159)));
        assert!(keepalive.due(at(160)));
        assert_eq!(keepalive.text(), KEEPALIVE_NOTICE);
        assert!(keepalive.text().contains("回复微信机器人"));
    }
}
