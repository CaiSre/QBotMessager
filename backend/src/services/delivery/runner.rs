//! worker 侧 delivery leg 执行。
//!
//! 执行前重新加载账号、通道、绑定与 target 快照；执行中只用 target 级幂等
//! 守卫跳过已成功目标；每个 target 完成后在事务内重算 delivery/leg 汇总。

use std::collections::HashMap;

use chrono::Utc;
use sqlx::MySqlPool;

use crate::crypto::decrypt_secret;
use crate::db::models::{
    Delivery, DeliveryAccount, DeliveryLeg, DeliveryLegTarget, Recipient, RecipientBinding,
};
use crate::db::queries;
use crate::db::queries::delivery_leg_targets::FallbackSendClaim;
use crate::services::delivery::domain::{
    AccountSnapshot, BindingSnapshot, ChannelMode, ChannelSnapshot, ChannelTargetSnapshot,
    DeliveryState, DeliverySummary, LegRole, Provider, TargetKind, TargetProvider,
    TargetResultSnapshot, TargetStatus, select_fallback_targets, summarize_delivery,
};
use crate::services::delivery::execution::{LegTargetResult, execute_leg_targets};
use crate::services::delivery::job::DeliveryLegJob;
use crate::services::delivery::provider::{ProviderFailureKind, ProviderSendOutcome};
use crate::services::delivery::snapshot::DeliveryFallbackSnapshot;
use crate::services::push::{ContentPreview, send_qq_target, send_wechat_target};
use crate::services::qq::QqTarget;
use crate::services::queue::{JOB_EXPIRES_SECONDS, JOB_RETRIES};
use crate::services::wechat::{
    ApiBase, BotCredentials, BotToken, ClientSettings, PendingStoreError, REPLAY_LEASE_SECONDS,
    UserId, WechatClient, WechatNoticeService, WechatPendingStore,
};
use crate::state::AppState;

const FALLBACK_SUPERSEDED_CODE: &str = "primary_delivered";
const FALLBACK_PRIMARY_REPLAYING_CODE: &str = "primary_replaying";

/// leg 执行错误；数据库错误按可重试处理。
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// 数据库操作失败。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 本地不变量不成立。
    #[error("{0}")]
    Internal(String),
}

/// 一次 leg 执行的汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LegRunOutcome {
    /// 逻辑 target 总数。
    pub total: i32,
    /// 已送达逻辑 target 数。
    pub delivered: i32,
    /// 终态失败逻辑 target 数。
    pub failed: i32,
    /// 未完成逻辑 target 数。
    pub pending: i32,
    /// 是否存在可重试失败。
    pub any_retryable: bool,
    /// 是否遇到微信登录失效。
    pub login_expired: bool,
}

impl LegRunOutcome {
    /// 是否至少一个 target 送达。
    pub fn any_success(&self) -> bool {
        self.delivered > 0
    }

    /// 是否全部 target 送达。
    pub fn all_success(&self) -> bool {
        self.total > 0 && self.delivered == self.total && self.failed == 0 && self.pending == 0
    }
}

