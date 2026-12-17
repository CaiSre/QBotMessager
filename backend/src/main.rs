//! QBotMessager 二进制入口。
//!
//! 启动顺序：dotenvy → tracing（读 `RUST_LOG`）→ 安装 rustls ring
//! provider → `Config::from_env` → MySQL 连接池 → 迁移（命名锁串行化，最长 600s；
//! 历史迁移、一次性 legacy 身份迁移 adapter、cleanup 及后续迁移）→（仅 HTTP
//! 模式）安装插件 → 加载运行期设置（HTTP 全量 load，worker 只读 load_readonly）
//! →（仅 HTTP 模式）首次引导 → 创建 HTTP 客户端 → 队列 → `AppState` → 微信
//! poller supervisor → 按 `APP_MODE` 启动 → SIGTERM/SIGINT 优雅关停。
//!
//! 运行模式（`APP_MODE`）：
//! - `all`（默认）：同进程提供 HTTP 并消费推送队列，行为与旧版一致；
//! - `web`：仅提供 HTTP，推送由独立 `worker` 进程消费；
//! - `worker`：仅消费推送队列，不绑定业务 HTTP 端口（仅提供回环健康探针）。
//!
//! HTTP 与 worker 都可按 `WORKER_SHARDS` 分片，同一投递账号只由一个 worker 消费。
//! worker 退出即进程退出（由容器编排拉起），`all` 模式下 HTTP 不会在无 worker 时独活。
//!
//! `rustls::crypto::ring::default_provider().install_default()` 必须在创建任何
//! HTTP 客户端（reqwest / lettre）之前执行：依赖用的是 reqwest 的
//! `rustls-no-provider`，没有进程级 CryptoProvider 时首次 TLS 握手会运行期 panic。

use std::sync::Arc;
use std::time::Duration;

use actix_web::{App, HttpServer, web};
use qbotmessager::api;
use qbotmessager::config::{AppMode, Config};
use qbotmessager::lifecycle::{
    WorkerWaitOutcome, await_worker_until, bind_listener, wait_until, worker_deadline,
};
use qbotmessager::services::queue::PushQueue;
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::state::AppState;
use qbotmessager::web as site;
use sqlx::mysql::MySqlPoolOptions;
use tracing_subscriber::EnvFilter;

/// HTTP 优雅收尾预算。
const HTTP_SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);
/// `all` 模式 worker 收尾预算（在 HTTP 收尾之后最多再等）。
const ALL_WORKER_BUDGET: Duration = Duration::from_secs(20);
/// `all` 模式从收到信号起的总预算。
const ALL_TOTAL_BUDGET: Duration = Duration::from_secs(25);
/// `worker` 模式从收到信号起的总预算。
const WORKER_TOTAL_BUDGET: Duration = Duration::from_secs(25);
/// worker 本地健康端口停止预算。
const WORKER_HEALTH_STOP_BUDGET: Duration = Duration::from_secs(1);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // `.env` 可选；Config::from_env 也会尝试加载，这里提前加载以便日志配置生效。
    let _ = dotenvy::dotenv();
    init_tracing();

    // reqwest 0.13 的 rustls-no-provider 需要进程级 provider，否则首次 TLS 握手 panic。
    if rustls::crypto::ring::default_provider()
        .install_default()
        .is_err()
    {
        tracing::debug!("rustls CryptoProvider 已由其他组件安装");
    }

    let config = Config::from_env()?;
    tracing::info!(
        app = %config.app_name,
        version = env!("CARGO_PKG_VERSION"),
        mode = ?config.app_mode,
        shards = config.worker_shards,
        "QBotMessager 后端启动中"
    );

    let pool = MySqlPoolOptions::new()
        .max_connections(config.db_pool_size + config.db_max_overflow)
        .acquire_timeout(Duration::from_secs(config.db_pool_timeout as u64))
        .connect(&config.mysql_url)
        .await?;

    qbotmessager::db::run_migrations_with_secret(&pool, config.app_secret_key.as_deref()).await?;

    // 插件安装与首次引导只在提供 HTTP 的模式执行：worker 进程只消费队列，
    // 避免多进程重复执行。
    if config.app_mode.runs_http() {
        let installed = qbotmessager::plugins::install_builtins(&pool).await?;
        if installed > 0 {
            tracing::info!(installed, "已安装内置入站插件");
        }
        let custom = qbotmessager::plugins::install_custom(&pool).await?;
        if custom > 0 {
            tracing::info!(installed = custom, "已安装自定义入站插件");
        }
    }

    let mut runtime = RuntimeSettings::new(config.app_secret_key.clone());
    if config.app_mode.runs_http() {
        // 环境变量默认值导入写库只允许 HTTP 模式执行。
        runtime.load(&pool, &config.qq_allowed_hosts).await?;
    } else {
        runtime
            .load_readonly(&pool, &config.qq_allowed_hosts)
            .await?;
    }

    // 首次启动引导：初始超级管理员（幂等）。
    // 只在 HTTP 模式执行，避免多个 worker 进程重复引导。
    if config.app_mode.runs_http() {
        let bootstrap = qbotmessager::bootstrap::run(&pool, &config, &runtime).await?;
        if bootstrap.admin_created.is_some() || bootstrap.admin_promoted.is_some() {
            tracing::info!(
                admin_created = ?bootstrap.admin_created,
                admin_promoted = ?bootstrap.admin_promoted,
                "启动引导完成"
            );
        }
    }

    let http = qbotmessager::services::http::client()?;

    // Web 与 worker 共享同一份 AppState：队列、限流器与运行期设置都只有一份。
    let queue = Arc::new(
        PushQueue::connect(
            pool.clone(),
            config.push_queue_max,
            config.push_queue_max_per_user,
            config.worker_shards,
        )
        .await?,
    );
    let mode = config.app_mode;
    let state = Arc::new(AppState::new(
        pool,
        Arc::new(config),
        runtime,
        http,
        Some(queue),
    ));
    let _ = qbotmessager::services::wechat::spawn_poller_supervisor(state.clone());

    match mode {
        AppMode::Worker => run_worker_only(state).await,
        AppMode::Web => run_http_only(state).await,
        AppMode::All => run_all(state).await,
    }
}

