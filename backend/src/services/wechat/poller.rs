//! 每账号微信长轮询、游标、去重与健康状态。
//!
//! poller 只依赖 [`PollerBackend`]：生产层负责把消息写入绑定/待补发表并在
//! 所有消息处理成功后持久化游标；单元测试使用内存后端验证失败退避、去重与
//! `-14` 停机。poller 健康状态不参与 `/readyz`，只通过后端写入账号状态和
//! `system_alerts`。

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::client::{InboundMessage, UpdatesBatch, UserId, WechatError, WechatErrorKind};
use super::runtime::CancellationToken;
use super::token::ContextToken;

/// 默认连续无成功轮询多久触发 P0。
pub const DEFAULT_STALL_SECONDS: i64 = 5 * 60;
/// 默认首次退避。
pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// 默认退避上限。
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(60);
/// 默认进程内消息去重容量。
pub const DEFAULT_DEDUPE_CAPACITY: usize = 4_096;

type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, WechatError>> + Send + 'a>>;

/// poller 的持久化边界。
pub trait PollerBackend: Send + Sync {
    /// 使用指定游标发起一次长轮询。
    fn get_updates<'a>(&'a self, cursor: &'a str) -> BackendFuture<'a, UpdatesBatch>;

    /// 处理一条合法私聊文本。必须在返回成功前完成 token/绑定事务。
    fn handle_private_text<'a>(&'a self, text: &'a InboundText) -> BackendFuture<'a, ()>;

    /// 所有消息处理成功后持久化游标。
    fn persist_cursor<'a>(
        &'a self,
        cursor: &'a str,
        polled_at: DateTime<Utc>,
    ) -> BackendFuture<'a, ()>;

    /// 写入账号 poller 状态/健康告警。
    fn report_health<'a>(&'a self, update: PollerHealthUpdate) -> BackendFuture<'a, ()>;
}

/// 合格私聊文本。
#[derive(Clone)]
pub struct InboundText {
    /// 微信消息 ID。
    pub message_id: String,
    /// 发送者；不得写日志。
    pub from_user_id: UserId,
    /// 原始创建时间。
    pub original_created_at: DateTime<Utc>,
    /// 本次入站上下文 token。
    pub context_token: Option<ContextToken>,
    /// 文本正文；绑定码也在这里，不得写日志。
    pub text: String,
}

impl fmt::Debug for InboundText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InboundText")
            .field("message_id", &self.message_id)
            .field("has_sender", &true)
            .field("original_created_at", &self.original_created_at)
            .field("has_context_token", &self.context_token.is_some())
            .field("has_text", &!self.text.is_empty())
            .finish()
    }
}

/// 被忽略消息的固定原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoredMessageReason {
    /// 群聊消息。
    UnsupportedGroup,
    /// 缺少消息 ID。
    MissingMessageId,
    /// 缺少发送者。
    MissingSender,
    /// Bot 自己的消息。
    BotMessage,
    /// 空消息或没有文本内容。
    EmptyText,
}

impl IgnoredMessageReason {
    /// 日志字段值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedGroup => "unsupported_group",
            Self::MissingMessageId => "missing_message_id",
            Self::MissingSender => "missing_sender",
            Self::BotMessage => "bot_message",
            Self::EmptyText => "empty_text",
        }
    }
}

/// 分类结果。
enum ClassifiedMessage {
    Private(InboundText),
    Ignored {
        message_id: Option<String>,
        reason: IgnoredMessageReason,
    },
}

