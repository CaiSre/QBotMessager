//! 推送 worker：apalis + MySQL 队列，按频控节奏执行 Webhook 推送任务。
//!
//! 与 Web 进程共用 [`AppState`]。频控按投递账号稳定身份分片（QQ 为
//! `qq:{host}:{appid}`，微信为 `wechat_ilink:{ilink_bot_id}`）：同一投递账号只由
//! 一个分片（一个 worker）消费，进程内限流器语义与单进程一致。`WORKER_SHARDS == 1`
//! 时行为与旧版完全相同。
//!
//! 设计要点：
//! - 任务超时 180s、重试 2 次（最多 3 次尝试）、固定 5s 重试间隔；
//! - 运行期设置：`all`/`web` 模式与 HTTP 共享同一份 `AppState`，管理端 PATCH
//!   即时生效，worker 不做周期 reload（避免整体覆盖共享 `RwLock` 与 PATCH 竞争）；
//!   `worker` 拆分模式进程收不到 PATCH，因此每 60s 只读重载（`load_readonly`）
//!   并重建限流器，不导入环境变量写库；
//! - 定期清理 `sent_guards` 过期行、入队过期任务与 jobs 表终态行；
//! - 启动时先校验数据库中的分片拓扑与活跃租约，未排空前拒绝切换；只清理历史
//!   终态任务，并按租约回收崩溃残留的 worker 注册行与在跑任务。

use std::sync::Arc;
use std::time::Duration;

use apalis::prelude::{
    Attempt, BackendExt, Data, Strategy, Task, WorkerBuilder, WorkerBuilderExt, WorkerContext,
};
use apalis_mysql::MySqlStorage;
use chrono::Utc;
use sqlx::MySqlPool;
use tokio::task::JoinHandle;
use tokio_stream::StreamExt as _;
use tower::retry::Policy;

use crate::config::AppMode;
use crate::crypto::decrypt_secret;
use crate::db::queries;
use crate::error::AppError;
use crate::services::alerts::{self, criteria};
use crate::services::delivery::job::DeliveryLegJob;
use crate::services::delivery::queue_ops;
use crate::services::delivery::runner::{aggregate_delivery, execute_leg};
use crate::services::mail;
use crate::services::push::wechat_notice_outcome;
use crate::services::queue::{
    JOB_RETRIES, RegistrationRecoveryError, activate_push_topology, all_worker_names,
    ensure_no_legacy_active_jobs, job_retry_delay, job_timeout, purge_expired_pending,
    purge_failed_jobs, purge_stale_shard_jobs, queue_name, recover_worker_registration,
    release_worker_registration, vacuum_finished, worker_name,
};
use crate::services::retention;
use crate::services::wechat::production::process_due_wechat_retries;
use crate::services::wechat::{
    ApiBase, BotCredentials, BotToken, ClientSettings, KeepaliveClaim, NoticeSendOutcome,
    PollerHealthUpdate, UserId, WechatClient, WechatHealthStore, WechatNoticeService,
    WechatPendingStore, WechatQuotaPolicy, stable_client_id,
};
use crate::state::AppState;

/// worker 并发数：频控由进程内限流器串行化，并发只用于让不同机器人互不阻塞。
pub const WORKER_CONCURRENCY: usize = 8;
/// worker-only 模式下同步库内运行期设置的间隔（秒）。
pub const SETTINGS_REFRESH_SECONDS: u64 = 60;
/// 过期守卫清理间隔（秒）。
pub const SENT_GUARD_CLEANUP_SECONDS: u64 = 300;
/// 入队过期任务清理间隔（秒）。
pub const EXPIRED_JOBS_PURGE_SECONDS: u64 = 60;
/// 已终结任务行（Done/Killed/Failed）清理间隔（秒）。
pub const VACUUM_INTERVAL_SECONDS: u64 = 3600;
/// 未派发或派发失败的 leg 补派间隔（秒）。
pub const LEG_DISPATCH_RECOVERY_SECONDS: u64 = 60;
/// 运维告警评估间隔（秒）。
pub const ALERT_EVALUATION_SECONDS: u64 = 60;
/// 微信待补发到期与后续保活调度的维护间隔（秒）。
pub const WECHAT_CONTEXT_MAINTENANCE_SECONDS: u64 = 60;
/// 单轮保活调度的最大绑定数。
const WECHAT_KEEPALIVE_BATCH_SIZE: i64 = 50;
/// 空闲时轮询队列的间隔（毫秒）。
///
/// MySQL 没有类似 PG LISTEN/NOTIFY 的入队通知，默认只有 30 秒心跳会顺带查库，
/// 单条推送的拾取延迟会拉到整整一个心跳周期；这里用短轮询把空闲拾取
/// 压到亚秒级。与 apalis 官方共享轮询器的默认值一致。
pub const QUEUE_POLL_INTERVAL_MS: u64 = 100;

