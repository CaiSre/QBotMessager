//! 微信 poller 生命周期。
//!
//! 每个 active 且登录有效的微信账号最多一个任务。`all`/`web` 模式允许启动，
//! `worker` 模式只消费投递队列，不启动长轮询。进程关停时先发取消信号让任务在
//! 当前长轮询返回后退出；超时则中止，避免拖垮 HTTP 的关停预算。

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::config::AppMode;

/// 任务取消后等待正常退出的预算。
pub const POLLER_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// 向任务广播取消；drop 时通道关闭也会被任务视为取消。
pub struct CancellationSource {
    tx: watch::Sender<bool>,
}

impl CancellationSource {
    /// 创建一对 source/token。
    pub fn new() -> (Self, CancellationToken) {
        let (tx, rx) = watch::channel(false);
        let token = CancellationToken {
            tx: Some(tx.clone()),
            rx: Some(rx),
        };
        (Self { tx }, token)
    }

    /// 幂等取消。
    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }
}

/// 取消令牌，可克隆给轮询任务，也允许辅助发送路径在登录失效时主动取消。
#[derive(Clone)]
pub struct CancellationToken {
    tx: Option<watch::Sender<bool>>,
    rx: Option<watch::Receiver<bool>>,
}

impl CancellationToken {
    /// 创建一个永不取消的令牌，供不关心生命周期的单元测试使用。
    pub fn new() -> Self {
        Self { tx: None, rx: None }
    }

    /// 幂等取消；无发送端的测试令牌为空操作。
    pub fn cancel(&self) {
        if let Some(tx) = &self.tx {
            tx.send_replace(true);
        }
    }

    /// 是否已经取消。
    pub fn is_cancelled(&self) -> bool {
        self.rx.as_ref().is_some_and(|rx| *rx.borrow())
    }

    /// 等待取消；通道关闭也视为取消。
    pub async fn cancelled(&self) {
        let Some(mut rx) = self.rx.clone() else {
            std::future::pending::<()>().await;
            return;
        };
        if *rx.borrow() {
            return;
        }
        loop {
            match rx.changed().await {
                Ok(()) if *rx.borrow() => return,
                Ok(()) => {}
                Err(_) => return,
            }
        }
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

/// 一个应运行的微信账号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollerAccount {
    /// 投递账号 ID。
    pub id: i64,
    /// 登录态/账号配置版本；变化时重启任务。
    pub revision: u64,
}

struct RunningPoller {
    revision: u64,
    source: CancellationSource,
    handle: JoinHandle<()>,
}

/// 同步操作结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuntimeReport {
    /// 新启动数量。
    pub started: usize,
    /// 停止数量。
    pub stopped: usize,
    /// 保持不变数量。
    pub unchanged: usize,
}

/// 微信 poller 注册表。
pub struct WechatRuntime {
    mode: AppMode,
    pollers: Mutex<HashMap<i64, RunningPoller>>,
}

impl WechatRuntime {
    /// 按进程模式创建运行时。
    pub fn new(mode: AppMode) -> Self {
        Self {
            mode,
            pollers: Mutex::new(HashMap::new()),
        }
    }

    /// 当前模式是否允许 poller。
    pub fn pollers_enabled(&self) -> bool {
        matches!(self.mode, AppMode::All | AppMode::Web)
    }

    /// 将运行集合同步到期望集合。
    ///
    /// 同一账号只会在旧任务完全退出后启动新任务，避免登录重定向/重新扫码时出现
    /// 两个并发长轮询。
    pub async fn sync_accounts<F, Fut>(
        &self,
        accounts: Vec<PollerAccount>,
        runner: F,
    ) -> RuntimeReport
    where
        F: Fn(PollerAccount, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let desired: HashMap<i64, u64> = accounts
            .into_iter()
            .map(|account| (account.id, account.revision))
            .collect();
        let runner = Arc::new(runner);
        let mut pollers = self.pollers.lock().await;
        let mut report = RuntimeReport::default();

        if !self.pollers_enabled() {
            let stopped: Vec<_> = pollers.drain().collect();
            report.stopped = stopped.len();
            drop(pollers);
            for (_, running) in stopped {
                stop_poller(running).await;
            }
            return report;
        }

        let mut to_stop = Vec::new();
        for (id, running) in pollers.iter() {
            if running.handle.is_finished() || desired.get(id) != Some(&running.revision) {
                to_stop.push(*id);
            }
        }
        for id in to_stop {
            if let Some(running) = pollers.remove(&id) {
                stop_poller(running).await;
                report.stopped += 1;
            }
        }

        for account in accounts_from_desired(desired) {
            let already_running = pollers.get(&account.id).is_some_and(|running| {
                !running.handle.is_finished() && running.revision == account.revision
            });
            if already_running {
                report.unchanged += 1;
                continue;
            }
            let id = account.id;
            let revision = account.revision;
            let (source, token) = CancellationSource::new();
            let runner = runner.clone();
            let handle = tokio::spawn(async move {
                runner(account, token).await;
            });
            pollers.insert(
                id,
                RunningPoller {
                    revision,
                    source,
                    handle,
                },
            );
            report.started += 1;
        }
        report
    }

