//! Webhook 创建 delivery、快照目标并派发 leg。
//!
//! 这是 API 层唯一需要调用的投递入口：调用方只提供通道、请求标识与渲染结果，
//! 目标、账号与绑定由本模块从数据库快照解析，避免请求体目标绕过通道配置。

use std::collections::HashSet;
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;

use crate::crypto::{decrypt_secret, hash_token, mask_secret, try_encrypt_secret};
use crate::db::Delivery;
use crate::db::queries;
use crate::services::delivery::domain::{
    ChannelMode, DeliveryPlan, LegPlan, PlannedTarget, Provider, TargetKind, plan_delivery,
};
use crate::services::delivery::job::{DeliveryLegJob, RenderedLegContent};
use crate::services::delivery::queue_ops::{self, DispatchError, LegDispatch};
use crate::services::delivery::snapshot::{
    LoadedChannel, SnapshotError, build_fallback_snapshot, load_channel,
};
use crate::services::queue::{DELIVERY_CLAIM_TTL_SECONDS, DeliveryClaim, sync_fallback_allowed};
use crate::state::AppState;

/// API 层提交的一次 Webhook 投递。
#[derive(Debug, Clone)]
pub struct DeliverySubmission {
    /// 通道主键。
    pub channel_id: i64,
    /// 请求幂等标识。
    pub request_id: String,
    /// 插件返回的平台投递 ID。
    pub provider_delivery_id: Option<String>,
    /// 钩子类型。
    pub hook_type: String,
    /// 推送来源。
    pub push_source: String,
    /// 来源消息类型。
    pub source_msgtype: String,
    /// 原始消息快照。
    pub payload: Option<Value>,
    /// 渲染结果。
    pub content: RenderedLegContent,
    /// 插件是否允许队列不可用时同步回退。
    pub sync_fallback: bool,
}

/// 提交结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// 至少一个 leg 已入队或命中队列幂等键。
    Queued {
        /// delivery 主键。
        delivery_id: i64,
    },
    /// 同一平台投递 ID 已处理，未创建新 delivery。
    Duplicate {
        /// 已有 delivery。
        delivery_id: Option<i64>,
    },
    /// 同步回退执行完成。
    SyncFinished {
        /// delivery 主键。
        delivery_id: i64,
        /// 已送达逻辑目标数。
        delivered: i32,
        /// 终态失败逻辑目标数。
        failed: i32,
        /// 仍在等待的目标数。
        pending: i32,
    },
    /// 所有 leg 入队失败且不允许同步回退。
    QueueUnavailable {
        /// delivery 主键；保留行供人工排查。
        delivery_id: i64,
    },
}

/// 提交错误。
#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    /// 请求或通道配置不合法，映射 400。
    #[error("{0}")]
    Invalid(String),
    /// 通道或账号配置不可用，映射 502。
    #[error("{0}")]
    Unavailable(String),
    /// 数据库不可用，映射 503。
    #[error("数据库繁忙，请稍后重试")]
    Database,
}

impl From<SnapshotError> for SubmitError {
    fn from(error: SnapshotError) -> Self {
        match error {
            SnapshotError::Unavailable => Self::Unavailable("投递配置不可用".to_string()),
            SnapshotError::NoAccounts => Self::Invalid("通道没有可用的投递目标".to_string()),
            SnapshotError::Invalid(message) => {
                Self::Unavailable(format!("投递配置不可用：{message}"))
            }
            SnapshotError::Database(err) => {
                tracing::error!(error = %err, "加载投递通道快照失败");
                Self::Database
            }
        }
    }
}

impl From<sqlx::Error> for SubmitError {
    fn from(error: sqlx::Error) -> Self {
        tracing::error!(error = %error, "投递写入数据库失败");
        Self::Database
    }
}