/// worker 错误类型。
pub type WorkerError = Box<dyn std::error::Error + Send + Sync>;

/// worker 任务可提取的共享状态。
pub type WorkerData = Data<Arc<AppState>>;

/// 固定间隔重试策略。
///
/// apalis 自带的 [`apalis::layers::retry::RetryPolicy`] 立即重试；这里固定间隔 5 秒，
/// 这里用 tower 的 `Policy` 返回一个 sleep future 实现同样的语义。
#[derive(Debug, Clone)]
struct FixedDelayRetryPolicy {
    retries: usize,
    delay: Duration,
}

impl FixedDelayRetryPolicy {
    /// 额外重试次数与每次重试前的等待时间。
    fn new(retries: usize, delay: Duration) -> Self {
        Self { retries, delay }
    }
}

impl<T, Res, Err> Policy<Task<T>, Res, Err> for FixedDelayRetryPolicy
where
    T: Clone,
{
    type Future = tokio::time::Sleep;

    fn retry(&mut self, req: &mut Task<T>, result: &mut Result<Res, Err>) -> Option<Self::Future> {
        // 与 apalis 自带策略一致：正在关停时不再重试，避免 5 秒等待拖慢优雅退出。
        if let Some(worker) = req.data().get::<WorkerContext>()
            && worker.is_shutting_down()
        {
            return None;
        }
        if result.is_ok() {
            return None;
        }
        // attempt 在每次执行前自增：第 1 次失败后 attempt = 1。
        // `<= retries` 对应「重试 retries 次」（共 retries + 1 次尝试）。
        if req.attempt() > self.retries {
            return None;
        }
        tracing::warn!(
            attempt = req.attempt(),
            delay_seconds = self.delay.as_secs(),
            "推送任务失败，等待重试"
        );
        Some(tokio::time::sleep(self.delay))
    }

    fn clone_request(&mut self, req: &Task<T>) -> Option<Task<T>> {
        Some(req.clone())
    }
}