    /// 停止单个账号；用于停用、删除、登录失效或重新登录前。
    pub async fn stop_account(&self, account_id: i64) -> bool {
        let running = self.pollers.lock().await.remove(&account_id);
        match running {
            Some(running) => {
                stop_poller(running).await;
                true
            }
            None => false,
        }
    }

    /// 停止全部任务（最多等待 [`POLLER_STOP_TIMEOUT`]）。
    pub async fn stop_all(&self) {
        let deadline = tokio::time::Instant::now() + POLLER_STOP_TIMEOUT;
        self.stop_all_until(deadline).await;
    }

    /// 在统一关停截止时间前尽量停止全部任务，到期立即中止剩余任务。
    pub async fn stop_all_until(&self, deadline: tokio::time::Instant) {
        let running: Vec<_> = self.pollers.lock().await.drain().collect();
        if running.is_empty() {
            return;
        }
        let mut running = running;
        for (_, poller) in &running {
            poller.source.cancel();
        }
        let all_finished = tokio::time::timeout_at(deadline, async {
            for (_, poller) in &mut running {
                let _ = (&mut poller.handle).await;
            }
        })
        .await
        .is_ok();
        if !all_finished {
            let mut aborted = 0usize;
            for (_, poller) in &running {
                if !poller.handle.is_finished() {
                    poller.handle.abort();
                    aborted += 1;
                }
            }
            if aborted > 0 {
                tracing::warn!(aborted, "微信 poller 未在关停预算内退出，主动中止任务");
            }
        }
    }

    /// 当前仍在运行的任务数；已自然结束的任务不计入。
    pub async fn running_accounts(&self) -> usize {
        let mut pollers = self.pollers.lock().await;
        pollers.retain(|_, running| !running.handle.is_finished());
        pollers.len()
    }

    /// 账号是否已有任务（含自然结束但尚未清理的任务）。
    pub async fn contains(&self, account_id: i64) -> bool {
        self.pollers.lock().await.contains_key(&account_id)
    }
}

impl Drop for WechatRuntime {
    fn drop(&mut self) {
        if let Ok(mut pollers) = self.pollers.try_lock() {
            for (_, running) in pollers.drain() {
                running.source.cancel();
                running.handle.abort();
            }
        }
    }
}

fn accounts_from_desired(desired: HashMap<i64, u64>) -> Vec<PollerAccount> {
    desired
        .into_iter()
        .map(|(id, revision)| PollerAccount { id, revision })
        .collect()
}

