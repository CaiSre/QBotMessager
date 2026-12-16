//! 微信临近失效提醒、恢复确认与保活提醒的数据库去重。
//!
//! 所有提醒都以 [`notice_key`] 作为 `delivery_notices.dedupe_key`，同一
//! `recipient_id + notice_type + token_hash` 只允许成功领取一次。临近失效提醒
//! 只附加在真实业务正文后，不会单独发送；恢复确认与保活提醒会落库后由发送
//! 调用方更新最终状态。

use std::collections::HashSet;
use std::future::Future;

use chrono::{DateTime, Utc};
use sqlx::MySqlPool;
use thiserror::Error;

use crate::db::queries;
use crate::services::wechat::token::{
    KEEPALIVE_NOTICE, NoticeType, RECOVERY_CONFIRMATION, ReminderChannel, StoredContextToken,
    TokenError, TokenPolicy, append_reminder, near_expiry_text, notice_key,
};

/// 临近失效提醒已附加到真实消息正文。
pub const NEAR_EXPIRY_STATUS_ATTACHED: &str = "attached";
/// 提醒等待发送。
pub const NOTICE_STATUS_PENDING: &str = "pending";

/// 微信提醒持久化错误。
#[derive(Debug, Error)]
pub enum NoticeError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 上下文策略或 token 元数据不可用。
    #[error(transparent)]
    Token(#[from] TokenError),
    /// 绑定或接收人已删除。
    #[error("微信提醒目标不可用")]
    Unavailable,
}

/// 恢复确认结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryNoticeOutcome {
    /// 已发送确认。
    Sent,
    /// 仍有活跃待补发，先不确认。
    Pending,
    /// 当前 token 版本已经确认过。
    AlreadyConfirmed,
    /// 发送失败，已记录失败状态。
    Failed,
}

/// 已领取、等待发送的保活提醒。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepaliveClaim {
    /// 提醒主键。
    pub notice_id: i64,
    /// 逻辑接收人。
    pub recipient_id: i64,
    /// 微信绑定。
    pub recipient_binding_id: i64,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// 提醒正文。
    pub body: &'static str,
}

/// 一轮保活提醒发送结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeepaliveReport {
    /// 成功发送数量。
    pub sent: usize,
    /// 发送失败数量。
    pub failed: usize,
}

/// 微信提醒服务。
#[derive(Clone)]
pub struct WechatNoticeService {
    pool: MySqlPool,
}

impl WechatNoticeService {
    /// 创建服务。
    pub fn new(pool: MySqlPool) -> Self {
        Self { pool }
    }