/// 执行一条 leg 的一次尝试。
///
/// `final_attempt` 为 true 时不再返回可重试标记，供同步回退与重试耗尽路径使用。
pub async fn execute_leg(
    state: &AppState,
    job: &DeliveryLegJob,
    final_attempt: bool,
) -> Result<LegRunOutcome, RunError> {
    let now = Utc::now().naive_utc();
    let now_ts = Utc::now().timestamp();
    let Some(leg) = queries::delivery_legs::find_by_id(&state.pool, job.leg_id).await? else {
        return Ok(LegRunOutcome::default());
    };
    if leg.delivery_id != job.delivery_id
        || leg.delivery_account_id != Some(job.delivery_account_id)
        || !matches!(leg.status.as_str(), "pending" | "running")
    {
        return Ok(LegRunOutcome::default());
    }
    let Some(delivery) = queries::deliveries::find_by_id(&state.pool, job.delivery_id).await?
    else {
        return Ok(LegRunOutcome::default());
    };

    if job.is_expired(now_ts, JOB_EXPIRES_SECONDS) {
        let mut tx = state.pool.begin().await?;
        let Some(delivery) = queries::deliveries::lock_by_id(&mut *tx, delivery.id).await? else {
            tx.rollback().await?;
            return Ok(LegRunOutcome::default());
        };
        queries::delivery_leg_targets::expire_pending(&mut *tx, leg.id, now).await?;
        if delivery.mode != "failover" || leg.leg_role != "primary" {
            let summary = aggregate_delivery_in_tx(&mut tx, &delivery, now).await?;
            tx.commit().await?;
            return Ok(outcome_from_summary(summary, false, false));
        }
        tx.commit().await?;
        finalize_primary_fallback(state, &delivery, &leg, &job.content).await?;
        let summary = aggregate_delivery(&state.pool, delivery.id).await?;
        return Ok(outcome_from_summary(summary, false, false));
    }

    if let Some((code, message)) = blocking_context(&state.pool, &delivery).await? {
        return block_leg(state, job, &delivery, &leg, code, message, now).await;
    }
    let account = match load_account(&state.pool, &leg, &delivery).await? {
        AccountLoad::Ready(account) => account,
        AccountLoad::Blocked(code, message) => {
            return block_leg(state, job, &delivery, &leg, code, message, now).await;
        }
    };
    let attempt = leg.attempt_count.saturating_add(1);
    let last_attempt = final_attempt || attempt >= (JOB_RETRIES + 1) as i32;
    queries::delivery_legs::mark_running(&state.pool, leg.id, now).await?;

    let target_ids =
        queries::delivery_leg_targets::list_retryable_ids_for_leg(&state.pool, leg.id).await?;
    if target_ids.is_empty() {
        finalize_primary_fallback(state, &delivery, &leg, &job.content).await?;
        let summary = aggregate_delivery(&state.pool, delivery.id).await?;
        return Ok(outcome_from_summary(summary, false, false));
    }

    let all_targets = queries::delivery_leg_targets::list_for_leg(&state.pool, leg.id).await?;
    let targets: Vec<DeliveryLegTarget> = all_targets
        .into_iter()
        .filter(|target| target_ids.contains(&target.id))
        .collect();
    let settings = state.settings().clone();
    let content = job.content.clone();
    let requires_fallback_claim =
        delivery.mode == "failover" && leg.provider == "qq" && leg.leg_role == "fallback";
    let sender = match prepare_sender(state, &account, &settings).await {
        Ok(sender) => sender,
        Err(SenderError::Block(code, message)) => {
            return block_leg(state, job, &delivery, &leg, code, message, now).await;
        }
        Err(SenderError::Database(error)) => return Err(RunError::Database(error)),
    };
    let quota_policy = crate::services::wechat::WechatQuotaPolicy {
        send_limit: settings.wechat_context_token_send_limit(),
        reminder_at: settings.wechat_context_token_reminder_at(),
    };
    let failover_context_expired = if requires_fallback_claim {
        load_failover_context_expired_targets(&state.pool, delivery.id).await?
    } else {
        Vec::new()
    };
    let mut prepared =
        prepare_targets(state, &leg, &account, &targets, &failover_context_expired).await?;

    let report = execute_leg_targets(
        delivery.id,
        leg.id,
        job.provider,
        &target_ids,
        Some(&state.sent_guard),
        |target_id| {
            let target = prepared
                .remove(&target_id)
                .unwrap_or(PreparedTarget::Blocked(ProviderSendOutcome::terminal(
                    "target_missing",
                    "投递目标已不存在",
                )));
            let sender = &sender;
            let content = content.clone();
            let notices = WechatNoticeService::new(state.pool.clone());
            let base_text = content.text().to_string();
            async move {
                match target {
                    PreparedTarget::Blocked(outcome) => outcome,
                    PreparedTarget::Ready(SendTarget::Qq {
                        target,
                        append_context_expired_reminder,
                    }) => match sender {
                        Sender::Qq {
                            limiter,
                            host,
                            app_id,
                            app_secret,
                        } => {
                            if requires_fallback_claim {
                                let claim_now = Utc::now().naive_utc();
                                let stale_before =
                                    claim_now - chrono::Duration::seconds(REPLAY_LEASE_SECONDS);
                                match queries::delivery_leg_targets::claim_fallback_target_for_send(
                                    &state.pool,
                                    target_id,
                                    stale_before,
                                    claim_now,
                                )
                                .await
                                {
                                    Ok(FallbackSendClaim::Claimed) => {}
                                    Ok(
                                        FallbackSendClaim::SupersededByPrimary
                                        | FallbackSendClaim::Unavailable,
                                    ) => {
                                        return ProviderSendOutcome::terminal(
                                            FALLBACK_SUPERSEDED_CODE,
                                            "主通道已送达或备用目标已不可执行",
                                        );
                                    }
                                    Ok(FallbackSendClaim::PrimaryReplaying) => {
                                        return ProviderSendOutcome::retryable(
                                            FALLBACK_PRIMARY_REPLAYING_CODE,
                                            "主通道正在补发，本次不发送备用消息",
                                        );
                                    }
                                    Err(error) => {
                                        tracing::warn!(
                                            error = %error,
                                            delivery_id = delivery.id,
                                            leg_id = leg.id,
                                            target_id,
                                            "领取备用 target 执行权失败"
                                        );
                                        return ProviderSendOutcome::retryable(
                                            "fallback_claim_failed",
                                            "备用发送前状态查询失败",
                                        );
                                    }
                                }
                            }
                            let payload = ContentPreview::new(&content)
                                .qq_failover_payload(&content, append_context_expired_reminder);
                            send_qq_target(
                                &state.qq, limiter, host, app_id, app_secret, &target, &payload,
                            )
                            .await
                        }
                        Sender::Wechat { .. } => ProviderSendOutcome::terminal(
                            "provider_mismatch",
                            "leg provider 与发送器不一致",
                        ),
                    },
                    PreparedTarget::Ready(SendTarget::Wechat {
                        user_id,
                        context_token,
                        binding_id,
                        token_hash,
                    }) => match sender {
                        Sender::Wechat {
                            client,
                            credentials,
                        } => {
                            let pre_expiry = match notices
                                .claim_pre_expiry(
                                    binding_id,
                                    quota_policy,
                                    Some(delivery.id),
                                    delivery.channel_id,
                                    true,
                                    Utc::now(),
                                )
                                .await
                            {
                                Ok(claim) => claim,
                                Err(error) => {
                                    tracing::warn!(
                                        error = %error,
                                        binding_id,
                                        "领取微信提前提醒资格失败，按无提醒发送"
                                    );
                                    None
                                }
                            };
                            let text = pre_expiry
                                .as_ref()
                                .map(|claim| {
                                    crate::services::wechat::token::append_reminder(
                                        &base_text, claim.body,
                                    )
                                })
                                .unwrap_or_else(|| base_text.clone());
                            let outcome = send_wechat_target(
                                client,
                                credentials,
                                &user_id,
                                context_token.as_deref(),
                                delivery.id,
                                target_id,
                                text.as_str(),
                            )
                            .await;
                            match &outcome {
                                ProviderSendOutcome::Delivered { .. }
                                | ProviderSendOutcome::DeliveredUnconfirmed => {
                                    if let Some(claim) = pre_expiry.as_ref()
                                        && let Err(error) =
                                            notices.complete_pre_expiry(claim, Utc::now()).await
                                    {
                                        tracing::warn!(
                                            error = %error,
                                            "微信提前提醒状态提交失败"
                                        );
                                    }
                                    if let Err(error) = notices
                                        .record_success(binding_id, &token_hash, Utc::now())
                                        .await
                                    {
                                        tracing::warn!(
                                            error = %error,
                                            binding_id,
                                            "微信 context_token 出站计数更新失败"
                                        );
                                    }
                                }
                                ProviderSendOutcome::Failed(failure) => {
                                    if let Some(claim) = pre_expiry.as_ref() {
                                        let result = match failure.kind {
                                            ProviderFailureKind::Retryable => {
                                                notices
                                                    .release_pre_expiry(
                                                        claim,
                                                        &failure.code,
                                                        Utc::now(),
                                                    )
                                                    .await
                                            }
                                            _ => {
                                                notices
                                                    .fail_pre_expiry(
                                                        claim,
                                                        &failure.code,
                                                        Utc::now(),
                                                    )
                                                    .await
                                            }
                                        };
                                        if let Err(error) = result {
                                            tracing::warn!(
                                                error = %error,
                                                "微信提前提醒状态回写失败"
                                            );
                                        }
                                    }
                                    if matches!(failure.kind, ProviderFailureKind::ContextExpired)
                                        && let Err(error) = notices
                                            .mark_recovery_pending(
                                                binding_id,
                                                &token_hash,
                                                Utc::now(),
                                            )
                                            .await
                                    {
                                        tracing::warn!(
                                            error = %error,
                                            binding_id,
                                            "记录微信上下文恢复待确认失败"
                                        );
                                    }
                                }
                            }
                            outcome
                        }
                        Sender::Qq { .. } => ProviderSendOutcome::terminal(
                            "provider_mismatch",
                            "leg provider 与发送器不一致",
                        ),
                    },
                }
            }
        },
    )
    .await;

    let login_expired = report.login_expired();
    let fallback_replaying = report.targets.iter().any(|result| {
        matches!(
            &result.result,
            LegTargetResult::Failed(failure)
                if failure.code.as_str() == FALLBACK_PRIMARY_REPLAYING_CODE
        )
    });
    for result in &report.targets {
        // 规格要求结果写入失败只记错误，不改变 provider 已完成的投递结果。
        if let Err(error) = persist_target_result(state, result, last_attempt, now).await {
            tracing::warn!(
                error = %error,
                delivery_id = delivery.id,
                leg_id = leg.id,
                target_id = result.target_id,
                "写入投递目标结果失败，保留 provider 投递结果"
            );
        }
    }
    if leg.provider == "wechat_ilink" {
        let pending =
            WechatPendingStore::new(state.pool.clone(), state.config.app_secret_key.clone());
        for result in &report.targets {
            match &result.result {
                LegTargetResult::WaitingToken(_) => {
                    match pending
                        .stage_context_expired(result.target_id, content.text(), now.and_utc())
                        .await
                    {
                        Ok(_) => {}
                        Err(PendingStoreError::Database(error)) => {
                            return Err(RunError::Database(error));
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                delivery_id = delivery.id,
                                target_id = result.target_id,
                                "暂存微信待补发消息失败"
                            );
                        }
                    }
                }
                LegTargetResult::Delivered { .. }
                | LegTargetResult::DeliveredUnconfirmed
                | LegTargetResult::SkippedByGuard
                    if targets.iter().any(|target| {
                        target.id == result.target_id && target.error_code.as_deref() == Some("-2")
                    }) =>
                {
                    pending
                        .cancel_after_primary_success(result.target_id, now.and_utc())
                        .await
                        .map_err(RunError::Database)?;
                }
                _ => {}
            }
        }
    }
    converge_failover_takeover(state, delivery.id, now).await?;

    if login_expired {
        queries::wechat_ilink_accounts::mark_login_expired(&state.pool, account.id, now).await?;
        state.wechat.stop_account(account.id).await;
    }

    let retryable =
        (report.any_retryable() && !last_attempt) || (fallback_replaying && !final_attempt);
    if !retryable {
        finalize_primary_fallback(state, &delivery, &leg, &content).await?;
    }

    let summary = aggregate_delivery(&state.pool, delivery.id).await?;
    if fallback_replaying && last_attempt {
        queries::delivery_legs::update_dispatch(
            &state.pool,
            leg.id,
            "ready",
            Some(FALLBACK_PRIMARY_REPLAYING_CODE),
            Some("主通道正在补发，等待维护重派"),
            now,
        )
        .await?;
    }
    Ok(outcome_from_summary(summary, retryable, login_expired))
}