/// `web` 模式：只提供 HTTP，推送由独立 worker 进程消费。
async fn run_http_only(state: Arc<AppState>) -> Result<(), Box<dyn std::error::Error>> {
    let wechat = state.wechat.clone();
    let server = build_server(state)?;

    let handle = server.handle();
    let shutdown_started = Arc::new(std::sync::Mutex::new(None::<tokio::time::Instant>));
    let started_task = shutdown_started.clone();
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(None::<tokio::time::Instant>);
    tokio::spawn(async move {
        let _ = qbotmessager::worker::shutdown_signal().await;
        let now = tokio::time::Instant::now();
        *started_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(now);
        let _ = stop_tx.send(Some(now));
        handle.stop(true).await;
    });
    let mut wechat_stop = tokio::spawn(async move {
        let started = match stop_rx.wait_for(|value| value.is_some()).await {
            Ok(value) => *value,
            Err(_) => return,
        };
        if let Some(started) = started {
            wechat.stop_all_until(started + HTTP_SHUTDOWN_BUDGET).await;
        }
    });

    server.await?;
    let started = *shutdown_started
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(started) = started {
        let deadline = started + HTTP_SHUTDOWN_BUDGET;
        if wait_until(deadline, &mut wechat_stop).await.is_none() {
            tracing::warn!("微信 poller 未在 HTTP 关停预算（5s）内停止，已中止任务");
            wechat_stop.abort();
        }
    }
    tracing::info!("QBotMessager 后端已停止");
    Ok(())
}

/// 在给定预算内停止 worker 本地健康服务。
async fn stop_worker_health(
    handle: actix_web::dev::ServerHandle,
    mut task: tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let deadline = tokio::time::Instant::now() + WORKER_HEALTH_STOP_BUDGET;
    if tokio::time::timeout_at(deadline, handle.stop(true))
        .await
        .is_err()
    {
        tracing::warn!("worker 健康端口未在 1s 预算内停止，主动中止任务");
        task.abort();
        return;
    }
    if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
        task.abort();
    }
}

/// 构造 HTTP 服务：`web` 与 `all` 模式的路由、worker 数与关停预算完全一致。
///
/// HTTP 优雅关闭 5s；`all` 模式下调用方在停止 HTTP 后最多再等 worker 收尾 20s，
/// 合计 25s，在 compose 的 30s `stop_grace_period` 内留 5s 余量。
fn build_server(state: Arc<AppState>) -> std::io::Result<actix_web::dev::Server> {
    let port = state.config.http_port;
    let workers = state.config.actix_workers;
    let mode = state.config.app_mode;
    let shared = web::Data::from(state);
    let server = HttpServer::new(move || {
        let shared = shared.clone();
        App::new()
            .wrap(site::SecurityHeaders)
            .app_data(shared)
            .configure(api::configure)
            .configure(site::configure)
    })
    .workers(workers)
    .shutdown_timeout(5);
    let (listener, actual) = bind_listener(("0.0.0.0", port))?;
    let server = server.listen(listener)?.run();

    tracing::info!(address = %actual, ?mode, "HTTP 服务已监听");
    Ok(server)
}