/// 提交 Webhook 投递。
pub async fn submit_delivery(
    state: &AppState,
    submission: DeliverySubmission,
) -> Result<SubmitOutcome, SubmitError> {
    if submission.request_id.trim().is_empty() {
        return Err(SubmitError::Invalid("请求标识不能为空".to_string()));
    }
    let provider_delivery_id = submission
        .provider_delivery_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let provider_delivery_hash = provider_delivery_id.map(hash_token);

    if let Some(hash) = provider_delivery_hash.as_deref()
        && let Some(existing) = queries::deliveries::find_by_provider_delivery_hash(
            &state.pool,
            submission.channel_id,
            hash,
        )
        .await?
    {
        if submission.sync_fallback
            && existing.mode == ChannelMode::Single.as_str()
            && existing.status == "partial"
            && sync_fallback_allowed(state.config.app_mode, ChannelMode::Single)
            && let Some(provider_delivery_id) = provider_delivery_id
            && let Some(outcome) = resume_sync_partial(
                state,
                &existing,
                submission.channel_id,
                provider_delivery_id,
            )
            .await?
        {
            return Ok(outcome);
        }
        return Ok(SubmitOutcome::Duplicate {
            delivery_id: Some(existing.id),
        });
    }

    let loaded = load_channel(&state.pool, submission.channel_id).await?;
    preflight_credentials(&loaded, state.config.app_secret_key.as_deref())?;
    let plan = plan_delivery(&loaded.snapshot).map_err(|error| {
        if matches!(
            error,
            crate::services::delivery::domain::PlanError::NoUsableTargets { .. }
                | crate::services::delivery::domain::PlanError::NoTargets
        ) {
            SubmitError::Invalid("通道没有可用的投递目标".to_string())
        } else {
            SubmitError::Unavailable(format!("投递配置不可用：{error}"))
        }
    })?;
    let content_text = submission.content.text().to_string();
    let binding_ciphers = loaded
        .bindings
        .iter()
        .map(|(id, binding)| (*id, binding.platform_user_id.clone()))
        .collect();
    let recipient_labels = loaded
        .recipients
        .iter()
        .map(|(id, recipient)| (*id, recipient.name.clone()))
        .collect();
    let fallback_snapshot =
        build_fallback_snapshot(&loaded.snapshot, &plan, &binding_ciphers, &recipient_labels)
            .map(|snapshot| {
                serde_json::to_value(&snapshot).map_err(|err| {
                    SubmitError::Unavailable(format!("备用投递快照序列化失败：{err}"))
                })
            })
            .transpose()?;
    let created_at = Utc::now().naive_utc();
    let mut transaction = state.pool.begin().await?;
    let delivery_id = match queries::deliveries::insert(
        &mut *transaction,
        &queries::deliveries::NewDelivery {
            owner_user_id: loaded.snapshot.owner_user_id,
            channel_id: Some(submission.channel_id),
            request_id: &submission.request_id,
            provider_delivery_id,
            provider_delivery_hash: provider_delivery_hash.as_deref(),
            retry_of_delivery_id: None,
            mode: plan.mode.as_str(),
            primary_provider: plan.primary_provider.map(Provider::as_str),
            fallback_snapshot: fallback_snapshot.as_ref(),
            hook_type: &submission.hook_type,
            push_source: &submission.push_source,
            source_msgtype: &submission.source_msgtype,
            payload: submission.payload.as_ref(),
            content_text: &content_text,
            content_msg_type: submission.content.msg_type,
            content_markdown: submission.content.markdown.as_deref(),
            content_len: submission.content.content_len() as i32,
            total_targets: logical_target_count(&plan),
            created_at,
            updated_at: created_at,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(error)
            if error
                .as_database_error()
                .is_some_and(|err| err.is_unique_violation()) =>
        {
            transaction.rollback().await.ok();
            let existing =
                queries::deliveries::find_by_request_id(&state.pool, &submission.request_id)
                    .await?;
            return Ok(SubmitOutcome::Duplicate {
                delivery_id: existing.map(|delivery| delivery.id),
            });
        }
        Err(error) => return Err(error.into()),
    };

    let mut legs = Vec::with_capacity(plan.legs.len());
    for leg in &plan.legs {
        let leg_id = queries::delivery_legs::insert(
            &mut *transaction,
            &queries::delivery_legs::NewDeliveryLeg {
                delivery_id,
                owner_user_id: loaded.snapshot.owner_user_id,
                provider: leg.provider.as_str(),
                delivery_account_id: Some(leg.delivery_account_id),
                leg_role: leg.role.as_str(),
                target_count: leg.targets.len() as i32,
                status: "pending",
                created_at,
            },
        )
        .await?;
        for target in &leg.targets {
            let snapshot =
                target_snapshot(&loaded, leg, target, state.config.app_secret_key.as_deref())?;
            queries::delivery_leg_targets::insert(
                &mut *transaction,
                &queries::delivery_leg_targets::NewDeliveryLegTarget {
                    delivery_id,
                    delivery_leg_id: leg_id,
                    channel_target_id: Some(target.logical_target_id),
                    recipient_id: target.recipient_id,
                    recipient_binding_id: snapshot.binding_id,
                    target_kind: target.kind.as_str(),
                    platform_target: snapshot.platform_target.as_deref(),
                    target_hash: &snapshot.target_hash,
                    target_label: &snapshot.target_label,
                    created_at,
                },
            )
            .await?;
        }
        legs.push((leg_id, leg));
    }
    // 首次入队前就排除维护补派，覆盖 ready → failed → 同步发送的整个窗口。
    let lease = if submission.sync_fallback
        && legs.len() == 1
        && sync_fallback_allowed(state.config.app_mode, plan.mode)
    {
        Some(
            queries::delivery_legs::reserve_sync_dispatch(
                &mut transaction,
                legs[0].0,
                DELIVERY_CLAIM_TTL_SECONDS,
            )
            .await?,
        )
    } else {
        None
    };
    transaction.commit().await?;

    let dispatch = dispatch_submission(
        state,
        delivery_id,
        loaded.snapshot.owner_user_id,
        &legs,
        provider_delivery_id,
        &submission,
        lease.is_some(),
    );
    match lease {
        Some(lease_id) => with_dispatch_lease(state, lease_id, dispatch).await,
        None => dispatch.await,
    }
}

/// 在慢请求或限流等待期间续租，进程退出或请求取消后由过期扫描恢复派发。
/// 已入队和已完成的 leg 不再参与补派，占位由 sent_guards 的定时清理统一回收。
async fn with_dispatch_lease(
    state: &AppState,
    lease_id: u64,
    dispatch: impl Future<Output = Result<SubmitOutcome, SubmitError>>,
) -> Result<SubmitOutcome, SubmitError> {
    let interval = Duration::from_secs(DELIVERY_CLAIM_TTL_SECONDS / 3);
    let renew = async {
        loop {
            tokio::time::sleep(interval).await;
            let renewal = queries::delivery_legs::renew_sync_dispatch(
                &state.pool,
                lease_id,
                DELIVERY_CLAIM_TTL_SECONDS,
            );
            match tokio::time::timeout(interval, renewal).await {
                Ok(Ok(true)) => continue,
                Ok(Ok(false)) => tracing::error!(lease_id, "投递派发租约已失效"),
                Ok(Err(error)) => tracing::error!(lease_id, %error, "投递派发续租失败"),
                Err(_) => tracing::error!(lease_id, "投递派发续租超时"),
            }
            return Err(SubmitError::Database);
        }
    };
    tokio::select! {
        result = renew => result,
        result = dispatch => result,
    }
}

async fn dispatch_submission(
    state: &AppState,
    delivery_id: i64,
    owner_user_id: i64,
    legs: &[(i64, &LegPlan)],
    provider_delivery_id: Option<&str>,
    submission: &DeliverySubmission,
    allow_sync: bool,
) -> Result<SubmitOutcome, SubmitError> {
    let mut dispatched = 0usize;
    for (leg_id, _) in legs {
        match queue_ops::dispatch_leg(state, delivery_id, *leg_id, submission.content.clone()).await
        {
            Ok(LegDispatch::Queued | LegDispatch::Duplicate) => dispatched += 1,
            Ok(LegDispatch::Skipped) => {}
            Err(DispatchError::Database(error)) => return Err(error.into()),
            Err(DispatchError::Job(error)) => {
                tracing::error!(error = %error, delivery_id, leg_id, "投递任务字段非法");
            }
            Err(DispatchError::Queue(error)) => {
                tracing::warn!(error = %error, delivery_id, leg_id, "投递 leg 入队失败，等待补派");
            }
        }
    }

    if dispatched > 0 {
        return Ok(SubmitOutcome::Queued { delivery_id });
    }

    if allow_sync {
        let Some((leg_id, leg)) = legs.first() else {
            return Ok(SubmitOutcome::QueueUnavailable { delivery_id });
        };
        let job = match build_job_from_leg(
            state,
            delivery_id,
            *leg_id,
            owner_user_id,
            leg.provider,
            leg.delivery_account_id,
            submission.content.clone(),
        )
        .await
        {
            Ok(job) => job,
            Err(error) => {
                release_sync_failure(
                    state,
                    delivery_id,
                    None,
                    Some(*leg_id),
                    provider_delivery_id.is_some(),
                )
                .await;
                return Err(error);
            }
        };
        let claim = match provider_delivery_id {
            Some(provider_delivery_id) => {
                match state
                    .sent_guard
                    .claim_delivery(submission.channel_id, provider_delivery_id)
                    .await
                {
                    Ok(Some(claim)) => Some(claim),
                    Ok(None) => {
                        return Ok(SubmitOutcome::Duplicate {
                            delivery_id: Some(delivery_id),
                        });
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "同步回退投递幂等占位失败，继续发送");
                        None
                    }
                }
            }
            None => None,
        };
        return run_sync_job(state, &job, claim.as_ref(), provider_delivery_id.is_some()).await;
    }

    Ok(SubmitOutcome::QueueUnavailable { delivery_id })
}