/// 启动 worker：建表、按分片回收租约，然后为每个分片运行一个 apalis worker，
/// 各 worker 共享同一 [`AppState`]。
pub async fn run(state: Arc<AppState>) -> Result<(), AppError> {
    MySqlStorage::<()>::setup(&state.pool)
        .await
        .map_err(|err| AppError::internal(format!("初始化推送队列表失败：{err}")))?;
    if let Err(err) = ensure_no_legacy_active_jobs(&state.pool).await {
        tracing::error!(error = %err, "推送队列启动校验失败，拒绝启动");
        return Err(AppError::internal("推送队列启动校验失败"));
    }

    let shards = state.config.worker_shards.max(1);
    let heartbeat_seconds = apalis_mysql::Config::default().heartbeat_interval.as_secs();

    if let Err(err) = activate_push_topology(&state.pool, shards, heartbeat_seconds).await {
        tracing::error!(error = %err, shards, "推送分片拓扑校验失败，拒绝启动");
        return Err(AppError::internal("推送分片拓扑校验失败，拒绝启动"));
    }

    // 多分片部署需要每个 worker 进程显式声明自己负责的分片，且跨进程全覆盖；
    // 未显式设置时只消费分片 0，这里只提示不报错（多容器部署时单进程覆盖子集是正常的）。
    if shards > 1 {
        let explicit_index = std::env::var("WORKER_SHARD_INDEX")
            .ok()
            .is_some_and(|value| !value.trim().is_empty());
        if !explicit_index {
            tracing::warn!(
                shards,
                "WORKER_SHARDS > 1 但未显式设置 WORKER_SHARD_INDEX：本进程只消费分片 0；\
                 多进程部署需为每个 worker 显式配置分片并确保所有分片被覆盖"
            );
        }
    }

    // 拓扑校验已保证旧队列没有活跃任务；这里只清理终态行，防线独立于启动校验。
    match purge_stale_shard_jobs(&state.pool, shards).await {
        Ok(removed) if removed > 0 => {
            tracing::info!(removed, "已清理不属于当前分片的历史推送任务行");
        }
        Ok(_) => {}
        Err(err) => {
            tracing::error!(error = %err, "清理历史分片终态任务行失败，拒绝启动");
            return Err(AppError::internal("清理历史分片终态任务行失败"));
        }
    }

    // 每个分片使用独立的 worker 名与队列；先按租约回收旧进程的注册与在跑任务。
    // 崩溃残留的注册行会让 apalis 拒绝注册（WorkerAlreadyExists），worker 随即
    // 退出。租约未过期说明另一实例仍可能在运行，此时 fail-closed 直接退出，
    // 绝不抢任务。
    for shard in &state.config.worker_shard_indices {
        let name = worker_name(shards, *shard);
        match recover_worker_registration(&state.pool, &name, heartbeat_seconds).await {
            Ok(requeued) => {
                if requeued > 0 {
                    tracing::info!(shard = *shard, requeued, "已回收崩溃残留的推送任务");
                }
            }
            Err(RegistrationRecoveryError::LeaseActive(name, age)) => {
                tracing::error!(
                    worker = %name,
                    heartbeat_age_seconds = age,
                    lease_seconds = crate::services::queue::lease_seconds(heartbeat_seconds),
                    "worker 租约仍有效，判定另一实例仍在运行，拒绝启动以避免重复消费"
                );
                return Err(AppError::internal(
                    "推送 worker 的租约仍被占用，拒绝重复启动",
                ));
            }
            Err(err) => {
                tracing::error!(error = %err, "回收崩溃残留的 worker 注册失败，拒绝启动");
                return Err(AppError::internal("回收崩溃残留的 worker 注册失败"));
            }
        }
    }

    // 服务停摆期间积压的旧任务不应在重启后集中补发（清理覆盖全部分片）。
    if let Err(err) = purge_expired_pending(&state.pool, shards).await {
        tracing::error!(error = %err, "清理过期的排队推送任务失败，拒绝启动");
        return Err(AppError::internal("清理过期的排队推送任务失败"));
    }

    // 定时任务每个进程只启动一份，避免因多分片重复执行清理造成竞争。
    // worker-only 进程收不到管理端 PATCH，需周期同步运行期设置并重建限流器；
    // all/web 与 HTTP 共享 AppState，保持不做周期 reload（避免写回旧快照）。
    let settings_task =
        (state.config.app_mode == AppMode::Worker).then(|| spawn_settings_refresh(state.clone()));
    let cleanup_task = spawn_sent_guard_cleanup(state.clone());
    let purge_task = spawn_expired_jobs_purge(state.clone());
    let dispatch_task = spawn_leg_dispatch_recovery(state.clone());
    let vacuum_task = spawn_jobs_vacuum(state.clone());
    let retention_task =
        owns_retention(&state.config.worker_shard_indices).then(|| spawn_retention(state.clone()));
    let alert_task = spawn_alert_evaluation(state.clone());
    let wechat_task = spawn_wechat_context_maintenance(state.clone());

    // 每个分片一个 apalis worker；任一异常退出即 fail-closed。
    let mut workers = tokio::task::JoinSet::new();
    for shard in state.config.worker_shard_indices.clone() {
        let shard_state = state.clone();
        workers.spawn(async move { run_shard(shard_state, shard).await });
    }

    let mut failure: Option<AppError> = None;
    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::error!(error = %err, "分片推送 worker 异常退出，进程跟随退出");
                failure = Some(err);
                workers.abort_all();
                break;
            }
            Err(err) if err.is_cancelled() => {}
            Err(err) => {
                let err = AppError::internal(format!("分片推送 worker 任务终止：{err}"));
                tracing::error!(error = %err, "分片推送 worker 任务终止，进程跟随退出");
                failure = Some(err);
                workers.abort_all();
                break;
            }
        }
    }
    drop(workers);

    // worker 进入优雅停止后会等待在跑任务完成；定时任务没有收尾动作，直接取消。
    if let Some(task) = settings_task {
        task.abort();
    }
    cleanup_task.abort();
    purge_task.abort();
    dispatch_task.abort();
    vacuum_task.abort();
    if let Some(task) = retention_task {
        task.abort();
    }
    alert_task.abort();
    wechat_task.abort();

    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// 进程关停边界的幂等兜底：回拨本进程各分片的 worker 租约。
///
/// 正常情况下租约由 [`run_shard`] 在 worker 优雅停止后释放；这里在进程确认
/// worker 已结束或已中止后补一次释放，处理分片内 CAS 与心跳写入竞争。重复
/// 调用是安全的：若租约已被回拨，本次不会命中行，也不覆盖新实例心跳。
pub async fn release_worker_leases(state: &AppState) {
    let shards = state.config.worker_shards.max(1);
    let heartbeat_seconds = apalis_mysql::Config::default().heartbeat_interval.as_secs();
    for shard in &state.config.worker_shard_indices {
        let name = worker_name(shards, *shard);
        if let Err(err) = release_worker_registration(&state.pool, &name, heartbeat_seconds).await {
            tracing::warn!(error = %err, worker = %name, "兜底释放 worker 租约失败");
        }
    }
}

