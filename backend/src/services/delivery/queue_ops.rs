//! delivery leg 的队列派发与状态回写。

use chrono::Utc;

use crate::db::queries;
use crate::services::delivery::job::{DeliveryLegJob, JobError, RenderedLegContent};
use crate::services::queue::QueueError;
use crate::state::AppState;

/// 一次 leg 派发结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegDispatch {
    /// 本次写入队列。
    Queued,
    /// 稳定幂等键已存在，等价于已派发。
    Duplicate,
    /// leg 已进入终态或已被取消。
    Skipped,
}

/// 派发错误。
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    /// 数据库操作失败。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 任务字段非法。
    #[error(transparent)]
    Job(#[from] JobError),
    /// 队列不可用。
    #[error(transparent)]
    Queue(#[from] QueueError),
}

/// 按数据库中的 leg 与 target 构造稳定任务并派发。
pub async fn dispatch_leg(
    state: &AppState,
    delivery_id: i64,
    leg_id: i64,
    content: RenderedLegContent,
) -> Result<LegDispatch, DispatchError> {
    let Some(leg) = queries::delivery_legs::find_by_id(&state.pool, leg_id).await? else {
        return Ok(LegDispatch::Skipped);
    };
    if leg.delivery_id != delivery_id || leg.status == "succeeded" || leg.status == "cancelled" {
        return Ok(LegDispatch::Skipped);
    }
    let Some(delivery) = queries::deliveries::find_by_id(&state.pool, delivery_id).await? else {
        return Ok(LegDispatch::Skipped);
    };
    let target_ids =
        queries::delivery_leg_targets::list_retryable_ids_for_leg(&state.pool, leg_id).await?;
    if target_ids.is_empty() && leg.status != "not_needed" {
        return Ok(LegDispatch::Skipped);
    }
    let provider = leg
        .provider
        .parse::<crate::services::delivery::domain::Provider>()
        .map_err(JobError::InvalidProvider)?;
    let Some(account_id) = leg.delivery_account_id else {
        return Ok(LegDispatch::Skipped);
    };
    let job = DeliveryLegJob::new(
        delivery.id,
        leg.id,
        provider,
        account_id,
        delivery.owner_user_id,
        target_ids,
        content,
        Utc::now().timestamp(),
    )?;
    let key = crate::services::queue::leg_dedupe_key(delivery_id, leg_id);
    let Some(queue) = state.queue.as_ref() else {
        record_dispatch(
            state,
            leg_id,
            false,
            Some("queue_unavailable"),
            Some("推送队列未配置"),
        )
        .await?;
        return Err(DispatchError::Queue(QueueError::Backend(
            "推送队列未配置".to_string(),
        )));
    };
    // 仅复制当前上限快照，释放读锁后再进入异步入队流程。
    let (max_pending, max_pending_per_user) = {
        let settings = state.settings();
        (
            settings.push_queue_max(),
            settings.push_queue_max_per_user(),
        )
    };
    match queue
        .enqueue(job, &key, max_pending, max_pending_per_user)
        .await
    {
        Ok(written) => {
            record_dispatch(state, leg_id, true, None, None).await?;
            Ok(if written {
                LegDispatch::Queued
            } else {
                LegDispatch::Duplicate
            })
        }
        Err(err) => {
            record_dispatch(
                state,
                leg_id,
                false,
                Some("queue_unavailable"),
                Some(&err.to_string()),
            )
            .await?;
            Err(DispatchError::Queue(err))
        }
    }
}

/// 回写派发状态与尝试次数。
pub async fn record_dispatch(
    state: &AppState,
    leg_id: i64,
    queued: bool,
    error_code: Option<&str>,
    error_message: Option<&str>,
) -> Result<(), sqlx::Error> {
    queries::delivery_legs::update_dispatch(
        &state.pool,
        leg_id,
        if queued { "queued" } else { "failed" },
        error_code,
        error_message,
        Utc::now().naive_utc(),
    )
    .await?;
    Ok(())
}

/// 一次维护补派汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// 成功写入或幂等命中数量。
    pub dispatched: usize,
    /// 无可派发目标或已终结而跳过。
    pub skipped: usize,
    /// 本轮失败数量。
    pub failed: usize,
}

/// 扫描 ready/failed leg 并补派。
///
/// 任务内容从 `deliveries` 快照重建；同一 leg 始终使用稳定幂等键，因此重复
/// 扫描不会产生第二个任务。单条 leg 失败或跳过只记录并等待下一轮；每次尝试
/// 都会推进轮转顺序，避免持续失败或跳过的记录占满扫描上限而饿死后续 leg。
pub async fn redispatch_ready_legs(
    state: &AppState,
    limit: i64,
) -> Result<RecoveryReport, DispatchError> {
    let legs = queries::delivery_legs::list_ready_for_dispatch(&state.pool, limit).await?;
    let mut report = RecoveryReport::default();
    for leg in legs {
        let Some(delivery) = queries::deliveries::find_by_id(&state.pool, leg.delivery_id).await?
        else {
            queries::delivery_legs::touch_dispatch_attempt(
                &state.pool,
                leg.id,
                Utc::now().naive_utc(),
            )
            .await?;
            report.skipped += 1;
            continue;
        };
        let Some(delivery_account_id) = leg.delivery_account_id else {
            record_dispatch(
                state,
                leg.id,
                false,
                Some("account_missing"),
                Some("投递 leg 缺少账号"),
            )
            .await?;
            report.failed += 1;
            continue;
        };
        let content = RenderedLegContent {
            msg_type: delivery.content_msg_type,
            content: delivery.content_text.clone().unwrap_or_default(),
            markdown: delivery.content_markdown.clone(),
        };
        match dispatch_leg(state, leg.delivery_id, leg.id, content).await {
            Ok(LegDispatch::Queued | LegDispatch::Duplicate) => report.dispatched += 1,
            Ok(LegDispatch::Skipped) => {
                queries::delivery_legs::touch_dispatch_attempt(
                    &state.pool,
                    leg.id,
                    Utc::now().naive_utc(),
                )
                .await?;
                report.skipped += 1;
            }
            Err(DispatchError::Queue(error)) => {
                tracing::warn!(
                    error = %error,
                    delivery_id = leg.delivery_id,
                    leg_id = leg.id,
                    delivery_account_id,
                    "维护补派 leg 失败，等待下一轮"
                );
                report.failed += 1;
            }
            Err(DispatchError::Database(error)) => return Err(DispatchError::Database(error)),
            Err(DispatchError::Job(error)) => {
                tracing::error!(
                    error = %error,
                    delivery_id = leg.delivery_id,
                    leg_id = leg.id,
                    "维护补派任务字段非法"
                );
                queries::delivery_legs::touch_dispatch_attempt(
                    &state.pool,
                    leg.id,
                    Utc::now().naive_utc(),
                )
                .await?;
                report.failed += 1;
            }
        }
    }
    Ok(report)
}