/// 内部错误可能发生在平台已送达、尚未写回 target 结果之间。
/// 先按发送守卫收敛原任务，防止上游重投另建 delivery 后，旧任务仍被补派。
async fn finish_sync_error(
    state: &AppState,
    delivery_id: i64,
    leg_id: i64,
) -> Result<(), sqlx::Error> {
    let mut tx = state.pool.begin().await?;
    let Some(delivery) = queries::deliveries::lock_by_id(&mut *tx, delivery_id).await? else {
        return tx.rollback().await;
    };
    let now = Utc::now().naive_utc();
    queries::delivery_leg_targets::fail_unfinished(
        &mut tx,
        leg_id,
        "sync_failed",
        "同步回退执行失败",
        now,
    )
    .await?;
    crate::services::delivery::runner::aggregate_delivery_in_tx(&mut tx, &delivery, now).await?;
    tx.commit().await
}

/// 同步回退失败后释放投递占位；全失败时清除平台投递哈希以便上游重新处理。
async fn release_sync_failure(
    state: &AppState,
    delivery_id: i64,
    claim: Option<&DeliveryClaim>,
    unfinished_leg: Option<i64>,
    clear_provider_hash: bool,
) {
    if let Some(leg_id) = unfinished_leg
        && let Err(error) = finish_sync_error(state, delivery_id, leg_id).await
    {
        tracing::warn!(%error, delivery_id, leg_id, "同步回退结果写入失败，等待维护补派");
    }
    if let Some(claim) = claim
        && let Err(error) = state.sent_guard.release_delivery(claim).await
    {
        tracing::warn!(error = %error, delivery_id, "释放同步回退投递占位失败");
    }
    if clear_provider_hash
        && let Err(error) =
            queries::deliveries::clear_provider_delivery_hash(&state.pool, delivery_id).await
    {
        tracing::warn!(error = %error, delivery_id, "清除失败投递的平台投递哈希失败");
    }
}