/// 运行单个分片的 apalis worker，直到收到关停信号。
async fn run_shard(state: Arc<AppState>, shard: u32) -> Result<(), AppError> {
    let shards = state.config.worker_shards.max(1);
    let queue = queue_name(shards, shard);
    let name = worker_name(shards, shard);
    let heartbeat_seconds = apalis_mysql::Config::default().heartbeat_interval.as_secs();

    let config = apalis_mysql::Config::default().queue(&queue);
    let backend = MySqlStorage::<DeliveryLegJob>::new(&state.pool).with_config(config);

    // 双驱动拾取：入队通知优先（Webhook 入队成功即唤醒，拾取延迟压到通知
    // 投递 + 一次查库），间隔轮询兜底（通知因通道满或无人订阅丢失时，
    // 空闲拾取仍有一个轮询周期上限）。通知与间隔都在 worker 空闲停车时才
    // 生效；繁忙时批量拾取本来就无停顿。
    // 拆分部署下入队广播只在同一进程内有效，跨进程收不到通知，worker 实际
    // 仅依赖这里的间隔轮询（100ms），任务不丢。
    let strategy = match state.queue.as_ref().map(|q| q.wake_receiver()) {
        Some(receiver) => {
            let stream = tokio_stream::wrappers::BroadcastStream::new(receiver);
            // 丢弃 Lagged 残帧后继续等待下一条通知，不让策略因缺帧退出。
            let stream = stream.filter_map(|result| match result {
                Ok(()) => Some(()),
                Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(_)) => {
                    // 落帧说明突发入队超过通道容量：任务已入库，下一次轮询兜底。
                    tracing::debug!("入队通知通道积压落帧，等待间隔轮询兜底拾取");
                    None
                }
            });
            Strategy::new()
                .stream(stream)
                .interval(Duration::from_millis(QUEUE_POLL_INTERVAL_MS))
        }
        None => Strategy::new().interval(Duration::from_millis(QUEUE_POLL_INTERVAL_MS)),
    };
    let backend = backend.poll_with_strategy(strategy);

    // 重试不额外占用并发槽，每次尝试在处理器内部独立计时。
    let worker = WorkerBuilder::new(name.clone())
        .backend(backend)
        .data(state.clone())
        .concurrency(WORKER_CONCURRENCY)
        .retry(FixedDelayRetryPolicy::new(JOB_RETRIES, job_retry_delay()))
        .build(push_delivery_leg);

    tracing::info!(
        shard,
        shards,
        queue = %queue,
        worker = %name,
        concurrency = WORKER_CONCURRENCY,
        timeout_seconds = job_timeout().as_secs(),
        retries = JOB_RETRIES,
        "推送 worker 已启动"
    );

    let result = worker.run_until(shutdown_signal()).await;

    // 仅优雅停止（run 返回 Ok）后主动过期租约：下次启动可立即回收，不必等满
    // 一个租约窗口。异常退出不释放，避免毒丸任务导致「重启即回收→再崩溃」的
    // 快速循环；崩溃时租约保护仍然生效。
    if result.is_ok() {
        match release_worker_registration(&state.pool, &name, heartbeat_seconds).await {
            Ok(0) => {
                tracing::warn!(worker = %name, "释放 worker 租约未命中，等待进程关停兜底");
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, worker = %name, "释放 worker 租约失败");
            }
        }
    }

    result.map_err(|err| AppError::internal(format!("推送 worker（{name}）异常退出：{err}")))
}

/// 投递 leg 任务处理器。
pub async fn push_delivery_leg(
    job: DeliveryLegJob,
    state: WorkerData,
    attempt: Attempt,
) -> Result<(), WorkerError> {
    if !job.is_current() {
        tracing::warn!(
            delivery_id = job.delivery_id,
            leg_id = job.leg_id,
            job_version = job.job_version,
            "拒绝执行非当前版本的投递任务，避免静默吞掉"
        );
        return Err(format!(
            "投递任务版本不兼容：delivery={} leg={} job_version={}",
            job.delivery_id, job.leg_id, job.job_version
        )
        .into());
    }
    let state = state.0.clone();
    // 将超时作为处理器错误返回，让 apalis 生命周期记录 Failed。外层超时直接
    // 丢弃处理器 future 时，最后一次尝试可能只留下 Running 状态。
    let final_attempt = attempt.current() > JOB_RETRIES;
    let outcome = tokio::time::timeout(job_timeout(), execute_leg(&state, &job, final_attempt))
        .await
        .map_err(|_| "执行投递 leg 超时")?
        .map_err(|err| format!("执行投递 leg 失败：{err}"))?;
    if outcome.any_retryable {
        return Err(format!(
            "投递 leg 存在可重试失败，等待重试：delivery={} leg={}",
            job.delivery_id, job.leg_id
        )
        .into());
    }
    if outcome.failed > 0 {
        tracing::warn!(
            delivery_id = job.delivery_id,
            leg_id = job.leg_id,
            provider = ?job.provider,
            delivered = outcome.delivered,
            failed = outcome.failed,
            pending = outcome.pending,
            login_expired = outcome.login_expired,
            "投递 leg 存在不可重试失败"
        );
    }
    Ok(())
}

