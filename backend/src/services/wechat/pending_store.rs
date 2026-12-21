//! 微信 `context_expired` 待补发的数据库状态机。
//!
//! 待补发只允许从 `pending` 进入 `replaying`，补发成功后进入 `delivered`；
//! 其他 provider 已送达、备用目标正在执行、窗口到期或显式取消都会终结或
//! 暂缓记录。恢复补发按 `original_created_at, id` 排序，并先重新检查主备状态。

use std::fmt;
use std::future::Future;

use chrono::{DateTime, Duration, FixedOffset, Utc};
use sqlx::MySqlPool;
use thiserror::Error;

use crate::crypto::{decrypt_secret, try_encrypt_secret};
use crate::db::queries;
use crate::services::wechat::notice_store::{
    MAX_NOTICE_ATTEMPTS, NOTICE_RETRY_DELAY_SECONDS, NoticeError, WechatNoticeService,
};
use crate::services::wechat::token::{
    PendingCancelReason, TokenError, append_reminder, delayed_body,
};

/// 原子领取后的租约；超时未完成由下一次恢复任务回收。
pub const REPLAY_LEASE_SECONDS: i64 = 5 * 60;

/// 待补发持久化错误。
#[derive(Debug, Error)]
pub enum PendingStoreError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 正文加解密或待补发窗口非法。
    #[error(transparent)]
    Token(#[from] TokenError),
    /// target 不存在或不属于微信接收人。
    #[error("待补发目标不存在或不属于微信接收人")]
    Unavailable,
}

/// 暂存结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingStageResult {
    /// 已写入或保持已有的待补发记录。
    Staged {
        /// 待补发主键。
        id: i64,
    },
    /// 同一逻辑接收人已由其他 provider 送达。
    SupersededByProvider,
    /// target 或已有记录已不可补发。
    Unavailable,
}

/// 已原子领取、等待发送的待补发。
#[derive(Clone, PartialEq, Eq)]
pub struct ClaimedPending {
    /// 待补发主键。
    pub id: i64,
    /// 逻辑 delivery。
    pub delivery_id: i64,
    /// 所属通道。
    pub channel_id: Option<i64>,
    /// 所属 leg。
    pub delivery_leg_id: i64,
    /// 原 target。
    pub delivery_leg_target_id: i64,
    /// 原始消息时间。
    pub original_created_at: DateTime<Utc>,
    /// 待补发窗口截止时间。
    pub expires_at: DateTime<Utc>,
    /// 已开始的补发尝试次数。
    pub replay_attempts: i32,
    body: String,
}

impl ClaimedPending {
    /// 解密后的待补发正文。
    pub fn body(&self) -> &str {
        &self.body
    }
}

impl fmt::Debug for ClaimedPending {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClaimedPending")
            .field("id", &self.id)
            .field("delivery_id", &self.delivery_id)
            .field("channel_id", &self.channel_id)
            .field("delivery_leg_id", &self.delivery_leg_id)
            .field("delivery_leg_target_id", &self.delivery_leg_target_id)
            .field("original_created_at", &self.original_created_at)
            .field("expires_at", &self.expires_at)
            .field("replay_attempts", &self.replay_attempts)
            .field("has_body", &!self.body.is_empty())
            .finish()
    }
}

/// 一次恢复补发请求；正文已附加原始时间前缀。
#[derive(Clone, PartialEq, Eq)]
pub struct PendingReplayRequest {
    /// 待补发主键。
    pub pending_id: i64,
    /// 逻辑 delivery。
    pub delivery_id: i64,
    /// 原 target。
    pub delivery_leg_target_id: i64,
    /// 发送正文。
    pub body: String,
}

impl fmt::Debug for PendingReplayRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingReplayRequest")
            .field("pending_id", &self.pending_id)
            .field("delivery_id", &self.delivery_id)
            .field("delivery_leg_target_id", &self.delivery_leg_target_id)
            .field("has_body", &!self.body.is_empty())
            .finish()
    }
}