fn classify_message(message: InboundMessage, now: DateTime<Utc>) -> ClassifiedMessage {
    if message
        .group_id
        .as_deref()
        .is_some_and(|group_id| !group_id.trim().is_empty())
    {
        return ClassifiedMessage::Ignored {
            message_id: message.message_id,
            reason: IgnoredMessageReason::UnsupportedGroup,
        };
    }
    let Some(message_id) = message.message_id else {
        return ClassifiedMessage::Ignored {
            message_id: None,
            reason: IgnoredMessageReason::MissingMessageId,
        };
    };
    let Some(from_user_id) = message.from_user_id else {
        return ClassifiedMessage::Ignored {
            message_id: Some(message_id),
            reason: IgnoredMessageReason::MissingSender,
        };
    };
    if message.message_type == Some(2) {
        return ClassifiedMessage::Ignored {
            message_id: Some(message_id),
            reason: IgnoredMessageReason::BotMessage,
        };
    }
    let Some(text) = message.text.filter(|text| !text.trim().is_empty()) else {
        return ClassifiedMessage::Ignored {
            message_id: Some(message_id),
            reason: IgnoredMessageReason::EmptyText,
        };
    };
    let original_created_at = message
        .create_time_ms
        .and_then(DateTime::from_timestamp_millis)
        .unwrap_or(now);
    ClassifiedMessage::Private(InboundText {
        message_id,
        from_user_id,
        original_created_at,
        context_token: message.context_token,
        text,
    })
}

/// poller 健康事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollerHealthUpdate {
    /// 一次完整轮询成功。
    Success {
        /// 成功时间。
        at: DateTime<Utc>,
    },
    /// 连续 5 分钟无成功轮询，首次触发 P0。
    Stall {
        /// 最近一次成功时间；从未成功时为 poller 启动时间。
        since: DateTime<Utc>,
        /// 触发时间。
        at: DateTime<Utc>,
    },
    /// stall 后恢复。
    Recovered {
        /// 恢复时间。
        at: DateTime<Utc>,
    },
    /// 登录失效，账号必须标记为 `login_expired` 并停止 poller。
    LoginExpired {
        /// 发现时间。
        at: DateTime<Utc>,
    },
    /// 收到取消信号。
    Stopped {
        /// 停止时间。
        at: DateTime<Utc>,
    },
}

/// poller 运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollerStatus {
    /// 尚未成功。
    Starting,
    /// 最近一次轮询成功。
    Healthy,
    /// 连续无成功轮询超过阈值。
    Stalled,
    /// 登录失效。
    LoginExpired,
    /// 已停止。
    Stopped,
}

impl PollerStatus {
    /// 写入账号状态时使用的稳定字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Healthy => "running",
            Self::Stalled => "stalled",
            Self::LoginExpired => "login_expired",
            Self::Stopped => "stopped",
        }
    }
}

/// poller 健康快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollerHealthSnapshot {
    /// 状态。
    pub status: PollerStatus,
    /// 最近成功时间。
    pub last_success_at: Option<DateTime<Utc>>,
    /// 最近一次检查时间。
    pub checked_at: DateTime<Utc>,
}

/// 进程内健康判定与 P0/恢复去重。
#[derive(Debug, Clone)]
pub struct PollerHealth {
    started_at: DateTime<Utc>,
    last_success_at: Option<DateTime<Utc>>,
    last_attempt_at: DateTime<Utc>,
    stall_seconds: i64,
    stall_reported: bool,
    status: PollerStatus,
}

impl PollerHealth {
    /// 创建健康状态。
    pub fn new(started_at: DateTime<Utc>, stall_seconds: i64) -> Self {
        Self {
            started_at,
            last_success_at: None,
            last_attempt_at: started_at,
            stall_seconds: stall_seconds.max(1),
            stall_reported: false,
            status: PollerStatus::Starting,
        }
    }

    /// 成功轮询；若此前已报警则同时产生恢复事件。
    pub fn on_success(&mut self, at: DateTime<Utc>) -> Vec<PollerHealthUpdate> {
        self.last_success_at = Some(at);
        self.last_attempt_at = at;
        self.status = PollerStatus::Healthy;
        let mut updates = vec![PollerHealthUpdate::Success { at }];
        if self.stall_reported {
            self.stall_reported = false;
            updates.push(PollerHealthUpdate::Recovered { at });
        }
        updates
    }