async fn converge_failover_takeover(
    state: &AppState,
    delivery_id: i64,
    now: chrono::NaiveDateTime,
) -> Result<(), RunError> {
    let mut transaction = state.pool.begin().await?;
    queries::delivery_leg_targets::cancel_superseded_for_delivery(
        &mut *transaction,
        delivery_id,
        now,
    )
    .await?;
    queries::wechat_pending::cancel_superseded_for_delivery(&mut *transaction, delivery_id, now)
        .await?;
    transaction.commit().await?;
    Ok(())
}

async fn load_failover_context_expired_targets(
    pool: &MySqlPool,
    delivery_id: i64,
) -> Result<Vec<(Option<i64>, Option<i64>)>, sqlx::Error> {
    queries::delivery_leg_targets::list_pending_context_expired_for_delivery(pool, delivery_id)
        .await
}

fn matches_failover_context_expired(
    target: &DeliveryLegTarget,
    expired: &[(Option<i64>, Option<i64>)],
) -> bool {
    expired.iter().any(|(logical_target_id, recipient_id)| {
        (target.channel_target_id.is_some() && target.channel_target_id == *logical_target_id)
            || (target.recipient_id.is_some() && target.recipient_id == *recipient_id)
    })
}

/// 执行取消或登录失效时阻断整条 leg。
#[allow(clippy::too_many_arguments)]
async fn block_leg(
    state: &AppState,
    job: &DeliveryLegJob,
    delivery: &Delivery,
    leg: &DeliveryLeg,
    code: &str,
    message: &str,
    now: chrono::NaiveDateTime,
) -> Result<LegRunOutcome, RunError> {
    let target_ids =
        queries::delivery_leg_targets::list_retryable_ids_for_leg(&state.pool, leg.id).await?;
    let targets = queries::delivery_leg_targets::list_for_leg(&state.pool, leg.id).await?;
    for target in targets
        .iter()
        .filter(|target| target_ids.contains(&target.id))
    {
        queries::delivery_leg_targets::update_result(
            &state.pool,
            target.id,
            "failed",
            Some(code),
            Some(message),
            0.0,
            None,
            None,
            Some(now),
            now,
        )
        .await?;
    }
    finalize_primary_fallback(state, delivery, leg, &job.content).await?;
    let summary = aggregate_delivery(&state.pool, delivery.id).await?;
    Ok(outcome_from_summary(summary, false, false))
}

/// 主 leg 结束后创建备用 leg；首次入队失败时保留 ready/failed 状态供维护补派。
async fn finalize_primary_fallback(
    state: &AppState,
    delivery: &Delivery,
    leg: &DeliveryLeg,
    content: &crate::services::delivery::job::RenderedLegContent,
) -> Result<(), RunError> {
    let Some(fallback_id) = create_or_keep_fallback_leg(state, delivery, leg).await? else {
        return Ok(());
    };
    if let Err(error) = crate::services::delivery::queue_ops::dispatch_leg(
        state,
        delivery.id,
        fallback_id,
        content.clone(),
    )
    .await
    {
        tracing::warn!(
            error = %error,
            delivery_id = delivery.id,
            leg_id = fallback_id,
            "备用 leg 首次入队失败，等待维护补派"
        );
    }
    Ok(())
}