/// 构造 worker-only 模式的本地健康服务。
///
/// 只暴露 `/healthz` 与检查本进程分片心跳的 `/readyz`，默认绑定回环地址；
/// 不托管 API、控制台或 Webhook，避免 worker 容器变成第二个入口面。
fn build_worker_health_server(state: Arc<AppState>) -> std::io::Result<actix_web::dev::Server> {
    let address = state
        .config
        .worker_health_addr
        .ok_or_else(|| std::io::Error::other("worker 模式缺少本地健康探针监听地址"))?;
    let shared = web::Data::from(state);
    let server = HttpServer::new(move || {
        let shared = shared.clone();
        App::new()
            .wrap(site::SecurityHeaders)
            .app_data(shared)
            .route("/healthz", web::get().to(api::health::healthz))
            .route("/readyz", web::get().to(api::health::worker_readyz))
    })
    .workers(1)
    .shutdown_timeout(1);
    let (listener, actual) = bind_listener(address)?;
    let server = server.listen(listener)?.run();

    tracing::info!(address = %actual, "worker 本地健康服务已监听");
    Ok(server)
}

/// `all` 模式：同进程提供 HTTP 并按分片消费推送队列（默认，行为与旧版一致）。
///
/// 该模式只能单副本运行：QQ 频控、QQ token 缓存、微信账号状态、限流器与
/// 投递防重放都保存在进程内，多副本会各自放行并向同一平台重复发送；
/// 需要水平扩容时必须改用 `web` + `worker` 拆分并结合分片配置。
async fn run_all(state: Arc<AppState>) -> Result<(), Box<dyn std::error::Error>> {
    // 任何绑定之前拉起 worker；它自行监听关停信号并等待在跑任务完成。
    let worker_handle = tokio::spawn(qbotmessager::worker::run(state.clone()));
    // 收尾超时时主动中止 worker，确保释放租约后不再有心跳写入。
    let worker_abort = worker_handle.abort_handle();

    // worker 退出即进程退出：监督任务持有其 JoinHandle，异常返回（初始化失败、
    // panic、被取消）时记 error 并以非零码退出，交给容器编排
    //（restart: unless-stopped）拉起新进程重连 MySQL 与队列，避免 HTTP 只听
    // 不发、且无日志可观测的半死状态。worker 结束时先经 oneshot 通知关停
    // 等待方，超时与否都不影响这里的退出决策。
    let (worker_done_tx, worker_done_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let outcome = worker_handle.await;
        let _ = worker_done_tx.send(());
        match outcome {
            Ok(Ok(())) => {}
            // 收尾超时会被主动中止，这里按正常退出处理，由下方兜底释放租约。
            Err(err) if err.is_cancelled() => {}
            Ok(Err(err)) => {
                tracing::error!(error = %err, "推送 worker 已退出，进程跟随退出");
                std::process::exit(1);
            }
            Err(err) => {
                tracing::error!(error = %err, "推送 worker 任务终止，进程跟随退出");
                std::process::exit(1);
            }
        }
    });

    let release_state = state.clone();
    let wechat = release_state.wechat.clone();
    let server = build_server(state)?;

    let handle = server.handle();
    let shutdown_started = Arc::new(std::sync::Mutex::new(None::<tokio::time::Instant>));
    let started_task = shutdown_started.clone();
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(None::<tokio::time::Instant>);
    tokio::spawn(async move {
        let _ = qbotmessager::worker::shutdown_signal().await;
        let now = tokio::time::Instant::now();
        *started_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(now);
        let _ = stop_tx.send(Some(now));
        handle.stop(true).await;
    });
    let mut wechat_stop = tokio::spawn(async move {
        let started = match stop_rx.wait_for(|value| value.is_some()).await {
            Ok(value) => *value,
            Err(_) => return,
        };
        if let Some(started) = started {
            wechat.stop_all_until(started + ALL_TOTAL_BUDGET).await;
        }
    });

    server.await?;
    let now = tokio::time::Instant::now();
    let started = shutdown_started
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .unwrap_or(now);
    let total_deadline = started + ALL_TOTAL_BUDGET;
    // 关停预算 25s = HTTP 5s + worker 20s，compose 的 stop_grace_period 为 30s，
    // 留 5s 余量；微信 poller 停止与 HTTP/worker 并行并共享同一总截止时间。
    let deadline = worker_deadline(started, now, ALL_TOTAL_BUDGET, ALL_WORKER_BUDGET);
    let mut worker_done_rx = worker_done_rx;
    match wait_until(deadline, &mut worker_done_rx).await {
        Some(_) => {
            tracing::info!("推送 worker 已停止");
            qbotmessager::worker::release_worker_leases(&release_state).await;
        }
        None => {
            // 在跑任务未在预算内结束：中止 worker 并兜底释放租约，避免下次
            // 启动被 90s 租约挡住；不再追加额外等待，确保总预算不超 25s。
            tracing::warn!(
                "等待推送 worker 收尾超时（20s/总预算 25s），中止 worker 并释放租约后退出"
            );
            worker_abort.abort();
            qbotmessager::worker::release_worker_leases(&release_state).await;
        }
    }
    if wait_until(total_deadline, &mut wechat_stop).await.is_none() {
        tracing::warn!("微信 poller 未在总关停预算（25s）内停止，已中止任务");
        wechat_stop.abort();
    }

    tracing::info!("QBotMessager 后端已停止");
    Ok(())
}

