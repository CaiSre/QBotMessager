//! 投递编排领域逻辑。
//!
//! 这里只处理 provider、通道模式、目标快照和 delivery/leg/target 状态，
//! 不读写数据库，便于 API、worker 与单元测试共用同一套约束。

pub mod binding;
pub mod deidentify;
pub mod dispatch;
pub mod domain;
pub mod execution;
pub mod ingest;
pub mod job;
pub mod provider;
pub mod queue_ops;
pub mod runner;
pub mod shard;
pub mod snapshot;
pub mod submit;

pub use deidentify::{
    DeidentifyReport, REDACTED_GROUP_LABEL, REDACTED_PUSH_TARGET, REDACTED_RECIPIENT_LABEL,
    deidentify_account_history, deidentify_recipient_history,
};
pub use dispatch::{DispatchOutcome, DispatchReport, ReadyLeg, dispatch_ready_legs};
pub use domain::{
    AccountSnapshot, BindingSnapshot, ChannelMode, ChannelSnapshot, ChannelTargetSnapshot,
    DeliveryPlan, DeliveryState, DeliveryStatus, DeliverySummary, DispatchState, FallbackCandidate,
    GroupStatus, LegPlan, LegRole, LegStatus, PlanError, PlannedTarget, Provider,
    RecipientSnapshot, RetryError, RetrySelection, TargetKind, TargetProvider,
    TargetResultSnapshot, TargetStatus, aggregate_delivery, plan_delivery, plan_retry,
    retry_request_id, select_fallback_targets, summarize_delivery, validate_channel_configuration,
};
pub use execution::{LegExecutionReport, LegExecutionTarget, LegTargetResult, execute_leg_targets};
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