    /// 为真实业务正文附加临近失效提醒；每个 token 版本最多一次。
    ///
    /// 微信 target 使用自身绑定；QQ target 使用同一通道微信目的账号下该接收人
    /// 的绑定。单微信且没有真实消息时不会调用本方法。
    pub async fn append_near_expiry(
        &self,
        delivery_leg_target_id: i64,
        body: &str,
        now: DateTime<Utc>,
    ) -> Result<String, NoticeError> {
        let Some(context) =
            queries::wechat_notices::find_reminder_context(&self.pool, delivery_leg_target_id)
                .await?
        else {
            return Ok(body.to_string());
        };
        let Some(binding) =
            queries::recipient_bindings::find_by_id(&self.pool, context.recipient_binding_id)
                .await?
        else {
            return Ok(body.to_string());
        };
        let Some(hash) = binding.context_token_hash.as_deref() else {
            return Ok(body.to_string());
        };
        let (Some(cipher), Some(captured_at)) = (
            binding.context_token.clone(),
            binding.context_token_captured_at,
        ) else {
            return Ok(body.to_string());
        };
        let Some(account) = queries::wechat_ilink_accounts::find_by_delivery_account_id(
            &self.pool,
            binding.delivery_account_id,
        )
        .await?
        else {
            return Ok(body.to_string());
        };
        let policy = TokenPolicy::new(
            i64::from(account.context_token_ttl_seconds),
            i64::from(account.context_token_remind_before_seconds),
        )?;
        let token = StoredContextToken::from_stored(
            cipher,
            hash.to_string(),
            captured_at.and_utc(),
            binding.context_token_stale_at.map(|at| at.and_utc()),
        );
        let channel = match context.target_provider.as_str() {
            "wechat_ilink" => ReminderChannel::Wechat,
            "qq" => ReminderChannel::Qq,
            _ => return Ok(body.to_string()),
        };
        let Some(reminder) = near_expiry_text(&token, policy, channel, now) else {
            return Ok(body.to_string());
        };
        let claimed = queries::delivery_notices::claim(
            &self.pool,
            &queries::delivery_notices::NewNotice {
                owner_user_id: context.owner_user_id,
                recipient_id: Some(context.recipient_id),
                delivery_id: Some(context.delivery_id),
                channel_id: context.channel_id,
                recipient_binding_id: Some(binding.id),
                notice_type: NoticeType::NearExpiry.as_str(),
                dedupe_key: &notice_key(context.recipient_id, NoticeType::NearExpiry, hash),
                token_hash: Some(hash),
                status: NEAR_EXPIRY_STATUS_ATTACHED,
                title: "微信上下文临近失效",
                body: reminder,
                now: now.naive_utc(),
            },
        )
        .await?;
        if claimed.is_none() {
            return Ok(body.to_string());
        }
        Ok(append_reminder(body, reminder))
    }

    /// 上下文恢复后发送一次确认；存在活跃待补发时优先补发。
    pub async fn confirm_recovery<F, Fut>(
        &self,
        recipient_binding_id: i64,
        now: DateTime<Utc>,
        send: F,
    ) -> Result<RecoveryNoticeOutcome, NoticeError>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<(), ()>>,
    {
        self.confirm_recovery_with_policy(
            recipient_binding_id,
            now,
            crate::services::wechat::WechatQuotaPolicy::default(),
            send,
        )
        .await
    }

    /// 上下文恢复后发送一次确认，并使用指定额度策略。
    pub async fn confirm_recovery_with_policy<F, Fut>(
        &self,
        recipient_binding_id: i64,
        now: DateTime<Utc>,
        quota_policy: crate::services::wechat::WechatQuotaPolicy,
        send: F,
    ) -> Result<RecoveryNoticeOutcome, NoticeError>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<(), ()>>,
    {
        if queries::wechat_pending::has_active_for_binding(
            &self.pool,
            recipient_binding_id,
            now.naive_utc(),
        )
        .await?
        {
            return Ok(RecoveryNoticeOutcome::Pending);
        }
        let Some(binding) =
            queries::recipient_bindings::find_by_id(&self.pool, recipient_binding_id).await?
        else {
            return Err(NoticeError::Unavailable);
        };
        if binding.provider != "wechat_ilink"
            || binding.context_token.is_none()
            || binding.context_token_stale_at.is_some()
        {
            return Err(NoticeError::Unavailable);
        }
        let Some(hash) = binding.context_token_hash.as_deref() else {
            return Err(NoticeError::Unavailable);
        };
        let Some(recipient) =
            queries::recipients::find_by_id(&self.pool, binding.recipient_id).await?
        else {
            return Err(NoticeError::Unavailable);
        };
        let quota = crate::services::wechat::prepare_with_policy(
            &self.pool,
            recipient_binding_id,
            quota_policy,
        )
        .await?;
        let body = quota
            .as_ref()
            .map(|context| {
                crate::services::wechat::append_reminder_if_due(RECOVERY_CONFIRMATION, context)
            })
            .unwrap_or_else(|| RECOVERY_CONFIRMATION.to_string());
        let Some(notice_id) = queries::delivery_notices::claim(
            &self.pool,
            &queries::delivery_notices::NewNotice {
                owner_user_id: recipient.owner_user_id,
                recipient_id: Some(binding.recipient_id),
                delivery_id: None,
                channel_id: None,
                recipient_binding_id: Some(binding.id),
                notice_type: NoticeType::RecoveryConfirmed.as_str(),
                dedupe_key: &notice_key(binding.recipient_id, NoticeType::RecoveryConfirmed, hash),
                token_hash: Some(hash),
                status: NOTICE_STATUS_PENDING,
                title: "微信上下文已恢复",
                body: &body,
                now: now.naive_utc(),
            },
        )
        .await?
        else {
            return Ok(RecoveryNoticeOutcome::AlreadyConfirmed);
        };
        match send(body).await {
            Ok(()) => {
                if let Some(quota) = quota.as_ref() {
                    crate::services::wechat::record_success(&self.pool, quota, now).await?;
                }
                queries::delivery_notices::mark_sent(&self.pool, notice_id, now.naive_utc())
                    .await?;
                Ok(RecoveryNoticeOutcome::Sent)
            }
            Err(()) => {
                queries::delivery_notices::mark_failed(
                    &self.pool,
                    notice_id,
                    "恢复确认发送失败",
                    now.naive_utc(),
                )
                .await?;
                Ok(RecoveryNoticeOutcome::Failed)
            }
        }
    }