/// mock 发送结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingReplayOutcome {
    /// provider 已确认送达。
    Delivered,
    /// provider 返回成功但没有消息 ID。
    DeliveredUnconfirmed,
    /// 临时失败；记录释放回 `pending`，等待下次恢复。
    Retryable,
    /// provider 返回 `ret=-2`；记录释放回 `pending`，等待下一次入站 token。
    ContextExpired,
    /// provider 返回 `ret=-14`；账号标记登录失效并停止本轮补发。
    LoginExpired,
    /// 不可重试失败；记录释放回 `pending`，停止本轮补发。
    Failed,
}

/// 一次恢复补发的统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingReplayReport {
    /// 已确认送达数量。
    pub delivered: usize,
    /// 未确认送达数量。
    pub unconfirmed: usize,
    /// 可重试或不可重试失败数量；失败后停止本轮补发。
    pub failed: usize,
    /// 当前 token 再次过期的数量；失败后停止本轮补发。
    pub context_expired: usize,
    /// 遇到登录失效的数量；失败后停止本轮补发。
    pub login_expired: usize,
}

/// 微信待补发存储服务。
#[derive(Clone)]
pub struct WechatPendingStore {
    pool: MySqlPool,
    secret_key: Option<String>,
}

impl WechatPendingStore {
    /// 创建服务。
    pub fn new(pool: MySqlPool, secret_key: Option<String>) -> Self {
        Self { pool, secret_key }
    }

    /// `context_expired` 时暂存正文；其他 provider 已送达则直接跳过。
    pub async fn stage_context_expired(
        &self,
        delivery_leg_target_id: i64,
        content: &str,
        now: DateTime<Utc>,
    ) -> Result<PendingStageResult, PendingStoreError> {
        let Some(context) =
            queries::wechat_pending::find_stage_context(&self.pool, delivery_leg_target_id).await?
        else {
            return Ok(PendingStageResult::Unavailable);
        };
        if context.pending_ttl_seconds <= 0 {
            return Err(TokenError::InvalidPendingWindow.into());
        }
        let (Some(recipient_id), Some(recipient_binding_id)) =
            (context.recipient_id, context.recipient_binding_id)
        else {
            return Ok(PendingStageResult::Unavailable);
        };
        let content = try_encrypt_secret(content, self.secret_key.as_deref())
            .map_err(|_| TokenError::Crypto)?;
        let now_naive = now.naive_utc();
        let mut transaction = self.pool.begin().await?;

        if queries::wechat_pending::other_provider_delivered(
            &mut *transaction,
            context.delivery_id,
            recipient_id,
        )
        .await?
        {
            queries::wechat_pending::cancel_superseded_for_delivery_recipient(
                &mut *transaction,
                context.delivery_id,
                recipient_id,
                now_naive,
            )
            .await?;
            transaction.commit().await?;
            return Ok(PendingStageResult::SupersededByProvider);
        }

        queries::wechat_pending::insert(
            &mut *transaction,
            &queries::wechat_pending::NewPending {
                delivery_id: context.delivery_id,
                delivery_leg_id: context.delivery_leg_id,
                delivery_leg_target_id,
                channel_id: context.channel_id,
                recipient_id: Some(recipient_id),
                recipient_binding_id: Some(recipient_binding_id),
                content: &content,
                original_created_at: context.original_created_at,
                expires_at: now_naive + Duration::seconds(i64::from(context.pending_ttl_seconds)),
                now: now_naive,
            },
        )
        .await?;
        let pending =
            queries::wechat_pending::find_by_target(&mut *transaction, delivery_leg_target_id)
                .await?
                .ok_or(PendingStoreError::Unavailable)?;
        transaction.commit().await?;

        match pending.status.as_str() {
            "pending" | "replaying" => Ok(PendingStageResult::Staged { id: pending.id }),
            _ => Ok(PendingStageResult::Unavailable),
        }
    }