/// 复用部分成功的原 delivery，仅重试尚未送达的 target。
async fn resume_sync_partial(
    state: &AppState,
    existing: &Delivery,
    channel_id: i64,
    provider_delivery_id: &str,
) -> Result<Option<SubmitOutcome>, SubmitError> {
    let legs = queries::delivery_legs::list_for_delivery(&state.pool, existing.id).await?;
    let [leg] = legs.as_slice() else {
        return Ok(None);
    };
    if leg.owner_user_id != existing.owner_user_id
        || leg.leg_role != "primary"
        || leg.dispatch_state != "failed"
        || !matches!(leg.status.as_str(), "failed" | "pending" | "running")
    {
        return Ok(None);
    }
    // 派发租约可以超过平台投递占位 TTL；进行中的部分重投不能被提前确认为成功。
    if leg.completed_at.is_none() {
        return Err(SubmitError::Unavailable(
            "投递正在处理中，请稍后重试".to_string(),
        ));
    }
    let Some(delivery_account_id) = leg.delivery_account_id else {
        return Ok(None);
    };
    let Ok(provider) = leg.provider.parse::<Provider>() else {
        return Ok(None);
    };
    let targets = queries::delivery_leg_targets::list_for_leg(&state.pool, leg.id).await?;
    let has_delivered = targets.iter().any(|target| {
        matches!(
            target.status.as_str(),
            "delivered" | "delivered_unconfirmed"
        )
    });
    let has_retryable = targets
        .iter()
        .any(|target| matches!(target.status.as_str(), "failed" | "pending" | "running"));
    if !has_delivered || !has_retryable {
        return Ok(None);
    }
    let Some(content_text) = existing.content_text.clone() else {
        return Err(SubmitError::Unavailable(
            "来源正文已清理，无法重投".to_string(),
        ));
    };

    let claim = match state
        .sent_guard
        .claim_delivery(channel_id, provider_delivery_id)
        .await
    {
        Ok(Some(claim)) => claim,
        Ok(None) => {
            return Err(SubmitError::Unavailable(
                "投递正在处理中，请稍后重试".to_string(),
            ));
        }
        Err(error) => {
            tracing::warn!(
                error = %error,
                delivery_id = existing.id,
                "同步回退重投的幂等占位失败"
            );
            return Err(SubmitError::Database);
        }
    };

    let reset = match queries::deliveries::reset_sync_retry(
        &state.pool,
        existing.id,
        leg.id,
        Utc::now().naive_utc(),
        DELIVERY_CLAIM_TTL_SECONDS,
    )
    .await
    {
        Ok(reset) => reset,
        Err(error) => {
            release_sync_failure(state, existing.id, Some(&claim), None, false).await;
            return Err(error.into());
        }
    };
    let Some(lease_id) = reset else {
        release_sync_failure(state, existing.id, Some(&claim), None, false).await;
        return Ok(Some(SubmitOutcome::Duplicate {
            delivery_id: Some(existing.id),
        }));
    };

    let content = RenderedLegContent {
        msg_type: existing.content_msg_type,
        content: content_text,
        markdown: existing.content_markdown.clone(),
    };
    with_dispatch_lease(state, lease_id, async {
        let job = match build_job_from_leg(
            state,
            existing.id,
            leg.id,
            existing.owner_user_id,
            provider,
            delivery_account_id,
            content,
        )
        .await
        {
            Ok(job) => job,
            Err(error) => {
                release_sync_failure(state, existing.id, Some(&claim), Some(leg.id), false).await;
                return Err(error);
            }
        };
        run_sync_job(state, &job, Some(&claim), false).await
    })
    .await
    .map(Some)
}