/// 清理 `sent_guards` 中的过期行。
pub async fn cleanup_sent_guards(state: WorkerData) -> Result<(), WorkerError> {
    let state = state.0.clone();
    let removed = state
        .sent_guard
        .cleanup_expired()
        .await
        .map_err(|err| format!("清理推送守卫失败：{err}"))?;
    if removed > 0 {
        tracing::debug!(removed, "已清理过期的推送守卫");
    }
    Ok(())
}

/// 清理已终结的队列任务行（Done/Killed/耗尽重试的 Failed）。
pub async fn vacuum_finished_jobs(state: WorkerData) -> Result<(), WorkerError> {
    let state = state.0.clone();
    let removed = vacuum_finished(&state.pool, state.config.worker_shards.max(1))
        .await
        .map_err(|err| format!("清理终态队列任务失败：{err}"))?;
    if removed > 0 {
        tracing::info!(removed, "已清理终态的推送任务行");
    } else {
        tracing::debug!("终态推送任务行清理：无可清理行");
    }
    Ok(())
}

/// 清理入队超过保留期仍未开始的任务。
pub async fn purge_expired_jobs(state: WorkerData) -> Result<(), WorkerError> {
    let state = state.0.clone();
    let removed = purge_expired_pending(&state.pool, state.config.worker_shards.max(1))
        .await
        .map_err(|err| format!("清理过期排队任务失败：{err}"))?;
    if removed > 0 {
        tracing::info!(removed, "已清理过期的排队推送任务");
    }
    Ok(())
}

/// 同步库内运行期设置并重建限流器。
///
/// 仅在 `worker` 拆分模式使用：该进程没有 HTTP，收不到管理端的 PATCH 更新。
pub async fn refresh_runtime_settings(state: WorkerData) -> Result<(), WorkerError> {
    let state = state.0.clone();
    // 先读出副本再在锁外做数据库 IO，避免长时间占用共享写锁。
    let mut next = state.settings().clone();
    if let Err(err) = next
        .load_readonly(&state.pool, &state.config.qq_allowed_hosts)
        .await
    {
        return Err(format!("同步系统设置失败：{err}").into());
    }
    next.apply_side_effects(&state.limiters, &state.login_limiter, &state.issue_limiter);
    *state
        .runtime
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
    Ok(())
}

/// 评估固定窗口告警；指标消失时自动解除对应站内告警。
pub async fn evaluate_alerts(state: WorkerData) -> Result<(), WorkerError> {
    let state = state.0.clone();
    let now = Utc::now().naive_utc();
    let names = all_worker_names(state.config.worker_shards.max(1));
    let snapshot = criteria::collect_snapshot(&state.pool, &names, now)
        .await
        .map_err(|err| format!("采集运维告警指标失败：{err}"))?;
    let signals = criteria::evaluate_snapshot(&snapshot, now);
    let settings = state.settings().clone();
    let mut send = move |to: String, subject: String, body: String| {
        let settings = settings.clone();
        async move { mail::send_mail(&settings, &to, &subject, &body, None).await }
    };
    let report = alerts::sync_alerts(&state.pool, signals, now, &mut send)
        .await
        .map_err(|err| format!("同步运维告警失败：{err}"))?;
    if report.raised > 0 || report.resolved > 0 || report.emails_sent > 0 {
        tracing::info!(
            raised = report.raised,
            resolved = report.resolved,
            emails_sent = report.emails_sent,
            "已同步运维告警"
        );
    }
    Ok(())
}

/// 启动运行期设置刷新定时任务（仅 worker-only 模式；首个 tick 立即执行一次）。
fn spawn_settings_refresh(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let data = Data(state);
        let mut ticker = tokio::time::interval(Duration::from_secs(SETTINGS_REFRESH_SECONDS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(err) = refresh_runtime_settings(data.clone()).await {
                tracing::warn!(error = %err, "worker 同步系统设置失败");
            }
        }
    })
}

/// 启动入队过期任务清理定时任务（首个 tick 立即执行一次）。
fn spawn_expired_jobs_purge(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let data = Data(state);
        let mut ticker = tokio::time::interval(Duration::from_secs(EXPIRED_JOBS_PURGE_SECONDS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(err) = purge_expired_jobs(data.clone()).await {
                tracing::warn!(error = %err, "worker 清理过期排队任务失败");
            }
        }
    })
}