/// 根据主 leg 的最终 target 状态创建备用 leg。
///
/// 全部成功时创建 `not_needed` 行；存在失败且具备备用绑定时只复制这些接收人。
/// 查询使用已提交的 target 状态，函数本身幂等：唯一索引冲突视为其他执行者
/// 已经完成创建。
async fn create_or_keep_fallback_leg(
    state: &AppState,
    delivery: &Delivery,
    leg: &DeliveryLeg,
) -> Result<Option<i64>, RunError> {
    if delivery.mode != "failover" || leg.leg_role != "primary" {
        return Ok(None);
    }
    let primary_provider = leg
        .provider
        .parse::<Provider>()
        .map_err(RunError::Internal)?;
    let Some(channel_id) = delivery.channel_id else {
        return Ok(None);
    };
    let Some(raw_snapshot) =
        queries::deliveries::find_fallback_snapshot(&state.pool, delivery.id).await?
    else {
        tracing::warn!(
            delivery_id = delivery.id,
            "delivery 缺少备用侧快照，不创建备用 leg"
        );
        return Ok(None);
    };
    let fallback: DeliveryFallbackSnapshot = match serde_json::from_value(raw_snapshot) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(
                error = %error,
                delivery_id = delivery.id,
                "备用侧快照解析失败，不创建备用 leg"
            );
            return Ok(None);
        }
    };
    let fallback_provider = match fallback.provider.parse::<Provider>() {
        Ok(provider) => provider,
        Err(error) => {
            tracing::warn!(
                error = %error,
                delivery_id = delivery.id,
                "备用侧快照 provider 无效，不创建备用 leg"
            );
            return Ok(None);
        }
    };
    if fallback_provider == primary_provider || fallback.owner_user_id != delivery.owner_user_id {
        tracing::warn!(
            delivery_id = delivery.id,
            "备用侧快照与 delivery 不匹配，不创建备用 leg"
        );
        return Ok(None);
    }
    let channel = match queries::channels::find_runtime_state(&state.pool, channel_id).await? {
        Some(channel) if channel.enabled && channel.owner_user_id == delivery.owner_user_id => {
            channel
        }
        _ => {
            tracing::warn!(
                delivery_id = delivery.id,
                channel_id,
                "通道已删除、停用或归属变化，不创建备用 leg"
            );
            return Ok(None);
        }
    };
    let Some(_account) =
        queries::delivery_accounts::find_by_id(&state.pool, fallback.delivery_account_id).await?
    else {
        tracing::warn!(
            delivery_id = delivery.id,
            delivery_account_id = fallback.delivery_account_id,
            "备用投递账号已删除，不创建备用 leg"
        );
        return Ok(None);
    };
    if _account.provider != fallback.provider || _account.owner_user_id != channel.owner_user_id {
        tracing::warn!(
            delivery_id = delivery.id,
            delivery_account_id = fallback.delivery_account_id,
            "备用投递账号 provider 或归属不一致，不创建备用 leg"
        );
        return Ok(None);
    }
    if queries::delivery_legs::find_by_delivery_provider_role(
        &state.pool,
        delivery.id,
        fallback_provider.as_str(),
        "fallback",
    )
    .await?
    .is_some()
    {
        return Ok(None);
    }

    let legs = queries::delivery_legs::list_for_delivery(&state.pool, delivery.id).await?;
    let leg_by_id: HashMap<i64, &DeliveryLeg> = legs.iter().map(|leg| (leg.id, leg)).collect();
    let targets =
        queries::delivery_leg_targets::list_for_delivery(&state.pool, delivery.id).await?;
    let results: Vec<TargetResultSnapshot> = targets
        .iter()
        .filter_map(|target| {
            let row = leg_by_id.get(&target.delivery_leg_id)?;
            Some(TargetResultSnapshot {
                target_id: target.id,
                logical_target_id: target.channel_target_id.unwrap_or(target.id),
                provider: row.provider.parse().ok()?,
                leg_role: parse_leg_role(&row.leg_role),
                status: parse_target_status(&target.status),
                context_expired: target.status == "pending"
                    && target.error_code.as_deref() == Some("-2"),
            })
        })
        .collect();

    // 用创建时快照构造备用侧视图；仅保留运行期仍存在、启用且归属一致的
    // 账号、接收人与绑定，避免回读实时通道配置改变旧 delivery 的目标。
    let mut live_targets = Vec::new();
    let mut fallback_target_by_logical = HashMap::new();
    for snapshot_target in &fallback.targets {
        let Some(recipient) =
            queries::recipients::find_by_id(&state.pool, snapshot_target.recipient_id).await?
        else {
            tracing::warn!(
                delivery_id = delivery.id,
                recipient_id = snapshot_target.recipient_id,
                "备用接收人已删除，跳过备用目标"
            );
            continue;
        };
        if !recipient.enabled || recipient.owner_user_id != fallback.owner_user_id {
            tracing::warn!(
                delivery_id = delivery.id,
                recipient_id = snapshot_target.recipient_id,
                "备用接收人已停用或归属变化，跳过备用目标"
            );
            continue;
        }
        let Some(binding) = queries::recipient_bindings::find_by_id(
            &state.pool,
            snapshot_target.recipient_binding_id,
        )
        .await?
        else {
            tracing::warn!(
                delivery_id = delivery.id,
                recipient_binding_id = snapshot_target.recipient_binding_id,
                "备用绑定已删除，跳过备用目标"
            );
            continue;
        };
        if binding.recipient_id != snapshot_target.recipient_id
            || binding.delivery_account_id != fallback.delivery_account_id
            || binding.provider != fallback.provider
        {
            tracing::warn!(
                delivery_id = delivery.id,
                recipient_binding_id = snapshot_target.recipient_binding_id,
                "备用绑定与快照不匹配，跳过备用目标"
            );
            continue;
        }
        fallback_target_by_logical.insert(snapshot_target.channel_target_id, snapshot_target);
        live_targets.push(ChannelTargetSnapshot {
            id: snapshot_target.channel_target_id,
            kind: TargetKind::Recipient,
            provider: TargetProvider::Both,
            recipient_id: Some(snapshot_target.recipient_id),
            qq_group_id: None,
        });
    }
    let live_snapshot = ChannelSnapshot {
        channel_id,
        owner_user_id: channel.owner_user_id,
        mode: ChannelMode::Failover,
        legacy_parallel: false,
        primary_provider: Some(primary_provider),
        accounts: vec![AccountSnapshot {
            id: _account.id,
            owner_user_id: _account.owner_user_id,
            provider: fallback_provider,
            public_identity: String::new(),
            enabled: _account.enabled,
        }],
        recipients: Vec::new(),
        targets: live_targets,
        bindings: fallback
            .targets
            .iter()
            .map(|target| BindingSnapshot {
                id: target.recipient_binding_id,
                recipient_id: target.recipient_id,
                delivery_account_id: fallback.delivery_account_id,
                provider: fallback_provider,
                platform_identity_hash: target.target_hash.clone(),
                enabled: true,
            })
            .collect(),
    };
    let candidates = select_fallback_targets(
        &live_snapshot,
        primary_provider,
        fallback_provider,
        &results,
    );
    let primary_needs_fallback = results.iter().any(|result| {
        result.provider == primary_provider
            && result.leg_role == LegRole::Primary
            && (result.status == TargetStatus::Failed
                || result.status == TargetStatus::Expired
                || (result.status == TargetStatus::Pending && result.context_expired))
    });
    if candidates.is_empty() && primary_needs_fallback {
        // 存在失败接收人但没有可用备用绑定：不创建无目标的 fallback leg。
        return Ok(None);
    }
    let now = Utc::now().naive_utc();
    let mut transaction = state.pool.begin().await?;
    if candidates.is_empty() {
        let status = "not_needed";
        let inserted = queries::delivery_legs::insert(
            &mut *transaction,
            &queries::delivery_legs::NewDeliveryLeg {
                delivery_id: delivery.id,
                owner_user_id: delivery.owner_user_id,
                provider: fallback_provider.as_str(),
                delivery_account_id: Some(_account.id),
                leg_role: "fallback",
                target_count: 0,
                status,
                created_at: now,
            },
        )
        .await;
        match inserted {
            Ok(_) => {
                transaction.commit().await?;
                return Ok(None);
            }
            Err(error)
                if error
                    .as_database_error()
                    .is_some_and(|error| error.is_unique_violation()) =>
            {
                transaction.rollback().await?;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
    }

    let fallback_id = match queries::delivery_legs::insert(
        &mut *transaction,
        &queries::delivery_legs::NewDeliveryLeg {
            delivery_id: delivery.id,
            owner_user_id: delivery.owner_user_id,
            provider: fallback_provider.as_str(),
            delivery_account_id: Some(_account.id),
            leg_role: "fallback",
            target_count: candidates.len() as i32,
            status: "pending",
            created_at: now,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(error)
            if error
                .as_database_error()
                .is_some_and(|error| error.is_unique_violation()) =>
        {
            transaction.rollback().await?;
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    for candidate in &candidates {
        let snapshot_target = fallback_target_by_logical
            .get(&candidate.logical_target_id)
            .copied()
            .ok_or_else(|| RunError::Internal("备用目标在创建时快照中不存在".to_string()))?;
        queries::delivery_leg_targets::insert(
            &mut *transaction,
            &queries::delivery_leg_targets::NewDeliveryLegTarget {
                delivery_id: delivery.id,
                delivery_leg_id: fallback_id,
                channel_target_id: Some(candidate.logical_target_id),
                recipient_id: Some(candidate.recipient_id),
                recipient_binding_id: Some(snapshot_target.recipient_binding_id),
                target_kind: TargetKind::Recipient.as_str(),
                platform_target: Some(snapshot_target.platform_target.as_str()),
                target_hash: &snapshot_target.target_hash,
                target_label: &snapshot_target.target_label,
                created_at: now,
            },
        )
        .await?;
    }
    transaction.commit().await?;
    Ok(Some(fallback_id))
}

fn outcome_from_summary(
    summary: DeliverySummary,
    any_retryable: bool,
    login_expired: bool,
) -> LegRunOutcome {
    LegRunOutcome {
        total: summary.total_targets,
        delivered: summary.delivered_targets,
        failed: summary.failed_targets + summary.expired_targets,
        pending: summary.pending_targets,
        any_retryable,
        login_expired,
    }
}

async fn blocking_context(
    pool: &MySqlPool,
    delivery: &Delivery,
) -> Result<Option<(&'static str, &'static str)>, sqlx::Error> {
    let Some(channel_id) = delivery.channel_id else {
        return Ok(Some(("channel_missing", "推送通道已删除")));
    };
    let Some(channel) = queries::channels::find_runtime_state(pool, channel_id).await? else {
        return Ok(Some(("channel_missing", "推送通道已删除")));
    };
    if !channel.enabled {
        return Ok(Some(("channel_disabled", "推送通道已停用")));
    }
    if channel.owner_user_id != delivery.owner_user_id {
        return Ok(Some(("owner_mismatch", "推送通道归属已变更")));
    }
    Ok(None)
}

enum AccountLoad {
    Ready(DeliveryAccount),
    Blocked(&'static str, &'static str),
}

async fn load_account(
    pool: &MySqlPool,
    leg: &DeliveryLeg,
    delivery: &Delivery,
) -> Result<AccountLoad, sqlx::Error> {
    let Some(account_id) = leg.delivery_account_id else {
        return Ok(AccountLoad::Blocked("account_missing", "投递 leg 缺少账号"));
    };
    let Some(account) = queries::delivery_accounts::find_by_id(pool, account_id).await? else {
        return Ok(AccountLoad::Blocked("account_missing", "投递账号已删除"));
    };
    if account.provider != leg.provider {
        return Ok(AccountLoad::Blocked(
            "account_provider_mismatch",
            "投递账号 provider 与 leg 不一致",
        ));
    }
    if account.owner_user_id != delivery.owner_user_id {
        return Ok(AccountLoad::Blocked("owner_mismatch", "投递账号归属已变更"));
    }
    if !account.enabled {
        return Ok(AccountLoad::Blocked("account_disabled", "投递账号已停用"));
    }
    Ok(AccountLoad::Ready(account))
}

enum Sender {
    Qq {
        limiter: std::sync::Arc<crate::services::throttle::RateLimiter>,
        host: String,
        app_id: String,
        app_secret: String,
    },
    Wechat {
        client: WechatClient,
        credentials: BotCredentials,
    },
}

enum SendTarget {
    Qq {
        target: QqTarget,
        append_context_expired_reminder: bool,
    },
    Wechat {
        user_id: UserId,
        context_token: Option<String>,
        binding_id: i64,
        token_hash: String,
    },
}

enum PreparedTarget {
    Ready(SendTarget),
    Blocked(ProviderSendOutcome),
}

async fn prepare_targets(
    state: &AppState,
    leg: &DeliveryLeg,
    account: &DeliveryAccount,
    targets: &[DeliveryLegTarget],
    failover_context_expired: &[(Option<i64>, Option<i64>)],
) -> Result<HashMap<i64, PreparedTarget>, RunError> {
    let provider = leg
        .provider
        .parse::<Provider>()
        .map_err(RunError::Internal)?;
    let secret_key = state.config.app_secret_key.as_deref();
    let mut binding_ids = Vec::new();
    let mut recipient_ids = Vec::new();
    for target in targets {
        if target.target_kind != "recipient" {
            continue;
        }
        let Some(binding_id) = target.recipient_binding_id else {
            continue;
        };
        binding_ids.push(binding_id);
        if let Some(recipient_id) = target.recipient_id {
            recipient_ids.push(recipient_id);
        }
    }
    let bindings: HashMap<i64, RecipientBinding> =
        queries::recipient_bindings::find_by_ids(&state.pool, &binding_ids)
            .await?
            .into_iter()
            .map(|binding| (binding.id, binding))
            .collect();
    let recipients: HashMap<i64, Recipient> =
        queries::recipients::find_by_ids(&state.pool, &recipient_ids)
            .await?
            .into_iter()
            .map(|recipient| (recipient.id, recipient))
            .collect();

    let mut prepared = HashMap::with_capacity(targets.len());
    for target in targets {
        let kind = match target.target_kind.as_str() {
            "recipient" => TargetKind::Recipient,
            "qq_group" => TargetKind::QqGroup,
            other => {
                prepared.insert(
                    target.id,
                    PreparedTarget::Blocked(ProviderSendOutcome::terminal(
                        "invalid_target_kind",
                        format!("未知目标类型 {other}"),
                    )),
                );
                continue;
            }
        };
        let platform_target = match target
            .platform_target
            .as_deref()
            .map(|value| decrypt_secret(value, secret_key))
        {
            Some(Ok(value)) if !value.trim().is_empty() => value,
            Some(Err(_)) => {
                prepared.insert(
                    target.id,
                    PreparedTarget::Blocked(ProviderSendOutcome::terminal(
                        "platform_target_invalid",
                        "平台目标快照无法解密",
                    )),
                );
                continue;
            }
            _ => {
                prepared.insert(
                    target.id,
                    PreparedTarget::Blocked(ProviderSendOutcome::binding_missing(
                        "目标快照缺少平台身份",
                    )),
                );
                continue;
            }
        };
        if kind == TargetKind::Recipient {
            let Some(binding_id) = target.recipient_binding_id else {
                prepared.insert(
                    target.id,
                    PreparedTarget::Blocked(ProviderSendOutcome::binding_missing(
                        "接收人缺少账号绑定",
                    )),
                );
                continue;
            };
            let Some(binding) = bindings.get(&binding_id) else {
                prepared.insert(
                    target.id,
                    PreparedTarget::Blocked(ProviderSendOutcome::binding_missing(
                        "接收人绑定已删除",
                    )),
                );
                continue;
            };
            let recipient = target
                .recipient_id
                .and_then(|recipient_id| recipients.get(&recipient_id));
            if let Err(failure) = validate_binding(binding, target, account, provider, recipient) {
                prepared.insert(target.id, PreparedTarget::Blocked(failure));
                continue;
            }
            if binding.platform_user_hash != target.target_hash {
                prepared.insert(
                    target.id,
                    PreparedTarget::Blocked(ProviderSendOutcome::binding_changed(
                        "接收人平台身份已变化",
                    )),
                );
                continue;
            }
            match provider {
                Provider::Qq => {
                    if !crate::services::qq::is_valid_target(&platform_target) {
                        prepared.insert(
                            target.id,
                            PreparedTarget::Blocked(ProviderSendOutcome::terminal(
                                "platform_target_invalid",
                                "QQ 平台用户 ID 非法",
                            )),
                        );
                        continue;
                    }
                    prepared.insert(
                        target.id,
                        PreparedTarget::Ready(SendTarget::Qq {
                            target: QqTarget::user(platform_target),
                            append_context_expired_reminder: matches_failover_context_expired(
                                target,
                                failover_context_expired,
                            ),
                        }),
                    );
                }
                Provider::WechatIlink => {
                    let context_token = match wechat_context(binding, secret_key) {
                        Ok(token) => token,
                        Err(outcome) => {
                            prepared.insert(target.id, PreparedTarget::Blocked(outcome));
                            continue;
                        }
                    };
                    let user_id = match UserId::new(platform_target) {
                        Ok(user_id) => user_id,
                        Err(_) => {
                            prepared.insert(
                                target.id,
                                PreparedTarget::Blocked(ProviderSendOutcome::terminal(
                                    "platform_target_invalid",
                                    "微信平台用户 ID 非法",
                                )),
                            );
                            continue;
                        }
                    };
                    let token_hash = binding.context_token_hash.clone().unwrap_or_default();
                    prepared.insert(
                        target.id,
                        PreparedTarget::Ready(SendTarget::Wechat {
                            user_id,
                            context_token,
                            binding_id: binding.id,
                            token_hash,
                        }),
                    );
                }
            }
        } else {
            if !crate::services::qq::is_valid_target(&platform_target) {
                prepared.insert(
                    target.id,
                    PreparedTarget::Blocked(ProviderSendOutcome::terminal(
                        "platform_target_invalid",
                        "QQ 群 openid 非法",
                    )),
                );
                continue;
            }
            prepared.insert(
                target.id,
                PreparedTarget::Ready(SendTarget::Qq {
                    target: QqTarget::group(platform_target),
                    append_context_expired_reminder: false,
                }),
            );
        }
    }
    Ok(prepared)
}

fn validate_binding(
    binding: &RecipientBinding,
    target: &DeliveryLegTarget,
    account: &DeliveryAccount,
    provider: Provider,
    recipient: Option<&Recipient>,
) -> Result<(), ProviderSendOutcome> {
    if binding.recipient_id != target.recipient_id.unwrap_or_default()
        || binding.delivery_account_id != account.id
        || binding.provider != provider.as_str()
    {
        return Err(ProviderSendOutcome::binding_changed("接收人绑定已失效"));
    }
    let Some(recipient) = recipient else {
        return Err(ProviderSendOutcome::binding_changed("接收人已删除"));
    };
    if !recipient.enabled || recipient.owner_user_id != account.owner_user_id {
        return Err(ProviderSendOutcome::binding_changed("接收人已停用"));
    }
    Ok(())
}

fn wechat_context(
    binding: &RecipientBinding,
    secret_key: Option<&str>,
) -> Result<Option<String>, ProviderSendOutcome> {
    if binding.context_token_stale_at.is_some()
        || binding
            .context_token
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
        || binding
            .context_token_hash
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
    {
        return Err(ProviderSendOutcome::context_missing(
            "context_missing",
            "微信绑定没有可用的 context_token",
        ));
    }
    decrypt_secret(
        binding.context_token.as_deref().unwrap_or_default(),
        secret_key,
    )
    .map(Some)
    .map_err(|_| {
        ProviderSendOutcome::context_missing("context_missing", "微信上下文 token 无法解密")
    })
}

/// 准备发送器失败：数据库错误可重试，账号缺失/密钥损坏等配置终态阻断 target。
enum SenderError {
    Block(&'static str, &'static str),
    Database(sqlx::Error),
}

impl SenderError {
    fn block(code: &'static str, message: &'static str) -> Self {
        Self::Block(code, message)
    }
}

async fn prepare_sender(
    state: &AppState,
    account: &DeliveryAccount,
    settings: &crate::services::runtime_settings::RuntimeSettings,
) -> Result<Sender, SenderError> {
    match account.provider.as_str() {
        "qq" => {
            let Some(qq) =
                queries::qq_accounts::find_by_delivery_account_id(&state.pool, account.id)
                    .await
                    .map_err(SenderError::Database)?
            else {
                return Err(SenderError::block(
                    "account_missing",
                    "QQ 投递账号配置已删除",
                ));
            };
            let app_secret = decrypt_secret(&qq.qq_app_secret, settings.secret_key())
                .map_err(|_| SenderError::block("credentials_invalid", "QQ 账号密钥无法解密"))?;
            let host = if qq.qq_host.trim().is_empty() {
                settings.qq_host().to_string()
            } else {
                qq.qq_host.trim().to_string()
            };
            let limiter = state
                .limiters
                .get(&crate::services::qq::account_key(&host, &qq.qq_appid));
            Ok(Sender::Qq {
                limiter,
                host,
                app_id: qq.qq_appid,
                app_secret,
            })
        }
        "wechat_ilink" => {
            let Some(wechat) = queries::wechat_ilink_accounts::find_by_delivery_account_id(
                &state.pool,
                account.id,
            )
            .await
            .map_err(SenderError::Database)?
            else {
                return Err(SenderError::block(
                    "account_missing",
                    "微信投递账号配置已删除",
                ));
            };
            if wechat.login_state != "active" {
                return Err(SenderError::block("login_expired", "微信机器人登录已失效"));
            }
            let token = decrypt_secret(&wechat.bot_token, settings.secret_key()).map_err(|_| {
                SenderError::block("credentials_invalid", "微信机器人 token 无法解密")
            })?;
            let token = BotToken::new(token)
                .map_err(|_| SenderError::block("credentials_invalid", "微信机器人 token 非法"))?;
            let api_base = ApiBase::parse(&wechat.base_url)
                .map_err(|_| SenderError::block("credentials_invalid", "微信 API 地址不合法"))?;
            Ok(Sender::Wechat {
                client: WechatClient::new(
                    state.http.clone(),
                    state.http.clone(),
                    ClientSettings::from_setting(settings.wechat_ilink_channel_version()),
                ),
                credentials: BotCredentials { token, api_base },
            })
        }
        _ => Err(SenderError::block(
            "provider_mismatch",
            "投递账号 provider 与 leg 不一致",
        )),
    }
}

async fn persist_target_result(
    state: &AppState,
    result: &crate::services::delivery::execution::LegExecutionTarget,
    last_attempt: bool,
    now: chrono::NaiveDateTime,
) -> Result<(), RunError> {
    if let LegTargetResult::Failed(failure) = &result.result
        && matches!(
            failure.code.as_str(),
            FALLBACK_SUPERSEDED_CODE | FALLBACK_PRIMARY_REPLAYING_CODE
        )
    {
        return Ok(());
    }
    let (status, error_code, error_message, provider_request_id, sent_at, completed_at) =
        classify_result(&result.result, last_attempt, now);
    queries::delivery_leg_targets::update_result(
        &state.pool,
        result.target_id,
        status,
        error_code,
        error_message,
        result.duration_ms,
        provider_request_id,
        sent_at,
        completed_at,
        now,
    )
    .await?;
    Ok(())
}

type ClassifiedResult<'a> = (
    &'static str,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    Option<chrono::NaiveDateTime>,
    Option<chrono::NaiveDateTime>,
);

fn classify_result<'a>(
    result: &'a LegTargetResult,
    last_attempt: bool,
    now: chrono::NaiveDateTime,
) -> ClassifiedResult<'a> {
    match result {
        LegTargetResult::Delivered {
            provider_request_id,
        } => (
            "delivered",
            None,
            None,
            provider_request_id.as_deref(),
            Some(now),
            Some(now),
        ),
        LegTargetResult::SkippedByGuard => ("delivered", None, None, None, Some(now), Some(now)),
        LegTargetResult::DeliveredUnconfirmed => (
            "delivered_unconfirmed",
            None,
            None,
            None,
            Some(now),
            Some(now),
        ),
        LegTargetResult::WaitingToken(failure) => (
            "pending",
            Some("-2"),
            Some(failure.message.as_str()),
            None,
            None,
            None,
        ),
        LegTargetResult::ContextMissing(failure) => (
            "failed",
            Some("context_missing"),
            Some(failure.message.as_str()),
            None,
            None,
            Some(now),
        ),
        LegTargetResult::LoginExpired(failure) => (
            "failed",
            Some("-14"),
            Some(failure.message.as_str()),
            None,
            None,
            Some(now),
        ),
        LegTargetResult::SkippedAfterLoginExpired => (
            "cancelled",
            Some("-14"),
            Some("账号登录失效后跳过"),
            None,
            None,
            Some(now),
        ),
        LegTargetResult::Failed(failure) => {
            if failure.retryable() && !last_attempt {
                (
                    "pending",
                    Some(failure.code.as_str()),
                    Some(failure.message.as_str()),
                    None,
                    None,
                    None,
                )
            } else {
                (
                    "failed",
                    Some(failure.code.as_str()),
                    Some(failure.message.as_str()),
                    None,
                    None,
                    Some(now),
                )
            }
        }
    }
}

pub(crate) async fn aggregate_delivery(
    pool: &MySqlPool,
    delivery_id: i64,
) -> Result<DeliverySummary, sqlx::Error> {
    let now = Utc::now().naive_utc();
    let mut tx = pool.begin().await?;
    let Some(delivery) = queries::deliveries::lock_by_id(&mut *tx, delivery_id).await? else {
        tx.rollback().await?;
        return Ok(DeliverySummary {
            status: crate::services::delivery::domain::DeliveryStatus::Failed,
            total_targets: 0,
            delivered_targets: 0,
            unconfirmed_targets: 0,
            failed_targets: 0,
            pending_targets: 0,
            cancelled_targets: 0,
            expired_targets: 0,
        });
    };
    let summary = aggregate_delivery_in_tx(&mut tx, &delivery, now).await?;
    tx.commit().await?;
    Ok(summary)
}

/// 在已锁定 delivery 行的事务内重算 leg 与 delivery 汇总，不提交事务。
pub(crate) async fn aggregate_delivery_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::MySql>,
    delivery: &Delivery,
    now: chrono::NaiveDateTime,
) -> Result<DeliverySummary, sqlx::Error> {
    let delivery_id = delivery.id;
    let legs = queries::delivery_legs::list_for_delivery(&mut **tx, delivery_id).await?;
    let leg_by_id: HashMap<i64, &DeliveryLeg> = legs.iter().map(|leg| (leg.id, leg)).collect();
    let targets = queries::delivery_leg_targets::list_for_delivery(&mut **tx, delivery_id).await?;
    let snapshots: Vec<TargetResultSnapshot> = targets
        .iter()
        .filter_map(|target| {
            let leg = leg_by_id.get(&target.delivery_leg_id)?;
            Some(TargetResultSnapshot {
                target_id: target.id,
                logical_target_id: target.channel_target_id.unwrap_or(target.id),
                provider: leg.provider.parse().ok()?,
                leg_role: parse_leg_role(&leg.leg_role),
                status: parse_target_status(&target.status),
                context_expired: target.status == "pending"
                    && target.error_code.as_deref() == Some("-2"),
            })
        })
        .collect();
    let state = DeliveryState {
        targets: snapshots,
        dispatch_started: true,
        cancelled: delivery.status == "cancelled",
    };
    let summary = summarize_delivery(&state);
    let completed_at = summary.status.is_terminal().then_some(now);
    queries::deliveries::update_summary(
        &mut **tx,
        delivery_id,
        summary.status.as_str(),
        &summary,
        completed_at,
        now,
    )
    .await?;

    for leg in &legs {
        if leg.status == "not_needed" {
            continue;
        }
        let leg_targets: Vec<&DeliveryLegTarget> = targets
            .iter()
            .filter(|target| target.delivery_leg_id == leg.id)
            .collect();
        let delivered = leg_targets
            .iter()
            .filter(|target| target.status == "delivered")
            .count() as i32;
        let unconfirmed = leg_targets
            .iter()
            .filter(|target| target.status == "delivered_unconfirmed")
            .count() as i32;
        let failed = leg_targets
            .iter()
            .filter(|target| target.status == "failed")
            .count() as i32;
        let expired = leg_targets
            .iter()
            .filter(|target| target.status == "expired")
            .count() as i32;
        let pending = leg_targets
            .iter()
            .filter(|target| matches!(target.status.as_str(), "pending" | "running"))
            .count() as i32;
        let cancelled = leg_targets
            .iter()
            .filter(|target| target.status == "cancelled")
            .count() as i32;
        let status = if pending > 0 {
            if leg.started_at.is_some() {
                "running"
            } else {
                "pending"
            }
        } else if failed > 0 || expired > 0 {
            "failed"
        } else if delivered > 0 || unconfirmed > 0 {
            "succeeded"
        } else if cancelled > 0 {
            "cancelled"
        } else {
            "skipped"
        };
        let first_error = leg_targets
            .iter()
            .find(|target| target.error_code.is_some());
        queries::delivery_legs::update_summary(
            &mut **tx,
            leg.id,
            status,
            leg_targets.len() as i32,
            delivered,
            unconfirmed,
            failed + expired,
            pending,
            first_error.and_then(|target| target.error_code.as_deref()),
            first_error.and_then(|target| target.error_message.as_deref()),
            status.ne("running").then_some(now),
            now,
        )
        .await?;
    }
    Ok(summary)
}