async fn stop_poller(mut running: RunningPoller) {
    running.source.cancel();
    if tokio::time::timeout(POLLER_STOP_TIMEOUT, &mut running.handle)
        .await
        .is_err()
    {
        tracing::warn!("微信 poller 未在关停预算内退出，主动中止任务");
        running.handle.abort();
        let _ = tokio::time::timeout(Duration::from_secs(1), &mut running.handle).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Notify;

    use super::*;

    fn account(id: i64, revision: u64) -> PollerAccount {
        PollerAccount { id, revision }
    }

    #[test]
    fn worker_mode_disables_pollers() {
        assert!(!WechatRuntime::new(AppMode::Worker).pollers_enabled());
        assert!(WechatRuntime::new(AppMode::Web).pollers_enabled());
        assert!(WechatRuntime::new(AppMode::All).pollers_enabled());
    }

    #[test]
    fn cancellation_source_is_idempotent() {
        let (source, token) = CancellationSource::new();
        assert!(!token.is_cancelled());
        source.cancel();
        source.cancel();
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn worker_mode_never_starts_runner() {
        let runtime = WechatRuntime::new(AppMode::Worker);
        let started = Arc::new(AtomicUsize::new(0));
        let counter = started.clone();
        let report = runtime
            .sync_accounts(vec![account(1, 1)], move |_, _| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            })
            .await;
        assert_eq!(report.started, 0);
        tokio::task::yield_now().await;
        assert_eq!(started.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.running_accounts().await, 0);
    }

    #[tokio::test]
    async fn same_revision_does_not_start_concurrent_poller() {
        let runtime = WechatRuntime::new(AppMode::All);
        let started = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let started_notify = Arc::new(Notify::new());

        let run = {
            let started = started.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            let started_notify = started_notify.clone();
            move |_, token: CancellationToken| {
                let started = started.clone();
                let active = active.clone();
                let max_active = max_active.clone();
                let started_notify = started_notify.clone();
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(now_active, Ordering::SeqCst);
                    started_notify.notify_waiters();
                    token.cancelled().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
        };

        let first = runtime.sync_accounts(vec![account(1, 1)], run).await;
        assert_eq!(first.started, 1);
        tokio::time::timeout(Duration::from_secs(1), started_notify.notified())
            .await
            .unwrap();

        // 同一个 Fn 不能重复传入已被移动的闭包；重新定义一个等价的 runner。
        let run_same = {
            let started = started.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            move |_, token: CancellationToken| {
                let started = started.clone();
                let active = active.clone();
                let max_active = max_active.clone();
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let now_active = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(now_active, Ordering::SeqCst);
                    token.cancelled().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
        };
        let second = runtime.sync_accounts(vec![account(1, 1)], run_same).await;
        assert_eq!(second.started, 0);
        assert_eq!(second.unchanged, 1);
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 1);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        runtime.stop_all().await;
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn revision_change_stops_old_poller_before_starting_new() {
        let runtime = WechatRuntime::new(AppMode::All);
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicUsize::new(0));

        let run = {
            let active = active.clone();
            let max_active = max_active.clone();
            let started = started.clone();
            move |_, token: CancellationToken| {
                let active = active.clone();
                let max_active = max_active.clone();
                let started = started.clone();
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(current, Ordering::SeqCst);
                    token.cancelled().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
        };
        runtime
            .sync_accounts(vec![account(1, 1)], run.clone())
            .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while started.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let report = runtime.sync_accounts(vec![account(1, 2)], run).await;
        assert_eq!(report.stopped, 1);
        assert_eq!(report.started, 1);
        tokio::time::timeout(Duration::from_secs(1), async {
            while started.load(Ordering::SeqCst) < 2 || active.load(Ordering::SeqCst) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert_eq!(active.load(Ordering::SeqCst), 1);
        runtime.stop_all().await;
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn disabled_or_deleted_account_is_cancelled() {
        let runtime = WechatRuntime::new(AppMode::Web);
        let active = Arc::new(AtomicUsize::new(0));
        let run = {
            let active = active.clone();
            move |_, token: CancellationToken| {
                let active = active.clone();
                async move {
                    active.fetch_add(1, Ordering::SeqCst);
                    token.cancelled().await;
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
        };
        runtime
            .sync_accounts(vec![account(1, 1), account(2, 1)], run.clone())
            .await;
        assert_eq!(runtime.running_accounts().await, 2);
        let report = runtime.sync_accounts(vec![account(2, 1)], run).await;
        assert_eq!(report.stopped, 1);
        assert_eq!(report.unchanged, 1);
        assert!(!runtime.contains(1).await);
        assert!(runtime.stop_account(2).await);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn stop_all_until_aborts_poller_that_ignores_cancel() {
        let runtime = WechatRuntime::new(AppMode::All);
        let started = Arc::new(Notify::new());
        let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let run = {
            let started = started.clone();
            let aborted = aborted.clone();
            move |_, _token: CancellationToken| {
                let started = started.clone();
                let aborted = aborted.clone();
                async move {
                    let _guard = DropFlag(aborted);
                    started.notify_waiters();
                    std::future::pending::<()>().await;
                }
            }
        };
        runtime.sync_accounts(vec![account(1, 1)], run).await;
        tokio::time::timeout(Duration::from_secs(1), started.notified())
            .await
            .unwrap();
        let begin = tokio::time::Instant::now();
        runtime
            .stop_all_until(begin + Duration::from_millis(50))
            .await;
        assert!(begin.elapsed() < Duration::from_millis(800));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !aborted.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!runtime.contains(1).await);
    }
}
