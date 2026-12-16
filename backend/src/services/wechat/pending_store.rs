//! 微信 `context_expired` 待补发的数据库状态机。
//!
//! 待补发只允许从 `pending` 进入 `replaying`，补发成功后进入 `delivered`；
//! 其他 provider 已送达、窗口到期或显式取消都会终结记录。恢复补发按
//! `original_created_at, id` 排序，并先重新检查其他 provider 是否已送达。

use std::fmt;
use std::future::Future;

use chrono::{DateTime, Duration, FixedOffset, Utc};
use sqlx::MySqlPool;
use thiserror::Error;

use crate::crypto::{decrypt_secret, try_encrypt_secret};
use crate::db::queries;
use crate::services::wechat::token::{PendingCancelReason, TokenError, delayed_body};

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
    /// 所属 leg。
    pub delivery_leg_id: i64,
    /// 原 target。
    pub delivery_leg_target_id: i64,
    /// 原始消息时间。
    pub original_created_at: DateTime<Utc>,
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
            .field("delivery_leg_id", &self.delivery_leg_id)
            .field("delivery_leg_target_id", &self.delivery_leg_target_id)
            .field("original_created_at", &self.original_created_at)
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
    Failed,
}

/// 一次恢复补发的统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingReplayReport {
    /// 已确认送达数量。
    pub delivered: usize,
    /// 未确认送达数量。
    pub unconfirmed: usize,
    /// 临时失败数量；失败后停止本轮补发。
    pub failed: usize,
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

    /// 把所有到期待补发标记为过期。
    pub async fn expire_due(&self, now: DateTime<Utc>) -> Result<u64, sqlx::Error> {
        queries::wechat_pending::expire_due(&self.pool, now.naive_utc()).await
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
        Ok(Some(ClaimedPending {
            id: pending.id,
            delivery_id: pending.delivery_id,
            delivery_leg_id: pending.delivery_leg_id,
            delivery_leg_target_id: pending.delivery_leg_target_id,
            original_created_at: pending.original_created_at.and_utc(),
            body,
        }))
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
        while let Some(pending) = self
            .claim_next_for_binding(recipient_binding_id, now)
            .await?
        {
            let body = delayed_body(pending.original_created_at, timezone, pending.body());
            let quota = crate::services::wechat::prepare_with_policy(
                &self.pool,
                recipient_binding_id,
                quota_policy,
            )
            .await?;
            let body = quota
                .as_ref()
                .map(|context| crate::services::wechat::append_reminder_if_due(&body, context))
                .unwrap_or(body);
            let outcome = send(PendingReplayRequest {
                pending_id: pending.id,
                delivery_id: pending.delivery_id,
                delivery_leg_target_id: pending.delivery_leg_target_id,
                body: body.clone(),
            })
            .await;
            match outcome {
                PendingReplayOutcome::Delivered => {
                    queries::wechat_pending::mark_delivered(
                        &self.pool,
                        pending.id,
                        now.naive_utc(),
                    )
                    .await?;
                    if let Some(quota) = quota.as_ref() {
                        crate::services::wechat::record_success(&self.pool, quota, now).await?;
                    }
                    report.delivered += 1;
                }
                PendingReplayOutcome::DeliveredUnconfirmed => {
                    queries::wechat_pending::mark_delivered(
                        &self.pool,
                        pending.id,
                        now.naive_utc(),
                    )
                    .await?;
                    if let Some(quota) = quota.as_ref() {
                        crate::services::wechat::record_success(&self.pool, quota, now).await?;
                    }
                    report.unconfirmed += 1;
                }
                PendingReplayOutcome::Failed => {
                    queries::wechat_pending::release_replaying(
                        &self.pool,
                        pending.id,
                        now.naive_utc(),
                    )
                    .await?;
                    report.failed += 1;
                    break;
                }
            }
        }
        Ok(report)
    }
}