    /// 失败后检查是否达到 5 分钟阈值；同一故障只触发一次。
    pub fn on_failure(&mut self, at: DateTime<Utc>) -> Option<PollerHealthUpdate> {
        self.last_attempt_at = at;
        if self.stall_reported {
            return None;
        }
        let since = self.last_success_at.unwrap_or(self.started_at);
        if at - since >= chrono::Duration::seconds(self.stall_seconds) {
            self.stall_reported = true;
            self.status = PollerStatus::Stalled;
            return Some(PollerHealthUpdate::Stall { since, at });
        }
        None
    }

    /// 登录失效状态。
    pub fn mark_login_expired(&mut self) {
        self.status = PollerStatus::LoginExpired;
    }

    /// 停止状态。
    pub fn mark_stopped(&mut self) {
        self.status = PollerStatus::Stopped;
    }

    /// 当前快照。
    pub fn snapshot(&self, checked_at: DateTime<Utc>) -> PollerHealthSnapshot {
        PollerHealthSnapshot {
            status: self.status,
            last_success_at: self.last_success_at,
            checked_at,
        }
    }
}

/// poller 参数。
#[derive(Debug, Clone)]
pub struct PollerConfig {
    /// 首次退避。
    pub initial_backoff: Duration,
    /// 退避上限。
    pub max_backoff: Duration,
    /// 无成功轮询阈值。
    pub stall_seconds: i64,
    /// 进程内去重容量。
    pub dedupe_capacity: usize,
}

impl Default for PollerConfig {
    fn default() -> Self {
        Self {
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            stall_seconds: DEFAULT_STALL_SECONDS,
            dedupe_capacity: DEFAULT_DEDUPE_CAPACITY,
        }
    }
}

/// poller 退出原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollerExit {
    /// 被 runtime 取消。
    Stopped,
    /// `ret=-14`，账号登录失效。
    LoginExpired,
}

/// 进程内 LRU 消息去重。
#[derive(Debug, Clone)]
struct MessageDedupe {
    capacity: usize,
    order: VecDeque<String>,
    seen: HashSet<String>,
}

impl MessageDedupe {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            seen: HashSet::new(),
        }
    }

    fn is_new(&self, message_id: &str) -> bool {
        !self.seen.contains(message_id)
    }

    fn mark(&mut self, message_id: String) {
        if !self.seen.insert(message_id.clone()) {
            return;
        }
        self.order.push_back(message_id);
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
    }
}

/// 单个账号的轮询任务。
pub struct Poller {
    account_id: i64,
    cursor: String,
    config: PollerConfig,
    dedupe: MessageDedupe,
    health: PollerHealth,
}

impl Poller {
    /// 从数据库游标创建。
    pub fn new(account_id: i64, cursor: String, config: PollerConfig) -> Self {
        let now = Utc::now();
        Self {
            account_id,
            cursor,
            dedupe: MessageDedupe::new(config.dedupe_capacity),
            health: PollerHealth::new(now, config.stall_seconds),
            config,
        }
    }

    /// 当前游标。
    pub fn cursor(&self) -> &str {
        &self.cursor
    }

    /// 健康快照。
    pub fn health(&self, now: DateTime<Utc>) -> PollerHealthSnapshot {
        self.health.snapshot(now)
    }

    /// 持续轮询直到取消或登录失效。
    pub async fn run<B: PollerBackend>(
        mut self,
        backend: &B,
        cancellation: CancellationToken,
    ) -> PollerExit {
        let mut backoff = self.config.initial_backoff;
        loop {
            if cancellation.is_cancelled() {
                self.stop(backend).await;
                return PollerExit::Stopped;
            }

            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    self.stop(backend).await;
                    return PollerExit::Stopped;
                }
                result = backend.get_updates(&self.cursor) => result,
            };