    /// 其他 provider 成功后立即取消该逻辑接收人的待补发。
    pub async fn cancel_after_provider_success(
        &self,
        delivery_id: i64,
        recipient_id: i64,
        now: DateTime<Utc>,
    ) -> Result<u64, sqlx::Error> {
        queries::wechat_pending::cancel_superseded_for_delivery_recipient(
            &self.pool,
            delivery_id,
            recipient_id,
            now.naive_utc(),
        )
        .await
    }

    /// 微信主通道 target 送达后，取消同目标残留待补发与同逻辑目标的备用发送。
    pub async fn cancel_after_primary_success(
        &self,
        delivery_leg_target_id: i64,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        let Some(target) =
            queries::delivery_leg_targets::find_by_id(&self.pool, delivery_leg_target_id).await?
        else {
            return Ok(());
        };
        if !matches!(
            target.status.as_str(),
            "delivered" | "delivered_unconfirmed"
        ) {
            return Ok(());
        }
        let now = now.naive_utc();
        let mut transaction = self.pool.begin().await?;
        if let Some(pending) =
            queries::wechat_pending::find_by_target(&mut *transaction, delivery_leg_target_id)
                .await?
            && matches!(pending.status.as_str(), "pending" | "replaying")
        {
            queries::wechat_pending::cancel(
                &mut *transaction,
                pending.id,
                "primary_delivered",
                now,
            )
            .await?;
        }
        queries::delivery_leg_targets::cancel_superseded_fallback_for_primary_target(
            &mut *transaction,
            delivery_leg_target_id,
            now,
        )
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// 把所有到期待补发标记为过期。
    pub async fn expire_due(&self, now: DateTime<Utc>) -> Result<Vec<i64>, sqlx::Error> {
        let now = now.naive_utc();
        let stale_before = now - Duration::seconds(REPLAY_LEASE_SECONDS);
        let mut transaction = self.pool.begin().await?;
        queries::wechat_pending::release_stale_replaying(&mut *transaction, stale_before, now)
            .await?;
        let delivery_ids =
            queries::wechat_pending::delivery_ids_needing_expire(&mut *transaction, now).await?;
        if delivery_ids.is_empty() {
            transaction.commit().await?;
            return Ok(delivery_ids);
        }
        queries::wechat_pending::expire_due_targets(&mut *transaction, now).await?;
        queries::wechat_pending::expire_due(&mut *transaction, now).await?;
        transaction.commit().await?;
        Ok(delivery_ids)
    }

    /// 显式取消一条待补发。
    pub async fn cancel(
        &self,
        pending_id: i64,
        reason: PendingCancelReason,
        now: DateTime<Utc>,
    ) -> Result<u64, sqlx::Error> {
        queries::wechat_pending::cancel(&self.pool, pending_id, reason.as_str(), now.naive_utc())
            .await
    }

    /// 原子领取某个绑定下最早的一条待补发。
    pub async fn claim_next_for_binding(
        &self,
        recipient_binding_id: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<ClaimedPending>, PendingStoreError> {
        let now_naive = now.naive_utc();
        let stale_before = now_naive - Duration::seconds(REPLAY_LEASE_SECONDS);
        let mut transaction = self.pool.begin().await?;
        if queries::recipient_bindings::lock_by_id(&mut *transaction, recipient_binding_id)
            .await?
            .is_none()
        {
            transaction.commit().await?;
            return Ok(None);
        }
        queries::wechat_pending::release_stale_replaying_for_binding(
            &mut *transaction,
            recipient_binding_id,
            stale_before,
            now_naive,
        )
        .await?;
        queries::wechat_pending::expire_due_for_binding(
            &mut *transaction,
            recipient_binding_id,
            now_naive,
        )
        .await?;
        queries::wechat_pending::cancel_superseded_for_binding(
            &mut *transaction,
            recipient_binding_id,
            now_naive,
        )
        .await?;
        loop {
            let Some(pending) = queries::wechat_pending::next_pending_for_binding_for_update(
                &mut *transaction,
                recipient_binding_id,
                now_naive,
            )
            .await?
            else {
                transaction.commit().await?;
                return Ok(None);
            };

            if let Some(primary) = queries::delivery_leg_targets::find_by_id_for_update(
                &mut *transaction,
                pending.delivery_leg_target_id,
            )
            .await?
            {
                let fallback_statuses =
                    queries::delivery_leg_targets::list_failover_fallback_statuses_for_primary_target(
                        &mut *transaction,
                        primary.delivery_id,
                        primary.channel_target_id,
                        primary.recipient_id,
                    )
                    .await?;
                let already_delivered = matches!(
                    primary.status.as_str(),
                    "delivered" | "delivered_unconfirmed"
                ) || fallback_statuses
                    .iter()
                    .any(|status| matches!(status.as_str(), "delivered" | "delivered_unconfirmed"));
                if already_delivered || !matches!(primary.status.as_str(), "pending" | "running") {
                    queries::wechat_pending::cancel(
                        &mut *transaction,
                        pending.id,
                        "superseded_by_provider",
                        now_naive,
                    )
                    .await?;
                    continue;
                }
                if fallback_statuses.iter().any(|status| status == "running") {
                    transaction.commit().await?;
                    return Ok(None);
                }
            }

            let body = decrypt_secret(&pending.content, self.secret_key.as_deref())
                .map_err(|_| TokenError::Crypto)?;
            let claimed =
                queries::wechat_pending::mark_replaying(&mut *transaction, pending.id, now_naive)
                    .await?;
            if claimed != 1 {
                transaction.rollback().await?;
                return Ok(None);
            }
            transaction.commit().await?;
            return Ok(Some(ClaimedPending {
                id: pending.id,
                delivery_id: pending.delivery_id,
                channel_id: pending.channel_id,
                delivery_leg_id: pending.delivery_leg_id,
                delivery_leg_target_id: pending.delivery_leg_target_id,
                original_created_at: pending.original_created_at.and_utc(),
                expires_at: pending.expires_at.and_utc(),
                replay_attempts: pending.replay_attempts,
                body,
            }));
        }
    }

    /// 按原始时间顺序补发，直到无消息、窗口过期或遇到临时失败。
    pub async fn replay_for_binding<F, Fut>(
        &self,
        recipient_binding_id: i64,
        now: DateTime<Utc>,
        timezone: FixedOffset,
        send: F,
    ) -> Result<PendingReplayReport, PendingStoreError>
    where
        F: FnMut(PendingReplayRequest) -> Fut,
        Fut: Future<Output = PendingReplayOutcome>,
    {
        self.replay_for_binding_with_policy(
            recipient_binding_id,
            now,
            timezone,
            crate::services::wechat::WechatQuotaPolicy::default(),
            send,
        )
        .await
    }

    /// 按原始时间顺序补发，并使用指定额度策略。
    pub async fn replay_for_binding_with_policy<F, Fut>(
        &self,
        recipient_binding_id: i64,
        now: DateTime<Utc>,
        timezone: FixedOffset,
        quota_policy: crate::services::wechat::WechatQuotaPolicy,
        mut send: F,
    ) -> Result<PendingReplayReport, PendingStoreError>
    where
        F: FnMut(PendingReplayRequest) -> Fut,
        Fut: Future<Output = PendingReplayOutcome>,
    {
        let mut report = PendingReplayReport::default();
        let mut affected_deliveries = std::collections::HashSet::new();
        let notices = WechatNoticeService::new(self.pool.clone());
        while let Some(pending) = self
            .claim_next_for_binding(recipient_binding_id, now)
            .await?
        {
            let Some(binding) =
                queries::recipient_bindings::find_by_id(&self.pool, recipient_binding_id).await?
            else {
                queries::wechat_pending::release_replaying(&self.pool, pending.id, now.naive_utc())
                    .await?;
                report.failed += 1;
                break;
            };
            let Some(recipient) =
                queries::recipients::find_by_id(&self.pool, binding.recipient_id).await?
            else {
                queries::wechat_pending::release_replaying(&self.pool, pending.id, now.naive_utc())
                    .await?;
                report.failed += 1;
                break;
            };
            if !recipient.enabled {
                queries::wechat_pending::release_replaying(&self.pool, pending.id, now.naive_utc())
                    .await?;
                report.failed += 1;
                break;
            }
            let Some(account) =
                queries::delivery_accounts::find_by_id(&self.pool, binding.delivery_account_id)
                    .await?
            else {
                queries::wechat_pending::release_replaying(&self.pool, pending.id, now.naive_utc())
                    .await?;
                report.failed += 1;
                break;
            };
            if !account.enabled || account.provider != "wechat_ilink" {
                queries::wechat_pending::release_replaying(&self.pool, pending.id, now.naive_utc())
                    .await?;
                report.failed += 1;
                break;
            }
            let Some(token_hash) = binding
                .context_token_hash
                .clone()
                .filter(|hash| !hash.trim().is_empty())
            else {
                queries::wechat_pending::release_replaying(&self.pool, pending.id, now.naive_utc())
                    .await?;
                report.failed += 1;
                break;
            };
            if binding.provider != "wechat_ilink"
                || binding.context_token.is_none()
                || binding.context_token_stale_at.is_some()
            {
                queries::wechat_pending::release_replaying(&self.pool, pending.id, now.naive_utc())
                    .await?;
                report.failed += 1;
                break;
            }
            let pre_expiry = match notices
                .claim_pre_expiry(
                    binding.id,
                    quota_policy,
                    Some(pending.delivery_id),
                    pending.channel_id,
                    true,
                    now,
                )
                .await
            {
                Ok(claim) => claim,
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        binding_id = binding.id,
                        "领取微信补发提醒资格失败，按无提醒补发"
                    );
                    None
                }
            };
            let delayed = delayed_body(pending.original_created_at, timezone, pending.body());
            let body = pre_expiry
                .as_ref()
                .map(|claim| append_reminder(&delayed, claim.body))
                .unwrap_or(delayed);
            let outcome = send(PendingReplayRequest {
                pending_id: pending.id,
                delivery_id: pending.delivery_id,
                delivery_leg_target_id: pending.delivery_leg_target_id,
                body: body.clone(),
            })
            .await;
            match outcome {
                PendingReplayOutcome::Delivered => {
                    let now_naive = now.naive_utc();
                    let mut transaction = self.pool.begin().await?;
                    queries::wechat_pending::mark_delivered(
                        &mut *transaction,
                        pending.id,
                        now_naive,
                    )
                    .await?;
                    queries::delivery_leg_targets::update_result(
                        &mut *transaction,
                        pending.delivery_leg_target_id,
                        "delivered",
                        None,
                        None,
                        0.0,
                        None,
                        Some(now_naive),
                        Some(now_naive),
                        now_naive,
                    )
                    .await?;
                    queries::delivery_leg_targets::cancel_superseded_fallback_for_primary_target(
                        &mut *transaction,
                        pending.delivery_leg_target_id,
                        now_naive,
                    )
                    .await?;
                    transaction.commit().await?;
                    if let Some(claim) = pre_expiry.as_ref() {
                        notices
                            .complete_pre_expiry(claim, now)
                            .await
                            .map_err(notice_error)?;
                    }
                    notices
                        .record_success(binding.id, &token_hash, now)
                        .await
                        .map_err(notice_error)?;
                    affected_deliveries.insert(pending.delivery_id);
                    report.delivered += 1;
                }
                PendingReplayOutcome::DeliveredUnconfirmed => {
                    let now_naive = now.naive_utc();
                    let mut transaction = self.pool.begin().await?;
                    queries::wechat_pending::mark_delivered(
                        &mut *transaction,
                        pending.id,
                        now_naive,
                    )
                    .await?;
                    queries::delivery_leg_targets::update_result(
                        &mut *transaction,
                        pending.delivery_leg_target_id,
                        "delivered_unconfirmed",
                        None,
                        None,
                        0.0,
                        None,
                        Some(now_naive),
                        Some(now_naive),
                        now_naive,
                    )
                    .await?;
                    queries::delivery_leg_targets::cancel_superseded_fallback_for_primary_target(
                        &mut *transaction,
                        pending.delivery_leg_target_id,
                        now_naive,
                    )
                    .await?;
                    transaction.commit().await?;
                    if let Some(claim) = pre_expiry.as_ref() {
                        notices
                            .complete_pre_expiry(claim, now)
                            .await
                            .map_err(notice_error)?;
                    }
                    notices
                        .record_success(binding.id, &token_hash, now)
                        .await
                        .map_err(notice_error)?;
                    affected_deliveries.insert(pending.delivery_id);
                    report.unconfirmed += 1;
                }
                PendingReplayOutcome::Retryable => {
                    // `replay_attempts` 是领取前的次数，本次领取已由 SQL 加一；
                    // 按“首次 + 最多两次重试”判定是否耗尽。
                    let current_attempt = pending.replay_attempts.saturating_add(1);
                    let next_retry_at = if current_attempt >= MAX_NOTICE_ATTEMPTS {
                        // 次数耗尽后不再自动重领，保留 pending 直到窗口自然到期。
                        pending.expires_at.naive_utc()
                    } else {
                        (now + Duration::seconds(NOTICE_RETRY_DELAY_SECONDS)).naive_utc()
                    };
                    queries::wechat_pending::schedule_replay_retry(
                        &self.pool,
                        pending.id,
                        next_retry_at,
                        now.naive_utc(),
                    )
                    .await?;
                    if let Some(claim) = pre_expiry.as_ref() {
                        notices
                            .release_pre_expiry(claim, "补发可重试失败", now)
                            .await
                            .map_err(notice_error)?;
                    }
                    report.failed += 1;
                    break;
                }
                PendingReplayOutcome::ContextExpired => {
                    queries::wechat_pending::release_replaying(
                        &self.pool,
                        pending.id,
                        now.naive_utc(),
                    )
                    .await?;
                    if let Some(claim) = pre_expiry.as_ref() {
                        notices
                            .fail_pre_expiry(claim, "补发遇到上下文过期", now)
                            .await
                            .map_err(notice_error)?;
                    }
                    notices
                        .mark_recovery_pending(binding.id, &token_hash, now)
                        .await
                        .map_err(notice_error)?;
                    report.context_expired += 1;
                    break;
                }
                PendingReplayOutcome::LoginExpired => {
                    queries::wechat_ilink_accounts::mark_login_expired(
                        &self.pool,
                        binding.delivery_account_id,
                        now.naive_utc(),
                    )
                    .await?;
                    queries::wechat_pending::release_replaying(
                        &self.pool,
                        pending.id,
                        now.naive_utc(),
                    )
                    .await?;
                    if let Some(claim) = pre_expiry.as_ref() {
                        notices
                            .fail_pre_expiry(claim, "补发遇到登录失效", now)
                            .await
                            .map_err(notice_error)?;
                    }
                    report.failed += 1;
                    report.login_expired += 1;
                    break;
                }
                PendingReplayOutcome::Failed => {
                    queries::wechat_pending::release_replaying(
                        &self.pool,
                        pending.id,
                        now.naive_utc(),
                    )
                    .await?;
                    if let Some(claim) = pre_expiry.as_ref() {
                        notices
                            .fail_pre_expiry(claim, "补发发送失败", now)
                            .await
                            .map_err(notice_error)?;
                    }
                    report.failed += 1;
                    break;
                }
            }
        }
        for delivery_id in affected_deliveries {
            crate::services::delivery::runner::aggregate_delivery(&self.pool, delivery_id).await?;
        }
        Ok(report)
    }
}

fn notice_error(error: NoticeError) -> PendingStoreError {
    match error {
        NoticeError::Database(error) => PendingStoreError::Database(error),
        NoticeError::Token(error) => PendingStoreError::Token(error),
        NoticeError::Unavailable => PendingStoreError::Unavailable,
    }
}