/// `worker` 模式：只消费推送队列，不绑定业务 HTTP 端口（仅提供回环健康探针）。
async fn run_worker_only(state: Arc<AppState>) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("worker 模式启动，不绑定业务 HTTP 端口，仅提供回环健康探针");
    let health_server = build_worker_health_server(state.clone())?;
    let health_handle = health_server.handle();
    let health_task = tokio::spawn(health_server);
    let mut worker_handle = tokio::spawn(qbotmessager::worker::run(state.clone()));
    let worker_abort = worker_handle.abort_handle();

    let completed = tokio::select! {
        outcome = &mut worker_handle => Some(outcome),
        _ = qbotmessager::worker::shutdown_signal() => None,
    };
    match completed {
        Some(outcome) => match outcome {
            Ok(Ok(())) => {
                tracing::info!("推送 worker 已停止");
                qbotmessager::worker::release_worker_leases(&state).await;
                stop_worker_health(health_handle, health_task).await;
                Ok(())
            }
            Ok(Err(err)) => {
                tracing::error!(error = %err, "推送 worker 已退出，进程跟随退出");
                std::process::exit(1);
            }
            Err(err) => {
                tracing::error!(error = %err, "推送 worker 任务终止，进程跟随退出");
                std::process::exit(1);
            }
        },
        None => {
            // 收到关停信号：健康端口 1s 内停止，与 worker 收尾并行，共享 25s 总预算。
            let deadline = tokio::time::Instant::now() + WORKER_TOTAL_BUDGET;
            let health_stop = tokio::spawn(stop_worker_health(health_handle, health_task));
            let outcome = await_worker_until(&mut worker_handle, worker_abort, deadline).await;
            let _ = health_stop.await;
            match outcome {
                WorkerWaitOutcome::Finished(Ok(Ok(()))) => {
                    tracing::info!("推送 worker 已停止");
                    qbotmessager::worker::release_worker_leases(&state).await;
                    Ok(())
                }
                WorkerWaitOutcome::Finished(Ok(Err(err))) => {
                    tracing::error!(error = %err, "推送 worker 已退出，进程跟随退出");
                    std::process::exit(1);
                }
                WorkerWaitOutcome::Finished(Err(err)) => {
                    tracing::error!(error = %err, "推送 worker 任务终止，进程跟随退出");
                    std::process::exit(1);
                }
                WorkerWaitOutcome::TimedOut => {
                    // 与 all 模式一致：中止 worker 后兜底释放租约，避免下次启动
                    // 被 90s 租约挡住；不再追加额外等待，确保总预算不超 25s。
                    tracing::warn!("等待推送 worker 收尾超时（25s），中止 worker 并释放租约后退出");
                    qbotmessager::worker::release_worker_leases(&state).await;
                    Ok(())
                }
            }
        }
    }
}

/// 初始化 tracing：`RUST_LOG` 优先，缺省 INFO。
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}