fn parse_target_status(raw: &str) -> TargetStatus {
    match raw {
        "pending" => TargetStatus::Pending,
        "running" => TargetStatus::Running,
        "delivered" => TargetStatus::Delivered,
        "delivered_unconfirmed" => TargetStatus::DeliveredUnconfirmed,
        "cancelled" => TargetStatus::Cancelled,
        "expired" => TargetStatus::Expired,
        _ => TargetStatus::Failed,
    }
}

fn parse_leg_role(raw: &str) -> LegRole {
    match raw {
        "fallback" => LegRole::Fallback,
        _ => LegRole::Primary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::services::runtime_settings::RuntimeSettings;
    use sqlx::mysql::MySqlPoolOptions;
    use std::path::PathBuf;
    use std::time::Duration;

    fn test_config() -> Config {
        Config {
            mysql_url: "mysql://root@127.0.0.1:1/never".to_string(),
            app_secret_key: None,
            bootstrap_owner_email: String::new(),
            bootstrap_owner_password: String::new(),
            qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
            db_pool_size: 1,
            db_max_overflow: 1,
            db_pool_timeout: 1,
            app_mode: Default::default(),
            worker_shards: 1,
            worker_shard_indices: vec![0],
            static_dir: PathBuf::from("./web/out"),
            http_port: 3000,
            worker_health_addr: None,
            actix_workers: 1,
        }
    }

    fn test_state(pool: MySqlPool) -> AppState {
        let _ = rustls::crypto::ring::default_provider().install_default();
        AppState::new(
            pool,
            std::sync::Arc::new(test_config()),
            RuntimeSettings::new(None),
            reqwest::Client::new(),
            None,
        )
    }

    #[tokio::test]
    async fn prepare_sender_maps_database_errors_to_retryable() {
        let pool = MySqlPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("mysql://root@127.0.0.1:1/never")
            .expect("构造不可用连接池失败");
        pool.close().await;
        let state = test_state(pool);
        let now = Utc::now().naive_utc();
        let account = DeliveryAccount {
            id: 1,
            owner_user_id: 1,
            name: "test".to_string(),
            provider: "qq".to_string(),
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        let settings = RuntimeSettings::new(None);
        match prepare_sender(&state, &account, &settings).await {
            Err(SenderError::Database(_)) => {}
            _ => panic!("数据库不可用应映射为可重试的数据库错误"),
        }
    }

    #[test]
    fn classify_result_carries_provider_request_id() {
        let now = Utc::now().naive_utc();
        let result = LegTargetResult::Delivered {
            provider_request_id: Some("msg-1".to_string()),
        };
        let (status, code, message, request_id, sent_at, completed_at) =
            classify_result(&result, true, now);
        assert_eq!(status, "delivered");
        assert_eq!(code, None);
        assert_eq!(message, None);
        assert_eq!(request_id, Some("msg-1"));
        assert!(sent_at.is_some());
        assert!(completed_at.is_some());

        let skipped = LegTargetResult::SkippedByGuard;
        let (status, _, _, request_id, _, _) = classify_result(&skipped, true, now);
        assert_eq!(status, "delivered");
        assert_eq!(request_id, None);
    }
}