async fn run_sync_job(
    state: &AppState,
    job: &DeliveryLegJob,
    claim: Option<&DeliveryClaim>,
    clear_hash_on_total_failure: bool,
) -> Result<SubmitOutcome, SubmitError> {
    let delivery_id = job.delivery_id;
    match crate::services::delivery::runner::execute_leg(state, job, true).await {
        Ok(outcome) => {
            if outcome.failed != 0 || outcome.pending != 0 {
                let clear_hash = clear_hash_on_total_failure && outcome.delivered == 0;
                release_sync_failure(state, delivery_id, claim, None, clear_hash).await;
            }
            Ok(SubmitOutcome::SyncFinished {
                delivery_id,
                delivered: outcome.delivered,
                failed: outcome.failed,
                pending: outcome.pending,
            })
        }
        Err(error) => {
            tracing::warn!(error = %error, delivery_id, "同步回退执行失败");
            release_sync_failure(
                state,
                delivery_id,
                claim,
                Some(job.leg_id),
                clear_hash_on_total_failure,
            )
            .await;
            Err(SubmitError::Database)
        }
    }
}

struct TargetSnapshot {
    binding_id: Option<i64>,
    platform_target: Option<String>,
    target_hash: String,
    target_label: String,
}

fn target_snapshot(
    loaded: &LoadedChannel,
    leg: &LegPlan,
    target: &PlannedTarget,
    secret_key: Option<&str>,
) -> Result<TargetSnapshot, SubmitError> {
    match target.kind {
        TargetKind::Recipient => {
            let label = target
                .recipient_id
                .and_then(|id| loaded.recipients.get(&id))
                .map(|recipient| recipient.name.clone())
                .unwrap_or_else(|| "接收人".to_string());
            let Some(binding) = target
                .binding_id
                .and_then(|id| loaded.bindings.get(&id))
                .filter(|binding| {
                    binding.recipient_id == target.recipient_id.unwrap_or_default()
                        && binding.delivery_account_id == leg.delivery_account_id
                })
            else {
                return Ok(TargetSnapshot {
                    binding_id: None,
                    platform_target: None,
                    target_hash: hash_token(&format!(
                        "unbound:{}:{}",
                        leg.provider.as_str(),
                        target.logical_target_id
                    )),
                    target_label: label,
                });
            };
            Ok(TargetSnapshot {
                binding_id: Some(binding.id),
                platform_target: Some(binding.platform_user_id.clone()),
                target_hash: binding.platform_user_hash.clone(),
                target_label: label,
            })
        }
        TargetKind::QqGroup => {
            let group_id = target
                .qq_group_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| SubmitError::Invalid("QQ 群目标为空".to_string()))?;
            if !crate::services::qq::is_valid_target(group_id) {
                return Err(SubmitError::Invalid(
                    "QQ 群 group_openid 只能包含字母、数字、下划线与连字符，且不超过 128 字符"
                        .to_string(),
                ));
            }
            Ok(TargetSnapshot {
                binding_id: None,
                platform_target: Some(
                    try_encrypt_secret(group_id, secret_key)
                        .map_err(|_| SubmitError::Unavailable("QQ 群目标加密失败".to_string()))?,
                ),
                target_hash: hash_token(group_id),
                target_label: format!("QQ 群 {}", mask_secret(group_id)),
            })
        }
    }
}

