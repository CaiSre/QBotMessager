//! 微信 iLink 投递协议、登录、轮询与上下文生命周期。
//!
//! 模块边界：
//! - `client`：HTTP 协议、安全 URL、请求头与错误分类；
//! - `login`：二维码/PIN/重定向状态机与账号归并；
//! - `binding`：一次性绑定码状态与配额；
//! - `binding_store`：绑定码与接收人绑定的数据库事务；
//! - `inbound`：私聊消息的绑定与上下文持久化；
//! - `token`：上下文加密、待补发、提醒与恢复动作；
//! - `token_store`：上下文 token 的 stale 标记与超期清空；
//! - `poller`：游标、长轮询、消息解析、去重与健康；
//! - `runtime`：按 `APP_MODE` 管理每账号 poller 生命周期。
//! - `production`：生产 poller 后端与进程级监督任务。

pub mod account;
pub mod binding;
pub mod binding_store;
pub mod client;
pub mod health_store;
pub mod inbound;
pub mod login;
pub mod notice_store;
pub mod pending_store;
pub mod poller;
pub mod production;
pub mod quota;
pub mod runtime;
pub mod token;
pub mod token_store;

#[cfg(test)]
mod test_support;

pub use account::{
    ConfirmedLoginAccount, LoginAccountOutcome, WechatAccountError, WechatAccountService,
};
pub use binding::{
    BIND_CODE_LEN, BIND_CODE_TTL_SECONDS, BindCode, BindingAttempt, BindingError, BindingSession,
    BindingStatus, MAX_BIND_FAILURES, MAX_UNUSED_BIND_CODES, ensure_can_issue,
};
pub use binding_store::{
    BindingConsumeOutcome, BindingStoreError, IssuedBindingSession, WechatBindingService,
};
pub use client::{
    ApiBase, BotCredentials, BotToken, ChannelVersion, ClientSettings, InboundMessage, LoginQrPoll,
    LoginQrStatus, SendReceipt, UpdatesBatch, UserId, WechatClient, WechatError, WechatErrorKind,
    stable_client_id,
};
pub use health_store::{
    ALERT_TYPE_LOGIN_EXPIRED, ALERT_TYPE_POLLER_STALLED, WechatHealthStore, login_alert_key,
    poller_alert_key,
};
pub use inbound::{InboundError, InboundOutcome, WechatInboundService};
pub use login::{
    ExistingWechatAccount, LoginCredentials, LoginFailure, LoginMachine, LoginPhase,
    LoginReconcile, reconcile_login,
};
pub use notice_store::{
    KeepaliveClaim, KeepaliveReport, NEAR_EXPIRY_STATUS_ATTACHED, NOTICE_STATUS_PENDING,
    NoticeError, RecoveryNoticeOutcome, WechatNoticeService,
};
pub use pending_store::{
    ClaimedPending, PendingReplayOutcome, PendingReplayReport, PendingReplayRequest,
    PendingStageResult, PendingStoreError, REPLAY_LEASE_SECONDS, WechatPendingStore,
};
pub use poller::{
    InboundText, Poller, PollerBackend, PollerConfig, PollerExit, PollerHealthSnapshot,
    PollerHealthUpdate, PollerStatus,
};
pub use production::{POLLER_SYNC_SECONDS, spawn_poller_supervisor, sync_active_accounts};
pub use quota::{
    WechatQuotaContext, WechatQuotaPolicy, append_reminder_if_due, prepare, prepare_with_policy,
    record_success,
};
pub use runtime::{CancellationToken, PollerAccount, RuntimeReport, WechatRuntime};
pub use token::{
    ContextToken, NoticeLedger, NoticeType, PendingBook, PendingCancelReason, PendingMessage,
    PendingStageOutcome, PendingStatus, RecoveryAction, ReminderChannel, StoredContextToken,
    TokenError, TokenPolicy, delayed_body, near_expiry_reminder, near_expiry_text,
    recovery_confirmation,
};
pub use token_store::{TOKEN_CLEAR_BATCH_SIZE, WechatTokenStore};