/// 启动未派发 leg 补派定时任务（首个 tick 立即执行一次）。
fn spawn_leg_dispatch_recovery(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(LEG_DISPATCH_RECOVERY_SECONDS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(error) = purge_failed_jobs(&state.pool, state.config.worker_shards).await {
                tracing::warn!(%error, "收敛重试耗尽的投递任务失败，等待下一轮");
            }
            match queue_ops::redispatch_ready_legs(&state, 200).await {
                Ok(report) if report.failed > 0 => tracing::warn!(
                    dispatched = report.dispatched,
                    skipped = report.skipped,
                    failed = report.failed,
                    "投递 leg 补派部分失败，等待下一轮"
                ),
                Ok(report) if report.dispatched > 0 => tracing::info!(
                    dispatched = report.dispatched,
                    skipped = report.skipped,
                    "已补派投递 leg"
                ),
                Ok(_) => {}
                Err(err) => tracing::warn!(error = %err, "扫描待补派投递 leg 失败"),
            }
        }
    })
}

/// 启动过期守卫清理定时任务。
fn spawn_sent_guard_cleanup(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let data = Data(state);
        let mut ticker = tokio::time::interval(Duration::from_secs(SENT_GUARD_CLEANUP_SECONDS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(err) = cleanup_sent_guards(data.clone()).await {
                tracing::warn!(error = %err, "worker 清理过期推送守卫失败");
            }
        }
    })
}

/// 启动终态任务行清理定时任务（首个 tick 立即执行一次）。
fn spawn_jobs_vacuum(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let data = Data(state);
        let mut ticker = tokio::time::interval(Duration::from_secs(VACUUM_INTERVAL_SECONDS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(err) = vacuum_finished_jobs(data.clone()).await {
                tracing::warn!(error = %err, "worker 清理终态推送任务失败");
            }
        }
    })
}

fn owns_retention(shards: &[u32]) -> bool {
    shards.contains(&0)
}

/// 由分片 0 所在进程执行全库数据保留清理，首轮立即执行，之后按运行期设置调度。
fn spawn_retention(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(retention::run(state.pool.clone(), state.runtime.clone()))
}

/// 定期收敛待补发到期状态，并重新汇总受影响的 delivery。
fn spawn_wechat_context_maintenance(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker =
            tokio::time::interval(Duration::from_secs(WECHAT_CONTEXT_MAINTENANCE_SECONDS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let now = Utc::now();
            let notices = WechatNoticeService::new(state.pool.clone());
            match notices.expire_stale_pre_expiry(now).await {
                Ok(expired) if expired > 0 => {
                    tracing::info!(expired, "已清理窗口结束的微信提前提醒")
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(error = %error, "清理微信提前提醒窗口失败");
                }
            }
            let pending =
                WechatPendingStore::new(state.pool.clone(), state.config.app_secret_key.clone());
            match pending.expire_due(now).await {
                Ok(delivery_ids) => {
                    for delivery_id in delivery_ids {
                        if let Err(error) = aggregate_delivery(&state.pool, delivery_id).await {
                            tracing::warn!(
                                error = %error,
                                delivery_id,
                                "待补发到期后汇总 delivery 失败"
                            );
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "处理微信待补发到期失败");
                }
            }
            match process_due_wechat_retries(&state, now, WECHAT_KEEPALIVE_BATCH_SIZE).await {
                Ok(processed) if processed > 0 => {
                    tracing::info!(processed, "已自动重试到期的微信待补发与恢复确认")
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(error = %error, "自动重试微信待补发与恢复确认失败");
                }
            }
            process_due_wechat_keepalive(&state, now).await;
        }
    })
}

