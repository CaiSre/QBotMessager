//! 微信上下文提醒、保活与恢复确认的持久化协调。
//!
//! 时间、额度和保活共享 `pre_expiry` 资格；所有 token 级提醒都以
//! `recipient_binding_id + notice_type + token_hash` 作为唯一键，并通过数据库租约
//! 原子领取。逐条 QQ 转投提醒不进入本账本。

use std::future::Future;

use chrono::{DateTime, Duration, Utc};
use sqlx::MySqlPool;
use thiserror::Error;

use crate::db::queries;
use crate::services::wechat::quota::WechatQuotaPolicy;
use crate::services::wechat::token::{
    KEEPALIVE_NOTICE, NOTICE_CLAIM_LEASE_SECONDS, NoticeType, RECOVERY_CONFIRMATION,
    StoredContextToken, TokenError, TokenPolicy, WECHAT_PRE_EXPIRY_NOTICE, append_reminder,
    notice_key,
};

/// 微信提醒持久化错误。
#[derive(Debug, Error)]
pub enum NoticeError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 上下文策略或 token 元数据不可用。
    #[error(transparent)]
    Token(#[from] TokenError),
    /// 绑定、接收人或账号已删除。
    #[error("微信提醒目标不可用")]
    Unavailable,
}

/// 一次已领取的提前失效提醒。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreExpiryClaim {
    /// `delivery_notices` 主键。
    pub notice_id: i64,
    /// 微信绑定。
    pub recipient_binding_id: i64,
    /// 当前 token 版本哈希。
    pub token_hash: String,
    /// 正文后缀。
    pub body: &'static str,
}

/// 提醒或保活发送的结果分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeSendOutcome {
    /// provider 已确认送达。
    Delivered,
    /// provider 返回成功但无消息 ID。
    DeliveredUnconfirmed,
    /// 网络错误或 5xx，可重试。
    Retryable,
    /// provider 返回 `ret=-2`。
    ContextExpired,
    /// 不可重试失败。
    Failed,
}

/// 恢复确认处理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryNoticeOutcome {
    /// 已发送确认。
    Sent,
    /// 仍有活跃待补发，先不确认。
    Pending,
    /// 当前绑定没有待恢复状态。
    NotRequired,
    /// 当前 token 版本已经确认或正在确认。
    AlreadyConfirmed,
    /// 可重试失败，保留资格供后续重试。
    Retryable,
    /// 新 token 再次返回上下文过期。
    ContextExpired,
    /// 不可重试失败。
    Failed,
}

/// 已领取、等待发送的保活提醒。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepaliveClaim {
    /// 提醒主键。
    pub notice_id: i64,
    /// 逻辑接收人。
    pub recipient_id: i64,
    /// 微信绑定。
    pub recipient_binding_id: i64,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// 当前 token 版本哈希。
    pub token_hash: String,
    /// 提醒正文。
    pub body: &'static str,
}