    /// 领取已到保活间隔的接收人提醒；每个接收人本轮最多领取一条。
    pub async fn claim_due_keepalive(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<KeepaliveClaim>, NoticeError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let candidates =
            queries::recipients::list_due_keepalive(&self.pool, now.naive_utc(), limit).await?;
        let mut recipients = HashSet::new();
        let mut claims = Vec::new();
        for candidate in candidates {
            if !recipients.insert(candidate.recipient_id) {
                continue;
            }
            let Some(notice_id) = queries::delivery_notices::claim(
                &self.pool,
                &queries::delivery_notices::NewNotice {
                    owner_user_id: candidate.owner_user_id,
                    recipient_id: Some(candidate.recipient_id),
                    delivery_id: None,
                    channel_id: None,
                    recipient_binding_id: Some(candidate.recipient_binding_id),
                    notice_type: NoticeType::Keepalive.as_str(),
                    dedupe_key: &notice_key(
                        candidate.recipient_id,
                        NoticeType::Keepalive,
                        &candidate.context_token_hash,
                    ),
                    token_hash: Some(&candidate.context_token_hash),
                    status: NOTICE_STATUS_PENDING,
                    title: "微信推送保活提醒",
                    body: KEEPALIVE_NOTICE,
                    now: now.naive_utc(),
                },
            )
            .await?
            else {
                continue;
            };
            claims.push(KeepaliveClaim {
                notice_id,
                recipient_id: candidate.recipient_id,
                recipient_binding_id: candidate.recipient_binding_id,
                delivery_account_id: candidate.delivery_account_id,
                body: KEEPALIVE_NOTICE,
            });
        }
        Ok(claims)
    }

    /// 领取并发送到期的保活提醒，逐个回写最终状态。
    pub async fn send_due_keepalive<F, Fut>(
        &self,
        now: DateTime<Utc>,
        limit: i64,
        mut send: F,
    ) -> Result<KeepaliveReport, NoticeError>
    where
        F: FnMut(KeepaliveClaim) -> Fut,
        Fut: Future<Output = Result<(), ()>>,
    {
        let mut report = KeepaliveReport::default();
        for claim in self.claim_due_keepalive(now, limit).await? {
            match send(claim).await {
                Ok(()) => {
                    queries::delivery_notices::mark_sent(
                        &self.pool,
                        claim.notice_id,
                        now.naive_utc(),
                    )
                    .await?;
                    report.sent += 1;
                }
                Err(()) => {
                    queries::delivery_notices::mark_failed(
                        &self.pool,
                        claim.notice_id,
                        "保活提醒发送失败",
                        now.naive_utc(),
                    )
                    .await?;
                    report.failed += 1;
                }
            }
        }
        Ok(report)
    }
}
