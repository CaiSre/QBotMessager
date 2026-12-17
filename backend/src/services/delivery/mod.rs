//! 投递编排与身份领域逻辑。
//!
//! provider、通道模式、目标快照、delivery/leg/target 状态与账号/接收人/绑定
//! 生命周期在这里统一收敛，便于 API、worker 与单元测试共用同一套约束；
//! 通道配置校验与事务写入由 `channel_admin` 提供。

pub mod binding;
pub(crate) mod channel_admin;
pub mod deidentify;
pub mod domain;
pub mod execution;
pub mod identity;
/// 历史测试入口（非生产路径）；生产投递只走 `submit::submit_delivery`。
pub mod ingest;
pub mod job;
pub mod provider;
pub mod queue_ops;
pub mod runner;
pub mod shard;
pub mod snapshot;
pub mod submit;

pub(crate) use channel_admin::{
    ChannelDestinationIn, ChannelTargetIn, insert_channel_configuration,
    validate_channel_configuration_input,
};
pub use deidentify::{
    DeidentifyReport, REDACTED_GROUP_LABEL, REDACTED_RECIPIENT_LABEL, deidentify_account_history,
    deidentify_recipient_history,
};
pub use domain::{
    AccountSnapshot, BindingSnapshot, ChannelMode, ChannelSnapshot, ChannelTargetSnapshot,
    DeliveryPlan, DeliveryState, DeliveryStatus, DeliverySummary, DispatchState, FallbackCandidate,
    GroupStatus, LegPlan, LegRole, LegStatus, PlanError, PlannedTarget, Provider,
    RecipientSnapshot, RetryError, RetrySelection, TargetKind, TargetProvider,
    TargetResultSnapshot, TargetStatus, aggregate_delivery, plan_delivery, plan_retry,
    retry_request_id, select_fallback_targets, summarize_delivery, validate_channel_configuration,
};
pub use execution::{LegExecutionReport, LegExecutionTarget, LegTargetResult, execute_leg_targets};
pub use identity::{
    AccountDetails, AccountPatch, BindingDetails, BindingSessionDetails, IdentityActor,
    IssuedBindingSession, NewAccount, RecipientBindOutcome, RecipientDetails, WechatLoginDetails,
    account_details, consume_recipient_bind_code, create_account, create_binding_session,
    create_recipient, delete_account, delete_binding, delete_recipient,
    enabled_qq_accounts_by_app_id, get_binding_session, get_wechat_login, list_accounts,
    list_recipients, owned_account, owned_recipient, start_wechat_login, submit_wechat_verify_code,
    update_account, update_binding_keepalive, update_recipient, wechat_account_by_bot_id,
};
pub use ingest::{
    IngestDelivery, IngestError, IngestOutcome, ingest_delivery, load_channel_snapshot,
};
pub use job::{DeliveryLegJob, JobError, MAX_LEG_TARGETS, RenderedLegContent};
pub use provider::{
    BINDING_CHANGED_ERROR_CODE, BINDING_MISSING_ERROR_CODE, ProviderFailure, ProviderFailureKind,
    ProviderSendOutcome, qq_send_outcome, wechat_send_outcome,
};
pub use queue_ops::{
    DispatchError, LegDispatch, RecoveryReport, dispatch_leg, redispatch_ready_legs,
};
pub use shard::{AccountShardIdentity, account_shard_of, provider_account_identity};
pub use snapshot::{LoadedAccount, LoadedChannel, SnapshotError, load_channel};
pub use submit::{DeliverySubmission, SubmitError, SubmitOutcome, submit_delivery};
