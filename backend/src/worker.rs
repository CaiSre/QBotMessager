//! 推送 worker：apalis + MySQL 队列，按频控节奏执行 Webhook 推送任务。
//!
//! 与 Web 进程共用 [`AppState`]，但必须单进程运行（QQ 频控是机器人账号级）。
//!
//! 设计要点：
//! - 任务超时 180s、重试 2 次（最多 3 次尝试）、固定 5s 重试间隔；
//! - 不周期 reload 运行期设置：Web 与 worker 共享同一份 `AppState`，管理端
//!   修改即时生效；worker 再整体覆盖共享 `RwLock` 会与 PATCH 竞争写回旧快照；
//! - 定期清理 `sent_guards` 过期行、入队过期任务与 jobs 表终态行；
//! - 启动时按租约回收崩溃残留的 worker 注册行与在跑任务，租约未过期则拒绝启动。

use std::sync::Arc;
use std::time::Duration;

use apalis::prelude::{
    BackendExt, Data, Strategy, Task, WorkerBuilder, WorkerBuilderExt, WorkerContext,
};
use apalis_mysql::MySqlStorage;
use tokio::task::JoinHandle;
use tokio_stream::StreamExt as _;
use tower::retry::Policy;

use crate::error::AppError;
use crate::services::push::{PushJob, execute_push};
use crate::services::queue::{
    JOB_RETRIES, QUEUE_NAME, RegistrationRecoveryError, job_retry_delay, job_timeout,
    purge_expired_pending, recover_worker_registration, release_worker_registration,
    vacuum_finished,
};
use crate::services::retention;
use crate::state::AppState;

/// worker 并发数：频控由进程内限流器串行化，并发只用于让不同机器人互不阻塞。
pub const WORKER_CONCURRENCY: usize = 8;
/// 过期守卫清理间隔（秒）。
pub const SENT_GUARD_CLEANUP_SECONDS: u64 = 300;
/// 入队过期任务清理间隔（秒）。
pub const EXPIRED_JOBS_PURGE_SECONDS: u64 = 60;
/// 已终结任务行（Done/Killed/Failed）清理间隔（秒）。
pub const VACUUM_INTERVAL_SECONDS: u64 = 3600;
/// worker 名称。
pub const WORKER_NAME: &str = "push-worker";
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