async fn process_due_wechat_keepalive(state: &AppState, now: chrono::DateTime<Utc>) {
    let settings = state.settings().clone();
    let quota_policy = WechatQuotaPolicy {
        send_limit: settings.wechat_context_token_send_limit(),
        reminder_at: settings.wechat_context_token_reminder_at(),
    };
    let client_settings = ClientSettings::from_setting(settings.wechat_ilink_channel_version());
    let notices = WechatNoticeService::new(state.pool.clone());
    let pool = state.pool.clone();
    let secret_key = state.config.app_secret_key.clone();
    let http = state.http.clone();
    let state_ref = state;
    let result = notices
        .send_due_keepalive(
            now,
            WECHAT_KEEPALIVE_BATCH_SIZE,
            quota_policy,
            move |claim| {
                let pool = pool.clone();
                let secret_key = secret_key.clone();
                let http = http.clone();
                let client_settings = client_settings.clone();
                let account_id = claim.delivery_account_id;
                async move {
                    let outcome =
                        send_keepalive_message(pool, secret_key, http, client_settings, claim)
                            .await;
                    if outcome == NoticeSendOutcome::LoginExpired {
                        handle_auxiliary_login_expired(state_ref, account_id, now).await;
                    }
                    outcome
                }
            },
        )
        .await;
    match result {
        Ok(report) if report.sent > 0 || report.retryable > 0 || report.failed > 0 => {
            tracing::info!(
                sent = report.sent,
                retryable = report.retryable,
                failed = report.failed,
                "微信上下文保活提醒已处理"
            )
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(error = %error, "处理微信上下文保活提醒失败"),
    }
}

async fn handle_auxiliary_login_expired(
    state: &AppState,
    account_id: i64,
    now: chrono::DateTime<Utc>,
) {
    let health = WechatHealthStore::new(state.pool.clone()).with_runtime(state.runtime.clone());
    if let Err(error) = health
        .record(account_id, PollerHealthUpdate::LoginExpired { at: now })
        .await
    {
        tracing::warn!(error = %error, account_id, "记录微信辅助发送登录失效失败");
        if let Err(error) = queries::wechat_ilink_accounts::mark_login_expired(
            &state.pool,
            account_id,
            now.naive_utc(),
        )
        .await
        {
            tracing::warn!(error = %error, account_id, "落库微信账号登录失效失败");
        }
    }
    state.wechat.stop_account(account_id).await;
}

async fn send_keepalive_message(
    pool: MySqlPool,
    secret_key: Option<String>,
    http: reqwest::Client,
    client_settings: ClientSettings,
    claim: KeepaliveClaim,
) -> NoticeSendOutcome {
    let Some(binding) = queries::recipient_bindings::find_by_id(&pool, claim.recipient_binding_id)
        .await
        .ok()
        .flatten()
    else {
        return NoticeSendOutcome::Failed;
    };
    if binding.provider != "wechat_ilink"
        || !binding.keepalive_enabled
        || binding.context_recovery_pending
        || binding.context_token_stale_at.is_some()
        || binding.context_token_captured_at.is_none()
        || binding.context_token_hash.as_deref() != Some(claim.token_hash.as_str())
    {
        return NoticeSendOutcome::Failed;
    }
    let Some(recipient) = queries::recipients::find_by_id(&pool, binding.recipient_id)
        .await
        .ok()
        .flatten()
    else {
        return NoticeSendOutcome::Failed;
    };
    if !recipient.enabled {
        return NoticeSendOutcome::Failed;
    }
    let Some(delivery_account) =
        queries::delivery_accounts::find_by_id(&pool, binding.delivery_account_id)
            .await
            .ok()
            .flatten()
    else {
        return NoticeSendOutcome::Failed;
    };
    if !delivery_account.enabled || delivery_account.provider != "wechat_ilink" {
        return NoticeSendOutcome::Failed;
    }
    let Some(context_token) = binding.context_token.as_deref() else {
        return NoticeSendOutcome::Failed;
    };
    let context_token = match decrypt_secret(context_token, secret_key.as_deref()) {
        Ok(token) if !token.trim().is_empty() => token,
        _ => return NoticeSendOutcome::Failed,
    };
    let to_user = match decrypt_secret(&binding.platform_user_id, secret_key.as_deref())
        .ok()
        .and_then(|value| UserId::new(value).ok())
    {
        Some(user) => user,
        None => return NoticeSendOutcome::Failed,
    };
    let account = match queries::wechat_ilink_accounts::find_by_delivery_account_id(
        &pool,
        binding.delivery_account_id,
    )
    .await
    {
        Ok(Some(account)) if account.login_state == "active" => account,
        _ => return NoticeSendOutcome::Failed,
    };
    let token = match decrypt_secret(&account.bot_token, secret_key.as_deref())
        .ok()
        .and_then(|value| BotToken::new(value).ok())
    {
        Some(token) => token,
        None => return NoticeSendOutcome::Failed,
    };
    let api_base = match ApiBase::parse(&account.base_url) {
        Ok(base) => base,
        Err(_) => return NoticeSendOutcome::Failed,
    };
    let client = WechatClient::new(http.clone(), http, client_settings);
    let client_id = stable_client_id(
        &format!("keepalive-{}", claim.recipient_binding_id),
        &claim.notice_id.to_string(),
    );
    wechat_notice_outcome(
        client
            .send_text(
                &BotCredentials { token, api_base },
                &to_user,
                Some(&context_token),
                &client_id,
                claim.body,
            )
            .await,
    )
}

/// 启动固定窗口告警评估。
///
/// 首轮延后一个周期，等本进程的 apalis worker 完成注册，避免重启瞬间把
/// 尚未刷新的心跳误判为缺失。
fn spawn_alert_evaluation(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let data = Data(state);
        let period = Duration::from_secs(ALERT_EVALUATION_SECONDS);
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(err) = evaluate_alerts(data.clone()).await {
                tracing::warn!(error = %err, "worker 评估运维告警失败");
            }
        }
    })
}

