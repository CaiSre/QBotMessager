//! 进程生命周期辅助：端口绑定、关停预算与 worker 等待。

use std::future::Future;
use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::time::Duration;

use tokio::time::Instant;

use crate::error::AppError;
use crate::worker::WorkerError;

/// 绑定监听端口并返回套接字与实际地址。
///
/// `PORT=0` 或 `WORKER_HEALTH_BIND=...:0` 时由内核选择端口，启动日志必须输出
/// `local_addr` 得到的真实地址，而非配置里的 0。
pub fn bind_listener(addr: impl ToSocketAddrs) -> std::io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(addr)?;
    let local = listener.local_addr()?;
    Ok((listener, local))
}

/// worker 关停等待结果。
#[derive(Debug)]
pub enum WorkerWaitOutcome {
    /// worker 在预算内结束。
    Finished(Result<Result<(), AppError>, tokio::task::JoinError>),
    /// 等待超过预算，已请求中止。
    TimedOut,
}

/// 在截止时间前等待 worker；超时后立即 abort，不再追加以秒计的额外等待。
pub async fn await_worker_until(
    handle: &mut tokio::task::JoinHandle<Result<(), AppError>>,
    abort: tokio::task::AbortHandle,
    deadline: Instant,
) -> WorkerWaitOutcome {
    match tokio::time::timeout_at(deadline, &mut *handle).await {
        Ok(outcome) => WorkerWaitOutcome::Finished(outcome),
        Err(_) => {
            abort.abort();
            WorkerWaitOutcome::TimedOut
        }
    }
}

/// 计算 `all` 模式 worker 收尾截止时间。
///
/// 以 HTTP 收尾完成时刻起最多再给 worker `worker_budget`，同时不超过关停总预算。
pub fn worker_deadline(
    shutdown_started: Instant,
    http_stopped: Instant,
    total_budget: Duration,
    worker_budget: Duration,
) -> Instant {
    (http_stopped + worker_budget).min(shutdown_started + total_budget)
}

/// 通用截止时间等待：返回 `None` 表示超时。
pub async fn wait_until<T>(deadline: Instant, future: impl Future<Output = T>) -> Option<T> {
    tokio::time::timeout_at(deadline, future).await.ok()
}

/// 等待 worker 的辅助封装，供测试与 `worker` 模式复用。
pub async fn await_worker_within(
    handle: &mut tokio::task::JoinHandle<WorkerError>,
    deadline: Instant,
) -> Option<Result<WorkerError, tokio::task::JoinError>> {
    tokio::time::timeout_at(deadline, &mut *handle).await.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn await_worker_times_out_and_aborts() {
        let mut handle = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        });
        let abort = handle.abort_handle();
        let started = Instant::now();
        let outcome =
            await_worker_until(&mut handle, abort, started + Duration::from_millis(20)).await;
        assert!(matches!(outcome, WorkerWaitOutcome::TimedOut));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "超时后不应追加额外等待"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(handle.is_finished(), "超时后 worker 应已被中止");
    }

    #[tokio::test]
    async fn await_worker_reports_error_outcome() {
        let mut handle = tokio::spawn(async { Err(AppError::internal("数据库不可用")) });
        let abort = handle.abort_handle();
        let outcome =
            await_worker_until(&mut handle, abort, Instant::now() + Duration::from_secs(1)).await;
        match outcome {
            WorkerWaitOutcome::Finished(Ok(Err(err))) => {
                assert!(err.detail().contains("数据库不可用"));
            }
            other => panic!("意外的 worker 结束结果：{other:?}"),
        }
    }

    #[tokio::test]
    async fn await_worker_reports_panicked_task() {
        let mut handle: tokio::task::JoinHandle<Result<(), AppError>> =
            tokio::spawn(async { panic!("模拟 worker panic") });
        let abort = handle.abort_handle();
        let outcome =
            await_worker_until(&mut handle, abort, Instant::now() + Duration::from_secs(1)).await;
        match outcome {
            WorkerWaitOutcome::Finished(Err(err)) => assert!(err.is_panic()),
            other => panic!("意外的 worker panic 结果：{other:?}"),
        }
    }

    #[tokio::test]
    async fn http_shutdown_timeout_aborts_wechat_stop_task() {
        let mut task = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let started = Instant::now();
        let waited = wait_until(started + Duration::from_millis(20), &mut task).await;
        assert!(waited.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "关停预算耗尽后应立即中止任务，不追加等待"
        );
        task.abort();
        tokio::task::yield_now().await;
        assert!(task.is_finished());
    }

    #[test]
    fn worker_deadline_respects_total_and_worker_budgets() {
        let started = Instant::now();
        // HTTP 立即停止：受 worker 20s 预算限制，早于总预算 25s。
        let d1 = worker_deadline(
            started,
            started,
            Duration::from_secs(25),
            Duration::from_secs(20),
        );
        assert_eq!(d1, started + Duration::from_secs(20));
        // HTTP 用满 5s：两者同时到达总预算 25s。
        let http_stopped = started + Duration::from_secs(5);
        let d2 = worker_deadline(
            started,
            http_stopped,
            Duration::from_secs(25),
            Duration::from_secs(20),
        );
        assert_eq!(d2, started + Duration::from_secs(25));
        // HTTP 自身超时也不得突破 25s 总预算。
        let late_http = started + Duration::from_secs(8);
        let d3 = worker_deadline(
            started,
            late_http,
            Duration::from_secs(25),
            Duration::from_secs(20),
        );
        assert_eq!(d3, started + Duration::from_secs(25));
    }

    #[test]
    fn bind_listener_reports_actual_ephemeral_port_and_propagates_errors() {
        let (_listener, addr) = bind_listener(("127.0.0.1", 0)).expect("绑定随机端口应成功");
        assert_ne!(addr.port(), 0, "PORT=0 时应返回内核分配的真实端口");
        assert!(bind_listener(addr).is_err(), "已占用端口必须返回绑定错误");
    }

    #[tokio::test]
    async fn wait_until_times_out() {
        let result = wait_until(
            Instant::now() + Duration::from_millis(10),
            tokio::time::sleep(Duration::from_secs(30)),
        )
        .await;
        assert!(result.is_none());
    }
}