/// 提交前确认快照内全部账号凭据可解密，避免请求成功后才在 worker 中失败。
fn preflight_credentials(
    loaded: &LoadedChannel,
    secret_key: Option<&str>,
) -> Result<(), SubmitError> {
    for account in loaded.accounts.values() {
        match account.account.provider.as_str() {
            "qq" => {
                let Some(qq) = account.qq.as_ref() else {
                    tracing::warn!(account_id = account.account.id, "QQ 投递账号缺少私有配置");
                    return Err(SubmitError::Unavailable("投递配置不可用".to_string()));
                };
                if decrypt_secret(&qq.qq_app_secret, secret_key).is_err() {
                    tracing::warn!(account_id = account.account.id, "QQ 投递账号密钥无法解密");
                    return Err(SubmitError::Unavailable("投递配置不可用".to_string()));
                }
            }
            "wechat_ilink" => {
                let Some(wechat) = account.wechat.as_ref() else {
                    tracing::warn!(account_id = account.account.id, "微信投递账号缺少私有配置");
                    return Err(SubmitError::Unavailable("投递配置不可用".to_string()));
                };
                if decrypt_secret(&wechat.bot_token, secret_key).is_err() {
                    tracing::warn!(account_id = account.account.id, "微信机器人 token 无法解密");
                    return Err(SubmitError::Unavailable("投递配置不可用".to_string()));
                }
                if let Some(owner) = wechat.ilink_user_id.as_deref()
                    && !owner.is_empty()
                    && decrypt_secret(owner, secret_key).is_err()
                {
                    tracing::warn!(account_id = account.account.id, "微信扫码用户 ID 无法解密");
                    return Err(SubmitError::Unavailable("投递配置不可用".to_string()));
                }
            }
            _ => {
                tracing::warn!(
                    account_id = account.account.id,
                    provider = %account.account.provider,
                    "投递账号 provider 不受支持"
                );
                return Err(SubmitError::Unavailable("投递配置不可用".to_string()));
            }
        }
    }
    Ok(())
}

fn logical_target_count(plan: &DeliveryPlan) -> i32 {
    let mut ids = HashSet::new();
    for leg in &plan.legs {
        for target in &leg.targets {
            ids.insert(target.logical_target_id);
        }
    }
    ids.len() as i32
}

async fn build_job_from_leg(
    state: &AppState,
    delivery_id: i64,
    leg_id: i64,
    owner_user_id: i64,
    provider: Provider,
    delivery_account_id: i64,
    content: RenderedLegContent,
) -> Result<crate::services::delivery::job::DeliveryLegJob, SubmitError> {
    let target_ids =
        queries::delivery_leg_targets::list_retryable_ids_for_leg(&state.pool, leg_id).await?;
    if target_ids.is_empty() {
        return Err(SubmitError::Unavailable("投递目标写入后不可用".to_string()));
    }
    crate::services::delivery::job::DeliveryLegJob::new(
        delivery_id,
        leg_id,
        provider,
        delivery_account_id,
        owner_user_id,
        target_ids,
        content,
        Utc::now().timestamp(),
    )
    .map_err(|error| SubmitError::Unavailable(error.to_string()))
}