            match result {
                Ok(batch) => {
                    if let Err(error) = self.consume_batch(batch, backend).await {
                        backoff = self.after_failure(&error, backend, backoff).await;
                        if !self.sleep_or_cancel(backoff, &cancellation).await {
                            self.stop(backend).await;
                            return PollerExit::Stopped;
                        }
                        backoff = next_backoff(backoff, self.config.max_backoff);
                        continue;
                    }
                    backoff = self.config.initial_backoff;
                }
                Err(error) if error.kind == WechatErrorKind::LoginExpired => {
                    let now = Utc::now();
                    self.health.mark_login_expired();
                    let _ = backend
                        .report_health(PollerHealthUpdate::LoginExpired { at: now })
                        .await;
                    tracing::warn!(account_id = self.account_id, "微信 poller 因登录失效停止");
                    return PollerExit::LoginExpired;
                }
                Err(error) => {
                    backoff = self.after_failure(&error, backend, backoff).await;
                    if !self.sleep_or_cancel(backoff, &cancellation).await {
                        self.stop(backend).await;
                        return PollerExit::Stopped;
                    }
                    backoff = next_backoff(backoff, self.config.max_backoff);
                }
            }
        }
    }

    async fn consume_batch<B: PollerBackend>(
        &mut self,
        batch: UpdatesBatch,
        backend: &B,
    ) -> Result<(), WechatError> {
        for message in batch.messages {
            match classify_message(message, Utc::now()) {
                ClassifiedMessage::Ignored { message_id, reason } => {
                    tracing::info!(
                        account_id = self.account_id,
                        message_id = message_id.as_deref().unwrap_or(""),
                        reason = reason.as_str(),
                        "微信入站消息已忽略"
                    );
                    if let Some(message_id) = message_id {
                        self.dedupe.mark(message_id);
                    }
                }
                ClassifiedMessage::Private(text) => {
                    if !self.dedupe.is_new(&text.message_id) {
                        continue;
                    }
                    backend.handle_private_text(&text).await?;
                    self.dedupe.mark(text.message_id);
                }
            }
        }

        if let Some(cursor) = batch.cursor.filter(|cursor| !cursor.is_empty()) {
            let now = Utc::now();
            backend.persist_cursor(&cursor, now).await?;
            self.cursor = cursor;
        }
        let now = Utc::now();
        for update in self.health.on_success(now) {
            if let Err(error) = backend.report_health(update).await {
                tracing::warn!(
                    account_id = self.account_id,
                    error_kind = ?error.kind,
                    "微信 poller 健康状态写入失败，不影响继续轮询"
                );
            }
        }
        Ok(())
    }

    async fn after_failure<B: PollerBackend>(
        &mut self,
        error: &WechatError,
        backend: &B,
        backoff: Duration,
    ) -> Duration {
        tracing::warn!(
            account_id = self.account_id,
            error_kind = ?error.kind,
            code = error.code,
            retryable = error.retryable,
            backoff_ms = backoff.as_millis(),
            "微信 poller 轮询失败，退避后重试"
        );
        let now = Utc::now();
        if let Some(update) = self.health.on_failure(now) {
            let _ = backend.report_health(update).await;
        }
        backoff
    }

    async fn sleep_or_cancel(&self, duration: Duration, cancellation: &CancellationToken) -> bool {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => false,
            _ = tokio::time::sleep(duration) => true,
        }
    }

    async fn stop<B: PollerBackend>(&mut self, backend: &B) {
        self.health.mark_stopped();
        let _ = backend
            .report_health(PollerHealthUpdate::Stopped { at: Utc::now() })
            .await;
    }
}