/// 一轮保活提醒发送结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeepaliveReport {
    /// 成功发送数量。
    pub sent: usize,
    /// 可重试失败数量。
    pub retryable: usize,
    /// 不可重试失败数量。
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

    /// 领取当前绑定和 token 的 `pre_expiry` 资格。
    ///
    /// `allow_quota=false` 仅用于保活调度，要求时间窗口已到达；真实消息、待补发
    /// 和恢复确认允许时间或额度任一条件触发。
    #[allow(clippy::too_many_arguments)]
    pub async fn claim_pre_expiry(
        &self,
        recipient_binding_id: i64,
        quota_policy: WechatQuotaPolicy,
        delivery_id: Option<i64>,
        channel_id: Option<i64>,
        allow_quota: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<PreExpiryClaim>, NoticeError> {
        let Some(binding) =
            queries::recipient_bindings::find_by_id(&self.pool, recipient_binding_id).await?
        else {
            return Ok(None);
        };
        if binding.provider != "wechat_ilink"
            || binding.context_token_stale_at.is_some()
            || binding.context_token.is_none()
        {
            return Ok(None);
        }
        let (Some(hash), Some(captured_at)) = (
            binding.context_token_hash.clone(),
            binding.context_token_captured_at,
        ) else {
            return Ok(None);
        };
        let Some(recipient) =
            queries::recipients::find_by_id(&self.pool, binding.recipient_id).await?
        else {
            return Ok(None);
        };
        let Some(account) = queries::wechat_ilink_accounts::find_by_delivery_account_id(
            &self.pool,
            binding.delivery_account_id,
        )
        .await?
        else {
            return Ok(None);
        };
        let token_policy = TokenPolicy::new(
            i64::from(account.context_token_ttl_seconds),
            i64::from(account.context_token_remind_before_seconds),
        )?;
        let token = StoredContextToken::from_stored(
            binding.context_token.clone().unwrap_or_default(),
            hash.clone(),
            captured_at.and_utc(),
            binding.context_token_stale_at.map(|at| at.and_utc()),
        );
        let time_due = token.is_near_expiry(token_policy, now);
        let quota_due = allow_quota && quota_policy.quota_due(binding.context_token_send_count);
        if !time_due && !quota_due {
            return Ok(None);
        }

        let dedupe_key = notice_key(binding.id, NoticeType::PreExpiry, &hash);
        let lease_until = (now + Duration::seconds(NOTICE_CLAIM_LEASE_SECONDS)).naive_utc();
        let Some(notice_id) = queries::delivery_notices::claim_with_lease(
            &self.pool,
            &queries::delivery_notices::NewNotice {
                owner_user_id: recipient.owner_user_id,
                recipient_id: Some(binding.recipient_id),
                delivery_id,
                channel_id,
                recipient_binding_id: Some(binding.id),
                notice_type: NoticeType::PreExpiry.as_str(),
                dedupe_key: &dedupe_key,
                token_hash: Some(&hash),
                status: "pending",
                title: "微信上下文即将失效",
                body: WECHAT_PRE_EXPIRY_NOTICE,
                now: now.naive_utc(),
            },
            lease_until,
        )
        .await?
        else {
            return Ok(None);
        };
        Ok(Some(PreExpiryClaim {
            notice_id,
            recipient_binding_id: binding.id,
            token_hash: hash,
            body: WECHAT_PRE_EXPIRY_NOTICE,
        }))
    }

    /// 标记提醒已成功送达。
    pub async fn complete_pre_expiry(
        &self,
        claim: &PreExpiryClaim,
        now: DateTime<Utc>,
    ) -> Result<(), NoticeError> {
        queries::delivery_notices::mark_sent(&self.pool, claim.notice_id, now.naive_utc()).await?;
        Ok(())
    }

    /// 可重试发送未完成，释放领取资格。
    pub async fn release_pre_expiry(
        &self,
        claim: &PreExpiryClaim,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<(), NoticeError> {
        queries::delivery_notices::release_claim(
            &self.pool,
            claim.notice_id,
            reason,
            now.naive_utc(),
        )
        .await?;
        Ok(())
    }

    /// 不可重试失败或上下文过期，终结本次提醒资格。
    pub async fn fail_pre_expiry(
        &self,
        claim: &PreExpiryClaim,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<(), NoticeError> {
        queries::delivery_notices::mark_failed(
            &self.pool,
            claim.notice_id,
            reason,
            now.naive_utc(),
        )
        .await?;
        Ok(())
    }

    /// 发送成功后递增当前 token 版本计数。
    pub async fn record_success(
        &self,
        recipient_binding_id: i64,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<(), NoticeError> {
        queries::recipient_bindings::increment_context_token_send_count(
            &self.pool,
            recipient_binding_id,
            token_hash,
            now.naive_utc(),
        )
        .await?;
        Ok(())
    }

    /// 记录当前微信绑定需要在下一次入站后完成恢复确认。
    pub async fn mark_recovery_pending(
        &self,
        recipient_binding_id: i64,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<(), NoticeError> {
        queries::recipient_bindings::mark_context_recovery_pending(
            &self.pool,
            recipient_binding_id,
            token_hash,
            now.naive_utc(),
        )
        .await?;
        Ok(())
    }

    /// 完成待补发后清除恢复标记，不再额外发送确认。
    pub async fn clear_recovery_pending(
        &self,
        recipient_binding_id: i64,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<(), NoticeError> {
        queries::recipient_bindings::clear_context_recovery_pending(
            &self.pool,
            recipient_binding_id,
            token_hash,
            now.naive_utc(),
        )
        .await?;
        Ok(())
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
        Fut: Future<Output = NoticeSendOutcome>,
    {
        self.confirm_recovery_with_policy(
            recipient_binding_id,
            now,
            WechatQuotaPolicy::default(),
            send,
        )
        .await
    }

    /// 上下文恢复后发送一次确认，并使用指定额度策略。
    pub async fn confirm_recovery_with_policy<F, Fut>(
        &self,
        recipient_binding_id: i64,
        now: DateTime<Utc>,
        quota_policy: WechatQuotaPolicy,
        send: F,
    ) -> Result<RecoveryNoticeOutcome, NoticeError>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = NoticeSendOutcome>,
    {
        let Some(binding) =
            queries::recipient_bindings::find_by_id(&self.pool, recipient_binding_id).await?
        else {
            return Err(NoticeError::Unavailable);
        };
        if !binding.context_recovery_pending {
            return Ok(RecoveryNoticeOutcome::NotRequired);
        }
        if queries::wechat_pending::has_active_for_binding(
            &self.pool,
            recipient_binding_id,
            now.naive_utc(),
        )
        .await?
        {
            return Ok(RecoveryNoticeOutcome::Pending);
        }
        if binding.provider != "wechat_ilink"
            || binding.context_token.is_none()
            || binding.context_token_stale_at.is_some()
        {
            return Err(NoticeError::Unavailable);
        }
        let Some(hash) = binding.context_token_hash.clone() else {
            return Err(NoticeError::Unavailable);
        };
        let Some(recipient) =
            queries::recipients::find_by_id(&self.pool, binding.recipient_id).await?
        else {
            return Err(NoticeError::Unavailable);
        };

        let dedupe_key = notice_key(binding.id, NoticeType::RecoveryConfirmed, &hash);
        let lease_until = (now + Duration::seconds(NOTICE_CLAIM_LEASE_SECONDS)).naive_utc();
        let Some(notice_id) = queries::delivery_notices::claim_with_lease(
            &self.pool,
            &queries::delivery_notices::NewNotice {
                owner_user_id: recipient.owner_user_id,
                recipient_id: Some(binding.recipient_id),
                delivery_id: None,
                channel_id: None,
                recipient_binding_id: Some(binding.id),
                notice_type: NoticeType::RecoveryConfirmed.as_str(),
                dedupe_key: &dedupe_key,
                token_hash: Some(&hash),
                status: "pending",
                title: "微信上下文已恢复",
                body: RECOVERY_CONFIRMATION,
                now: now.naive_utc(),
            },
            lease_until,
        )
        .await?
        else {
            return Ok(RecoveryNoticeOutcome::AlreadyConfirmed);
        };

        let pre_expiry = match self
            .claim_pre_expiry(binding.id, quota_policy, None, None, true, now)
            .await
        {
            Ok(claim) => claim,
            Err(error) => {
                queries::delivery_notices::release_claim(
                    &self.pool,
                    notice_id,
                    "领取提前提醒资格失败",
                    now.naive_utc(),
                )
                .await?;
                return Err(error);
            }
        };
        let body = pre_expiry
            .as_ref()
            .map(|claim| append_reminder(RECOVERY_CONFIRMATION, claim.body))
            .unwrap_or_else(|| RECOVERY_CONFIRMATION.to_string());
        let outcome = send(body).await;
        match outcome {
            NoticeSendOutcome::Delivered | NoticeSendOutcome::DeliveredUnconfirmed => {
                queries::delivery_notices::mark_sent(&self.pool, notice_id, now.naive_utc())
                    .await?;
                if let Some(claim) = pre_expiry.as_ref() {
                    self.complete_pre_expiry(claim, now).await?;
                }
                self.record_success(binding.id, &hash, now).await?;
                self.clear_recovery_pending(binding.id, &hash, now).await?;
                Ok(RecoveryNoticeOutcome::Sent)
            }
            NoticeSendOutcome::Retryable => {
                queries::delivery_notices::release_claim(
                    &self.pool,
                    notice_id,
                    "恢复确认可重试失败",
                    now.naive_utc(),
                )
                .await?;
                if let Some(claim) = pre_expiry.as_ref() {
                    self.release_pre_expiry(claim, "恢复确认可重试失败", now)
                        .await?;
                }
                Ok(RecoveryNoticeOutcome::Retryable)
            }
            NoticeSendOutcome::ContextExpired => {
                queries::delivery_notices::mark_failed(
                    &self.pool,
                    notice_id,
                    "恢复确认遇到上下文过期",
                    now.naive_utc(),
                )
                .await?;
                if let Some(claim) = pre_expiry.as_ref() {
                    self.fail_pre_expiry(claim, "恢复确认遇到上下文过期", now)
                        .await?;
                }
                self.mark_recovery_pending(binding.id, &hash, now).await?;
                Ok(RecoveryNoticeOutcome::ContextExpired)
            }
            NoticeSendOutcome::Failed => {
                queries::delivery_notices::mark_failed(
                    &self.pool,
                    notice_id,
                    "恢复确认发送失败",
                    now.naive_utc(),
                )
                .await?;
                if let Some(claim) = pre_expiry.as_ref() {
                    self.fail_pre_expiry(claim, "恢复确认发送失败", now).await?;
                }
                Ok(RecoveryNoticeOutcome::Failed)
            }
        }
    }

    /// 领取已进入时间窗口、启用保活且尚未消费资格的微信绑定。
    pub async fn claim_due_keepalive(
        &self,
        now: DateTime<Utc>,
        limit: i64,
        quota_policy: WechatQuotaPolicy,
    ) -> Result<Vec<KeepaliveClaim>, NoticeError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let candidates =
            queries::recipients::list_due_keepalive(&self.pool, now.naive_utc(), limit).await?;
        let mut claims = Vec::new();
        for candidate in candidates {
            let Some(claim) = self
                .claim_pre_expiry(
                    candidate.recipient_binding_id,
                    quota_policy,
                    None,
                    None,
                    false,
                    now,
                )
                .await?
            else {
                continue;
            };
            claims.push(KeepaliveClaim {
                notice_id: claim.notice_id,
                recipient_id: candidate.recipient_id,
                recipient_binding_id: claim.recipient_binding_id,
                delivery_account_id: candidate.delivery_account_id,
                token_hash: claim.token_hash,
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
        quota_policy: WechatQuotaPolicy,
        mut send: F,
    ) -> Result<KeepaliveReport, NoticeError>
    where
        F: FnMut(KeepaliveClaim) -> Fut,
        Fut: Future<Output = NoticeSendOutcome>,
    {
        let mut report = KeepaliveReport::default();
        for claim in self.claim_due_keepalive(now, limit, quota_policy).await? {
            let pre_expiry_claim = PreExpiryClaim {
                notice_id: claim.notice_id,
                recipient_binding_id: claim.recipient_binding_id,
                token_hash: claim.token_hash.clone(),
                body: claim.body,
            };
            match send(claim).await {
                NoticeSendOutcome::Delivered | NoticeSendOutcome::DeliveredUnconfirmed => {
                    self.complete_pre_expiry(&pre_expiry_claim, now).await?;
                    self.record_success(
                        pre_expiry_claim.recipient_binding_id,
                        &pre_expiry_claim.token_hash,
                        now,
                    )
                    .await?;
                    report.sent += 1;
                }
                NoticeSendOutcome::Retryable => {
                    self.release_pre_expiry(&pre_expiry_claim, "保活提醒可重试失败", now)
                        .await?;
                    report.retryable += 1;
                }
                NoticeSendOutcome::ContextExpired => {
                    self.fail_pre_expiry(&pre_expiry_claim, "保活提醒遇到上下文过期", now)
                        .await?;
                    self.mark_recovery_pending(
                        pre_expiry_claim.recipient_binding_id,
                        &pre_expiry_claim.token_hash,
                        now,
                    )
                    .await?;
                    report.failed += 1;
                }
                NoticeSendOutcome::Failed => {
                    self.fail_pre_expiry(&pre_expiry_claim, "保活提醒发送失败", now)
                        .await?;
                    report.failed += 1;
                }
            }
        }
        Ok(report)
    }
}