/// 等待 SIGINT（Ctrl-C）或（类 Unix 上的）SIGTERM；HTTP 与 worker 共用。
///
/// `worker.run_until` 收到该信号后会停止拉取新任务，并等待在跑任务完成。
/// 返回值是 Ctrl-C 的监听结果，HTTP 关停只关心信号本身，忽略它。
pub async fn shutdown_signal() -> std::io::Result<()> {
    let ctrl_c = tokio::signal::ctrl_c();

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => tracing::warn!(error = %err, "监听 SIGTERM 失败"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    let result = tokio::select! {
        result = ctrl_c => result,
        _ = terminate => Ok(()),
    };
    match &result {
        Ok(()) => tracing::info!("收到关停信号，正在优雅退出"),
        Err(err) => tracing::warn!(error = %err, "监听 Ctrl-C 失败，按关停处理"),
    }
    result
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use apalis::prelude::Data;
    use sqlx::mysql::MySqlPoolOptions;

    use super::*;
    use crate::config::Config;
    use crate::services::runtime_settings::RuntimeSettings;

    #[test]
    fn retention_only_runs_on_the_process_owning_shard_zero() {
        assert!(owns_retention(&[0]));
        assert!(owns_retention(&[2, 0]));
        assert!(!owns_retention(&[1, 3]));
    }

    #[test]
    fn settings_refresh_interval_is_sixty_seconds() {
        assert_eq!(SETTINGS_REFRESH_SECONDS, 60);
    }

    #[tokio::test]
    async fn refresh_runtime_settings_failure_keeps_previous_values_sources_and_limiters() {
        // 已关闭的连接池让 SELECT 立即失败，模拟 worker 只读重载时的数据库故障。
        let pool = MySqlPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("mysql://root@127.0.0.1:1/qbot_test_worker")
            .expect("构造不可达连接池失败");
        pool.close().await;
        let config = Config {
            mysql_url: "mysql://root@127.0.0.1:1/qbot_test_worker".to_string(),
            app_secret_key: None,
            bootstrap_owner_email: String::new(),
            bootstrap_owner_password: String::new(),
            qq_allowed_hosts: vec!["api.bot.qq.com".to_string()],
            db_pool_size: 1,
            db_max_overflow: 0,
            db_pool_timeout: 1,
            app_mode: AppMode::All,
            worker_shards: 1,
            worker_shard_indices: vec![0],
            static_dir: PathBuf::new(),
            http_port: 3000,
            worker_health_addr: None,
            actix_workers: 1,
        };
        let mut runtime = RuntimeSettings::new(None);
        let changes = serde_json::json!({
            "public_base_url": "https://old.example",
            "qq_qps": 17,
            "qq_qpm": 43,
            "qq_min_interval": 0.5,
            "login_max_failures": 7,
        });
        let values = runtime
            .validate(changes.as_object().expect("预置设置必须是对象"))
            .expect("预置运行期设置校验失败");
        runtime.apply(&values);
        let state = Arc::new(AppState::new(
            pool,
            Arc::new(config),
            runtime,
            reqwest::Client::new(),
            None,
        ));
        let limiter = state.limiters.get("probe");
        assert_eq!(limiter.qps(), 17);
        assert_eq!(limiter.qpm(), 43);
        assert_eq!(limiter.min_interval(), Duration::from_millis(500));

        let err = refresh_runtime_settings(Data(state.clone()))
            .await
            .expect_err("数据库不可达时刷新应失败");
        assert!(err.to_string().contains("同步系统设置失败"), "{err}");

        {
            let runtime = state.settings();
            assert_eq!(runtime.public_base_url(), "https://old.example");
            assert_eq!(runtime.qq_qps(), 17);
            assert_eq!(runtime.qq_qpm(), 43);
            assert_eq!(runtime.qq_min_interval(), 0.5);
            assert_eq!(runtime.login_max_failures(), 7);
            for key in [
                "public_base_url",
                "qq_qps",
                "qq_qpm",
                "qq_min_interval",
                "login_max_failures",
            ] {
                assert_eq!(runtime.source_of(key).as_str(), "database", "{key}");
            }
        }
        assert_eq!(state.limiters.get("probe").qps(), 17);
        assert_eq!(state.limiters.get("probe").qpm(), 43);
        assert_eq!(
            state.limiters.get("probe").min_interval(),
            Duration::from_millis(500)
        );
    }
}