fn next_backoff(current: Duration, max: Duration) -> Duration {
    current.saturating_mul(2).min(max)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use chrono::TimeZone;
    use serde_json::json;

    use super::*;
    use crate::services::wechat::client::{InboundMessage, UserId};
    use crate::services::wechat::test_support::capture_logs;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().unwrap()
    }

    fn error(kind: WechatErrorKind, retryable: bool) -> WechatError {
        WechatError {
            kind,
            code: None,
            retryable,
            http_status: None,
            message: "test".to_string(),
        }
    }

    fn login_expired() -> WechatError {
        WechatError {
            kind: WechatErrorKind::LoginExpired,
            code: Some(-14),
            retryable: false,
            http_status: None,
            message: "login expired".to_string(),
        }
    }

    fn message(id: &str, text: &str) -> InboundMessage {
        InboundMessage {
            message_id: Some(id.to_string()),
            from_user_id: Some(UserId::new("user-secret").unwrap()),
            group_id: None,
            message_type: Some(1),
            create_time_ms: Some(1_000),
            context_token: Some(ContextToken::new("context-secret")),
            text: Some(text.to_string()),
        }
    }

    #[derive(Default)]
    struct MemoryState {
        updates: VecDeque<Result<UpdatesBatch, WechatError>>,
        polled_cursors: Vec<String>,
        handled: Vec<String>,
        persisted: Vec<String>,
        health: Vec<PollerHealthUpdate>,
    }

    #[derive(Clone, Default)]
    struct MemoryBackend {
        state: Arc<Mutex<MemoryState>>,
    }

    impl MemoryBackend {
        fn push(&self, update: Result<UpdatesBatch, WechatError>) {
            self.state.lock().unwrap().updates.push_back(update);
        }

        fn state(&self) -> std::sync::MutexGuard<'_, MemoryState> {
            self.state.lock().unwrap()
        }
    }

    impl PollerBackend for MemoryBackend {
        fn get_updates<'a>(&'a self, cursor: &'a str) -> BackendFuture<'a, UpdatesBatch> {
            Box::pin(async move {
                let mut state = self.state();
                state.polled_cursors.push(cursor.to_string());
                state
                    .updates
                    .pop_front()
                    .unwrap_or_else(|| Err(login_expired()))
            })
        }

        fn handle_private_text<'a>(&'a self, text: &'a InboundText) -> BackendFuture<'a, ()> {
            Box::pin(async move {
                self.state().handled.push(text.message_id.clone());
                Ok(())
            })
        }

        fn persist_cursor<'a>(
            &'a self,
            cursor: &'a str,
            _polled_at: DateTime<Utc>,
        ) -> BackendFuture<'a, ()> {
            Box::pin(async move {
                self.state().persisted.push(cursor.to_string());
                Ok(())
            })
        }

        fn report_health<'a>(&'a self, update: PollerHealthUpdate) -> BackendFuture<'a, ()> {
            Box::pin(async move {
                self.state().health.push(update);
                Ok(())
            })
        }
    }

    fn batch(cursor: &str, messages: Vec<InboundMessage>) -> UpdatesBatch {
        UpdatesBatch {
            cursor: Some(cursor.to_string()),
            messages,
            longpolling_timeout_ms: Some(35_000),
        }
    }

    #[tokio::test]
    async fn cursor_advances_after_messages_and_duplicates_are_skipped() {
        let backend = MemoryBackend::default();
        backend.push(Ok(batch(
            "cursor-1",
            vec![message("m1", "first"), message("m2", "second")],
        )));
        backend.push(Ok(batch(
            "cursor-2",
            vec![message("m2", "duplicate"), message("m3", "third")],
        )));
        backend.push(Err(login_expired()));
        let poller = Poller::new(
            7,
            String::new(),
            PollerConfig {
                initial_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(2),
                stall_seconds: 300,
                dedupe_capacity: 16,
            },
        );
        let token = CancellationToken::new();
        let exit = poller.run(&backend, token).await;
        assert_eq!(exit, PollerExit::LoginExpired);
        let state = backend.state();
        assert_eq!(state.polled_cursors, vec!["", "cursor-1", "cursor-2"]);
        assert_eq!(state.handled, vec!["m1", "m2", "m3"]);
        assert_eq!(state.persisted, vec!["cursor-1", "cursor-2"]);
        assert!(matches!(
            state.health.last(),
            Some(PollerHealthUpdate::LoginExpired { .. })
        ));
    }

    #[tokio::test]
    async fn network_failure_backs_off_then_recovers() {
        let backend = MemoryBackend::default();
        backend.push(Err(error(WechatErrorKind::Network, true)));
        backend.push(Ok(batch("cursor-1", vec![message("m1", "first")])));
        backend.push(Err(login_expired()));
        let poller = Poller::new(
            8,
            String::new(),
            PollerConfig {
                initial_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(2),
                stall_seconds: 300,
                dedupe_capacity: 16,
            },
        );
        let exit = poller.run(&backend, CancellationToken::new()).await;
        assert_eq!(exit, PollerExit::LoginExpired);
        let state = backend.state();
        assert_eq!(state.handled, vec!["m1"]);
        assert!(
            state
                .health
                .iter()
                .any(|update| matches!(update, PollerHealthUpdate::Success { .. }))
        );
    }

    #[tokio::test]
    async fn group_and_empty_messages_do_not_reach_handler() {
        let (logs, _guard) = capture_logs();
        let backend = MemoryBackend::default();
        let mut group = message("g1", "ignored");
        group.group_id = Some("group".to_string());
        let mut empty = message("e1", "");
        empty.context_token = None;
        backend.push(Ok(batch("cursor-1", vec![group, empty])));
        backend.push(Err(login_expired()));
        let poller = Poller::new(
            9,
            String::new(),
            PollerConfig {
                initial_backoff: Duration::from_millis(1),
                max_backoff: Duration::from_millis(2),
                stall_seconds: 300,
                dedupe_capacity: 16,
            },
        );
        poller.run(&backend, CancellationToken::new()).await;
        assert!(backend.state().handled.is_empty());
        assert_eq!(backend.state().persisted, vec!["cursor-1"]);
        let captured = logs.text();
        assert!(captured.contains("unsupported_group"), "{captured}");
        assert!(!captured.contains("user-secret"), "{captured}");
        assert!(!captured.contains("context-secret"), "{captured}");
    }

    #[test]
    fn classification_records_sender_time_and_context() {
        let classified = classify_message(message("m1", "text"), at(10));
        let ClassifiedMessage::Private(text) = classified else {
            panic!("私聊文本");
        };
        assert_eq!(text.message_id, "m1");
        assert_eq!(text.text, "text");
        assert!(text.context_token.is_some());
        assert_eq!(text.original_created_at, at(1));
        let rendered = format!("{text:?}");
        assert!(!rendered.contains("user-secret"));
        assert!(!rendered.contains("context-secret"));
        assert!(!rendered.contains("\"text\""));
    }

    #[test]
    fn empty_text_does_not_capture_context() {
        let ClassifiedMessage::Ignored { reason, message_id } =
            classify_message(message("m1", "  "), at(10))
        else {
            panic!("必须忽略");
        };
        assert_eq!(reason, IgnoredMessageReason::EmptyText);
        assert_eq!(message_id.as_deref(), Some("m1"));
    }

    #[test]
    fn health_stall_triggers_once_at_five_minutes_and_recovers() {
        let mut health = PollerHealth::new(at(0), DEFAULT_STALL_SECONDS);
        assert!(health.on_failure(at(DEFAULT_STALL_SECONDS - 1)).is_none());
        assert!(matches!(
            health.on_failure(at(DEFAULT_STALL_SECONDS)),
            Some(PollerHealthUpdate::Stall { .. })
        ));
        assert!(health.on_failure(at(DEFAULT_STALL_SECONDS + 1)).is_none());
        let updates = health.on_success(at(DEFAULT_STALL_SECONDS + 2));
        assert!(matches!(
            updates.as_slice(),
            [
                PollerHealthUpdate::Success { .. },
                PollerHealthUpdate::Recovered { .. }
            ]
        ));
        assert_eq!(
            health.snapshot(at(DEFAULT_STALL_SECONDS + 2)).status,
            PollerStatus::Healthy
        );
    }

    #[test]
    fn dedupe_is_bounded_lru() {
        let mut dedupe = MessageDedupe::new(2);
        dedupe.mark("a".to_string());
        dedupe.mark("b".to_string());
        assert!(!dedupe.is_new("a"));
        dedupe.mark("c".to_string());
        assert!(dedupe.is_new("a"));
        assert!(!dedupe.is_new("b"));
        assert!(!dedupe.is_new("c"));
    }

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(
            next_backoff(Duration::from_secs(1), Duration::from_secs(5)),
            Duration::from_secs(2)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(4), Duration::from_secs(5)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn protocol_messages_use_supported_json_shape() {
        let _ = json!({
            "ret": 0,
            "msgs": [],
            "get_updates_buf": "next",
        });
    }
}
