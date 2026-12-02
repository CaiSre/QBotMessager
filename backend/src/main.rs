//! QBotMessager 二进制入口。
//!
//! 启动顺序：dotenvy → tracing（读 `RUST_LOG`）→ 安装 rustls ring
//! provider → `Config::from_env` → MySQL 连接池 → `sqlx::migrate!` → 运行期设置
//! → `AppState` → 按 `APP_MODE` 启动 → SIGTERM/SIGINT 优雅关停。
//!
//! 运行模式（`APP_MODE`）：
//! - `all`（默认）：同进程提供 HTTP 并消费推送队列，行为与旧版一致；
//! - `web`：仅提供 HTTP，推送由独立 `worker` 进程消费；
//! - `worker`：仅消费推送队列，不绑定端口。
//!
//! HTTP 与 worker 都可按 `WORKER_SHARDS` 分片，同一机器人只由一个 worker 消费。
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
use qbotmessager::services::queue::PushQueue;
use qbotmessager::services::runtime_settings::RuntimeSettings;
use qbotmessager::state::AppState;
use qbotmessager::web as site;
use sqlx::mysql::MySqlPoolOptions;
use tracing_subscriber::EnvFilter;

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

    qbotmessager::db::run_migrations(&pool).await?;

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
    runtime.load(&pool).await?;

    // 首次启动引导：初始超级管理员与环境变量中的默认机器人（幂等）。
    // 只在 HTTP 模式执行，避免多个 worker 进程重复引导。
    if config.app_mode.runs_http() {
        let bootstrap = qbotmessager::bootstrap::run(&pool, &config, &runtime).await?;
        if bootstrap.admin_created.is_some()
            || bootstrap.admin_promoted.is_some()
            || bootstrap.bot_created
        {
            tracing::info!(
                admin_created = ?bootstrap.admin_created,
                admin_promoted = ?bootstrap.admin_promoted,
                bot_created = bootstrap.bot_created,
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

    match mode {
        AppMode::Worker => run_worker_only(state).await,
        AppMode::Web => run_http_only(state).await,
        AppMode::All => run_all(state).await,
    }
}

/// `web` 模式：只提供 HTTP，推送由独立 worker 进程消费。
async fn run_http_only(state: Arc<AppState>) -> Result<(), Box<dyn std::error::Error>> {
    let port = parse_port();
    let workers = parse_actix_workers();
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
    .shutdown_timeout(5)
    .bind(("0.0.0.0", port))?
    .run();

    tracing::info!(address = %format!("0.0.0.0:{port}"), "HTTP 服务已监听（web 模式）");

    let handle = server.handle();
    tokio::spawn(async move {
        shutdown_signal().await;
        handle.stop(true).await;
    });

    server.await?;
    tracing::info!("QBotMessager 后端已停止");
    Ok(())
}

/// `all` 模式：同进程提供 HTTP 并按分片消费推送队列（默认，行为与旧版一致）。
async fn run_all(state: Arc<AppState>) -> Result<(), Box<dyn std::error::Error>> {
    let port = parse_port();
    let workers = parse_actix_workers();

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
    // 关停预算：HTTP 优雅关闭 5s，随后最多等 worker 收尾 20s，合计 25s，
    // 在 compose 的 30s stop_grace_period 内留 5s 余量。
    .shutdown_timeout(5)
    .bind(("0.0.0.0", port))?
    .run();

    tracing::info!(address = %format!("0.0.0.0:{port}"), "HTTP 服务已监听");

    let handle = server.handle();
    tokio::spawn(async move {
        shutdown_signal().await;
        handle.stop(true).await;
    });

    server.await?;

    // 关停预算 25s = HTTP 5s + worker 20s，compose 的 stop_grace_period 为 30s，
    // 留 5s 余量。HTTP 已停止收尾后，在这里等监督任务发出 worker 结束通知。
    let mut worker_done_rx = worker_done_rx;
    match tokio::time::timeout(Duration::from_secs(20), &mut worker_done_rx).await {
        Ok(Ok(())) => tracing::info!("推送 worker 已停止"),
        Ok(Err(_lost)) => tracing::warn!("worker 结束通知通道已关闭"),
        Err(_) => {
            // 在跑任务未在预算内结束：中止 worker 并兜底释放租约，避免下次
            // 启动被 90s 租约挡住。中止后等监督任务确认，防止释放后仍有心跳。
            tracing::warn!("等待推送 worker 收尾超时（20s），中止 worker 并释放租约后退出");
            worker_abort.abort();
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut worker_done_rx).await;
            qbotmessager::worker::release_worker_leases(&release_state).await;
        }
    }

    tracing::info!("QBotMessager 后端已停止");
    Ok(())
}

/// `worker` 模式：只消费推送队列，不绑定 HTTP 端口。
async fn run_worker_only(state: Arc<AppState>) -> Result<(), Box<dyn std::error::Error>> {
    tracing::info!("worker 模式启动，不绑定 HTTP 端口");
    let mut worker_handle = tokio::spawn(qbotmessager::worker::run(state.clone()));

    let completed = tokio::select! {
        outcome = &mut worker_handle => Some(outcome),
        _ = shutdown_signal() => None,
    };
    let outcome = match completed {
        Some(outcome) => outcome,
        None => {
            // worker 已收到同一关停信号并停止拉取；限时等待在跑任务收尾。
            match tokio::time::timeout(Duration::from_secs(25), &mut worker_handle).await {
                Ok(outcome) => outcome,
                Err(_) => {
                    // 与 all 模式一致：中止 worker 后兜底释放租约，避免下次启动
                    // 被 90s 租约挡住。
                    tracing::warn!("等待推送 worker 收尾超时（25s），中止 worker 并释放租约后退出");
                    worker_handle.abort();
                    let _ = tokio::time::timeout(Duration::from_secs(2), &mut worker_handle).await;
                    qbotmessager::worker::release_worker_leases(&state).await;
                    return Ok(());
                }
            }
        }
    };

    match outcome {
        Ok(Ok(())) => tracing::info!("推送 worker 已停止"),
        Ok(Err(err)) => {
            tracing::error!(error = %err, "推送 worker 已退出，进程跟随退出");
            std::process::exit(1);
        }
        Err(err) => {
            tracing::error!(error = %err, "推送 worker 任务终止，进程跟随退出");
            std::process::exit(1);
        }
    }
    Ok(())
}

/// 解析 HTTP 端口；非法值记录原值并回退默认端口。
fn parse_port() -> u16 {
    const DEFAULT_PORT: u16 = 3000;
    match std::env::var("PORT") {
        Ok(value) if !value.trim().is_empty() => match value.trim().parse::<u16>() {
            Ok(0) => {
                tracing::warn!(value = %value, "PORT=0 将绑定随机端口，实际监听地址需从日志确认");
                0
            }
            Ok(port) => port,
            Err(err) => {
                tracing::warn!(
                    value = %value,
                    error = %err,
                    fallback = DEFAULT_PORT,
                    "PORT 非法，使用默认端口"
                );
                DEFAULT_PORT
            }
        },
        _ => DEFAULT_PORT,
    }
}

/// Actix worker 数默认值：按 CPU 核数但在容器内压到最多 2 个以降低内存占用。
fn default_actix_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(2)
}

/// 解析 Actix worker 数；非法值或 0 记录原值并回退默认值。
fn parse_actix_workers() -> usize {
    let fallback = default_actix_workers();
    match std::env::var("WORKERS") {
        Ok(value) if !value.trim().is_empty() => match value.trim().parse::<usize>() {
            Ok(count) if count > 0 => count,
            Ok(_) => {
                tracing::warn!(
                    value = %value,
                    fallback,
                    "WORKERS 必须大于 0，使用默认 worker 数"
                );
                fallback
            }
            Err(err) => {
                tracing::warn!(
                    value = %value,
                    error = %err,
                    fallback,
                    "WORKERS 非法，使用默认 worker 数"
                );
                fallback
            }
        },
        _ => fallback,
    }
}

/// 初始化 tracing：`RUST_LOG` 优先，缺省 INFO。
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// 等待 SIGINT 或（类 Unix 上的）SIGTERM。
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %err, "监听 Ctrl-C 失败");
        }
    };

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
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("收到关停信号，正在优雅退出");
}