/// 启动 worker：建表、注册推送处理器与定时任务，然后运行直到收到关停信号。
pub async fn run(state: Arc<AppState>) -> Result<(), AppError> {
    MySqlStorage::<()>::setup(&state.pool)
        .await
        .map_err(|err| AppError::internal(format!("初始化推送队列表失败：{err}")))?;

    let config = apalis_mysql::Config::default().queue(QUEUE_NAME);
    let heartbeat_seconds = config.heartbeat_interval.as_secs();

    // 崩溃残留的注册行会让 apalis 拒绝注册（WorkerAlreadyExists），worker 随即退出；
    // 先按租约回收旧进程的注册与在跑任务。租约未过期说明另一实例仍可能在运行，
    // 此时 fail-closed 直接退出，绝不抢任务。
    match recover_worker_registration(&state.pool, WORKER_NAME, heartbeat_seconds).await {
        Ok(requeued) => {
            if requeued > 0 {
                tracing::info!(requeued, "已回收崩溃残留的推送任务");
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
        Err(err) => tracing::warn!(error = %err, "回收崩溃残留的 worker 注册失败"),
    }

    // 服务停摆期间积压的旧任务不应在重启后集中补发。
    if let Err(err) = purge_expired_pending(&state.pool).await {
        tracing::warn!(error = %err, "清理过期的排队推送任务失败");
    }

    let backend = MySqlStorage::<PushJob>::new(&state.pool).with_config(config);

    // 双驱动拾取：入队通知优先（Webhook 入队成功即唤醒，拾取延迟压到通知
    // 投递 + 一次查库），间隔轮询兜底（通知因通道满或无人订阅丢失时，
    // 空闲拾取仍有一个轮询周期上限）。通知与间隔都在 worker 空闲停车时才
    // 生效；繁忙时批量拾取本来就无停顿。
    let strategy = match state.queue.as_ref().map(|queue| queue.wake_receiver()) {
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

    let cleanup_task = spawn_sent_guard_cleanup(state.clone());
    let purge_task = spawn_expired_jobs_purge(state.clone());
    let vacuum_task = spawn_jobs_vacuum(state.clone());
    let retention_task = spawn_retention(state.clone());

    // 顺序即层级：concurrency 最外层、retry 居中、timeout 最内层，
    // 这样每次尝试各自享有 180 秒上限，且重试不会额外占用并发槽。
    let worker = WorkerBuilder::new(WORKER_NAME)
        .backend(backend)
        .data(state.clone())
        .concurrency(WORKER_CONCURRENCY)
        .retry(FixedDelayRetryPolicy::new(JOB_RETRIES, job_retry_delay()))
        .timeout(job_timeout())
        .build(push_bot_message);

    tracing::info!(
        concurrency = WORKER_CONCURRENCY,
        timeout_seconds = job_timeout().as_secs(),
        retries = JOB_RETRIES,
        "推送 worker 已启动"
    );

    let result = worker.run_until(shutdown_signal()).await;

    // 仅优雅停止（run 返回 Ok）后主动过期租约：下次启动可立即回收，不必等满
    // 一个租约窗口。异常退出不释放，避免毒丸任务导致「重启即回收→再崩溃」的
    // 快速循环；崩溃时租约保护仍然生效。
    if result.is_ok()
        && let Err(err) =
            release_worker_registration(&state.pool, WORKER_NAME, heartbeat_seconds).await
    {
        tracing::warn!(error = %err, "释放 worker 租约失败");
    }

    // worker 进入优雅停止后会等待在跑任务完成；定时任务没有收尾动作，直接取消。
    cleanup_task.abort();
    purge_task.abort();
    vacuum_task.abort();
    retention_task.abort();

    result.map_err(|err| AppError::internal(format!("推送 worker 异常退出：{err}")))
}

/// 推送任务处理器。
pub async fn push_bot_message(job: PushJob, state: WorkerData) -> Result<(), WorkerError> {
    let state = state.0.clone();
    let settings = state.settings().clone();
    let limiter = state.limiters.get(&job.qq_account_key(&settings));

    let outcome = execute_push(
        &state.pool,
        &job,
        &settings,
        &state.qq,
        &limiter,
        Some(&state.sent_guard),
    )
    .await;

    if outcome.is_success() {
        return Ok(());
    }
    let failures = outcome.failed();
    if outcome.any_retryable() {
        // 只要存在任一可重试失败就整体重排；重试沿用同一 request_id，
        // 已成功的目标由 SentGuard 跳过，不会重复推送。
        return Err(format!("QQ 推送失败，等待重试：{}", failures.join("；")).into());
    }
    tracing::warn!(
        request_id = %job.request_id,
        failures = ?failures,
        "推送存在不可重试的失败"
    );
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
    let removed = vacuum_finished(&state.pool)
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
    let removed = purge_expired_pending(&state.pool)
        .await
        .map_err(|err| format!("清理过期排队任务失败：{err}"))?;
    if removed > 0 {
        tracing::info!(removed, "已清理过期的排队推送任务");
    }
    Ok(())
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

/// 启动数据保留清理定时任务（首个 tick 立即执行一次）。
fn spawn_retention(state: Arc<AppState>) -> JoinHandle<()> {
    let policy = state.config.retention;
    tokio::spawn(retention::run(state.pool.clone(), policy))
}

/// 等待 SIGTERM（类 Unix）或 Ctrl-C。
///
/// `worker.run_until` 收到该信号后会停止拉取新任务，并等待在跑任务完成。
async fn shutdown_signal() -> std::io::Result<()> {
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

    tokio::select! {
        result = ctrl_c => result,
        _ = terminate => Ok(()),
    }
}
