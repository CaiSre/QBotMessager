//! 投递领域类型、校验与纯状态机。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 投递 provider。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    /// QQ 机器人。
    Qq,
    /// 微信 iLink。
    WechatIlink,
}

impl Provider {
    /// 数据库与队列使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Qq => "qq",
            Self::WechatIlink => "wechat_ilink",
        }
    }

    /// 面向用户的名称。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Qq => "QQ",
            Self::WechatIlink => "微信",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Provider {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "qq" => Ok(Self::Qq),
            "wechat_ilink" => Ok(Self::WechatIlink),
            other => Err(format!("未知投递 provider：{other}")),
        }
    }
}

/// 通道投递模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelMode {
    /// 单 provider。
    Single,
    /// 主备切换。
    Failover,
    /// 双 provider 并行。
    Parallel,
}

impl ChannelMode {
    /// 数据库与接口使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Failover => "failover",
            Self::Parallel => "parallel",
        }
    }
}

impl fmt::Display for ChannelMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ChannelMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "single" => Ok(Self::Single),
            "failover" => Ok(Self::Failover),
            "parallel" => Ok(Self::Parallel),
            other => Err(format!("未知通道模式：{other}")),
        }
    }
}

/// leg 在 delivery 中的角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LegRole {
    /// 主 leg；parallel 的两个 provider leg 都是主 leg。
    Primary,
    /// 主 leg 失败后的备用 leg。
    Fallback,
}

impl LegRole {
    /// 数据库与接口使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Fallback => "fallback",
        }
    }
}

/// 通道目标类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetKind {
    /// 逻辑接收人。
    Recipient,
    /// QQ 群。
    QqGroup,
}

impl TargetKind {
    /// 数据库与接口使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recipient => "recipient",
            Self::QqGroup => "qq_group",
        }
    }
}

/// 通道目标适用的 provider。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetProvider {
    /// 两个 provider 共用同一个逻辑接收人。
    Both,
    /// 只用于 QQ。
    Qq,
    /// 只用于微信。
    Wechat,
}

impl TargetProvider {
    /// 数据库与接口使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Qq => "qq",
            Self::Wechat => "wechat",
        }
    }

    /// 是否适用于指定 provider。
    pub const fn applies_to(self, provider: Provider) -> bool {
        match self {
            Self::Both => true,
            Self::Qq => matches!(provider, Provider::Qq),
            Self::Wechat => matches!(provider, Provider::WechatIlink),
        }
    }
}

impl FromStr for TargetProvider {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "both" => Ok(Self::Both),
            "qq" => Ok(Self::Qq),
            "wechat" => Ok(Self::Wechat),
            other => Err(format!("未知目标 provider：{other}")),
        }
    }
}

/// delivery 汇总状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStatus {
    /// 尚未开始执行。
    Pending,
    /// 至少一个 leg 正在执行。
    Running,
    /// 所有必需 target 均已送达。
    Delivered,
    /// 至少一个成功且至少一个终态失败或过期。
    Partial,
    /// 没有成功 target，且没有等待补发的 target。
    Failed,
    /// 未完成 target 全部在微信待补发窗口内。
    WaitingToken,
    /// 只存在过期失败。
    Expired,
    /// 投递或全部 target 已取消。
    Cancelled,
}

impl DeliveryStatus {
    /// 数据库与接口使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Delivered => "delivered",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::WaitingToken => "waiting_token",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    /// 是否终态。
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Delivered | Self::Partial | Self::Failed | Self::Expired | Self::Cancelled
        )
    }
}

impl fmt::Display for DeliveryStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// leg 状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegStatus {
    /// 等待投递或重试。
    Pending,
    /// 正在执行。
    Running,
    /// 所有必需 target 成功。
    Succeeded,
    /// 存在终态失败。
    Failed,
    /// 因条件不满足主动跳过。
    Skipped,
    /// 被取消。
    Cancelled,
    /// 主 leg 已覆盖全部目标，备用 leg 不需要执行。
    NotNeeded,
}

impl LegStatus {
    /// 数据库与接口使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
            Self::NotNeeded => "not_needed",
        }
    }

    /// 是否终态。
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Skipped | Self::Cancelled | Self::NotNeeded
        )
    }
}

/// target 状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetStatus {
    /// 尚未开始执行。
    Pending,
    /// 正在执行。
    Running,
    /// 已确认送达。
    Delivered,
    /// provider 返回成功但未给出消息 ID。
    DeliveredUnconfirmed,
    /// 终态失败。
    ///
    /// `binding_missing`、`binding_changed` 等执行前阻断也使用该状态，
    /// 具体原因写入 target 的 `error_code`，不新增 target 状态。
    Failed,
    /// 已取消；通常由其他 provider 已送达触发。
    Cancelled,
    /// 超过待补发窗口。
    Expired,
}

impl TargetStatus {
    /// 数据库与接口使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Delivered => "delivered",
            Self::DeliveredUnconfirmed => "delivered_unconfirmed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }

    /// 是否计入送达。
    pub const fn is_delivered(self) -> bool {
        matches!(self, Self::Delivered | Self::DeliveredUnconfirmed)
    }

    /// 是否处于终态。
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Delivered
                | Self::DeliveredUnconfirmed
                | Self::Failed
                | Self::Cancelled
                | Self::Expired
        )
    }
}

/// leg 是否已经派发到队列。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchState {
    /// 可派发或等待补派。
    Ready,
    /// 已成功写入队列。
    Queued,
    /// 上一次派发失败，维护任务应重试。
    Failed,
}

impl DispatchState {
    /// 数据库与接口使用的稳定值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Queued => "queued",
            Self::Failed => "failed",
        }
    }

    /// 是否需要维护任务补派。
    pub const fn needs_dispatch(self) -> bool {
        matches!(self, Self::Ready | Self::Failed)
    }
}

/// 投递账号快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSnapshot {
    /// 账号 ID。
    pub id: i64,
    /// 账号所有者。
    pub owner_user_id: i64,
    /// provider。
    pub provider: Provider,
    /// provider 内稳定身份：QQ AppID 或微信 iLink 机器人标识。
    pub public_identity: String,
    /// 是否启用。
    pub enabled: bool,
}

/// 逻辑接收人快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientSnapshot {
    /// 接收人 ID。
    pub id: i64,
    /// 接收人所有者。
    pub owner_user_id: i64,
    /// 是否启用。
    pub enabled: bool,
}

/// 接收人绑定快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingSnapshot {
    /// 绑定 ID。
    pub id: i64,
    /// 逻辑接收人 ID。
    pub recipient_id: i64,
    /// 投递账号 ID。
    pub delivery_account_id: i64,
    /// provider。
    pub provider: Provider,
    /// 平台身份的查找哈希；不得记录明文。
    pub platform_identity_hash: String,
    /// 绑定是否启用。
    pub enabled: bool,
}

/// 通道目标快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelTargetSnapshot {
    /// 通道目标 ID。
    pub id: i64,
    /// 目标类型。
    pub kind: TargetKind,
    /// 适用的 provider。
    pub provider: TargetProvider,
    /// 逻辑接收人；QQ 群目标为空。
    pub recipient_id: Option<i64>,
    /// QQ 群 openid；接收人目标为空。
    pub qq_group_id: Option<String>,
}

/// 通道及其账号、接收人、目标和绑定快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSnapshot {
    /// 通道 ID。
    pub channel_id: i64,
    /// 通道所有者。
    pub owner_user_id: i64,
    /// 投递模式。
    pub mode: ChannelMode,
    /// 主备模式的主 provider。
    pub primary_provider: Option<Provider>,
    /// 通道使用的投递账号。
    pub accounts: Vec<AccountSnapshot>,
    /// 通道引用的逻辑接收人。
    pub recipients: Vec<RecipientSnapshot>,
    /// 通道目标。
    pub targets: Vec<ChannelTargetSnapshot>,
    /// 接收人在账号下的绑定。
    pub bindings: Vec<BindingSnapshot>,
}

/// 一个 provider/账号的初始 leg 计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegPlan {
    /// provider。
    pub provider: Provider,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// 主 leg 或备用 leg。
    pub role: LegRole,
    /// 已按 provider 过滤的目标。
    pub targets: Vec<PlannedTarget>,
}

/// 初始 delivery 的 leg 计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryPlan {
    /// 通道模式。
    pub mode: ChannelMode,
    /// 主备模式的主 provider。
    pub primary_provider: Option<Provider>,
    /// 初始 leg；failover 只包含主 leg。
    pub legs: Vec<LegPlan>,
}

/// 已解析账号绑定的 target 快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTarget {
    /// 通道目标 ID，同时作为同一 delivery 内的逻辑 target 键。
    pub logical_target_id: i64,
    /// target 类型。
    pub kind: TargetKind,
    /// 逻辑接收人；QQ 群目标为空。
    pub recipient_id: Option<i64>,
    /// 创建时匹配到的绑定；为空时执行阶段记录 `binding_missing`。
    pub binding_id: Option<i64>,
    /// QQ 群 openid。
    pub qq_group_id: Option<String>,
}

/// 通道快照校验或规划错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// 通道没有任何账号。
    #[error("通道未配置投递账号")]
    NoAccounts,
    /// 账号所有者与通道不一致。
    #[error("投递账号 {account_id} 不属于通道所有者")]
    AccountOwnerMismatch { account_id: i64 },
    /// 账号已停用。
    #[error("投递账号 {account_id} 已停用")]
    AccountDisabled { account_id: i64 },
    /// provider 稳定身份为空。
    #[error("投递账号 {account_id} 缺少 provider 身份")]
    AccountIdentityMissing { account_id: i64 },
    /// 同一所有者的同一 provider 身份重复。
    #[error("{provider} 账号身份 {identity} 在同一所有者下重复")]
    DuplicateAccountIdentity {
        provider: Provider,
        identity: String,
    },
    /// 同一 provider 配置了多个账号。
    #[error("{provider} 配置了多个投递账号")]
    DuplicateAccountProvider { provider: Provider },
    /// 模式要求的账号组合不成立。
    #[error("{mode} 模式要求 {expected}，实际为 {actual}")]
    InvalidAccountSet {
        mode: ChannelMode,
        expected: &'static str,
        actual: String,
    },
    /// 主备模式缺少主 provider。
    #[error("主备模式缺少主 provider")]
    MissingPrimaryProvider,
    /// 非主备模式不应指定主 provider。
    #[error("{mode} 模式不能指定主 provider")]
    UnexpectedPrimaryProvider { mode: ChannelMode },
    /// 主 provider 不在通道账号内。
    #[error("主 provider {0} 未配置投递账号")]
    PrimaryProviderMissingAccount(Provider),
    /// 通道没有任何目标。
    #[error("通道没有配置投递目标")]
    NoTargets,
    /// 目标 ID 重复。
    #[error("通道目标 ID {target_id} 重复")]
    DuplicateTarget { target_id: i64 },
    /// 引用不存在的接收人。
    #[error("通道目标 {target_id} 引用的接收人不存在")]
    MissingRecipient { target_id: i64 },
    /// 引用已停用的接收人。
    #[error("通道目标 {target_id} 引用的接收人已停用")]
    RecipientDisabled { target_id: i64 },
    /// 接收人所有者与通道不一致。
    #[error("通道目标 {target_id} 的接收人不属于通道所有者")]
    RecipientOwnerMismatch { target_id: i64 },
    /// QQ 群目标字段不合法。
    #[error("QQ 群目标必须使用 QQ provider，且不能同时配置接收人")]
    InvalidQqGroupTarget,
    /// 主备模式包含 QQ 群。
    #[error("主备模式不允许 QQ 群目标")]
    QqGroupInFailover,
    /// 接收人目标字段不合法。
    #[error("接收人目标缺少 recipient_id 或错误配置了 QQ 群")]
    InvalidRecipientTarget,
    /// 目标不属于当前通道的任一 provider。
    #[error("通道目标 {target_id} 的 provider 与通道账号不匹配")]
    TargetProviderNotConfigured { target_id: i64 },
    /// 缺少目标所需的账号绑定。
    #[error("通道目标 {target_id} 缺少 {provider} 账号绑定")]
    BindingMissing { target_id: i64, provider: Provider },
    /// 绑定字段不合法。
    #[error("绑定 {binding_id} 的 provider、账号或接收人不匹配")]
    InvalidBinding { binding_id: i64 },
    /// 绑定所有者与通道不一致。
    #[error("绑定 {binding_id} 不属于通道所有者")]
    BindingOwnerMismatch { binding_id: i64 },
    /// 同一接收人在同一账号同一 provider 下有多条绑定。
    #[error("接收人 {recipient_id} 在账号 {account_id} 下有重复 {provider} 绑定")]
    DuplicateRecipientBinding {
        recipient_id: i64,
        account_id: i64,
        provider: Provider,
    },
    /// 同一账号同一 provider 下的平台身份重复。
    #[error("账号 {account_id} 下有重复的 {provider} 平台身份")]
    DuplicatePlatformIdentity { account_id: i64, provider: Provider },
    /// 绑定身份为空。
    #[error("绑定 {binding_id} 缺少平台身份")]
    BindingIdentityMissing { binding_id: i64 },
    /// 主备模式没有任何双边绑定接收人。
    #[error("主备模式没有双边绑定的接收人")]
    FailoverNeedsDualBinding,
    /// 并行分侧目标缺少一侧。
    #[error("并行分侧配置必须 QQ 与微信各至少有一个目标")]
    ParallelSideMissing,
    /// 运行时没有任何可用目标。
    #[error("{mode} 模式没有运行时可用目标")]
    NoUsableTargets { mode: ChannelMode },
}

/// 严格校验通道保存时的账号、归属、目标与绑定组合。
pub fn validate_channel_configuration(snapshot: &ChannelSnapshot) -> Result<(), PlanError> {
    let accounts = validate_accounts_and_mode(snapshot)?;
    validate_recipients_and_bindings(snapshot, &accounts)?;
    validate_targets_strict(snapshot, &accounts)
}

/// 为 delivery 创建初始 leg 计划。
///
/// 该函数按通道快照执行运行时规划：个别目标缺绑定不会被静默替换成其他账号，
/// 而是保留空 `binding_id` 供执行阶段记录 `binding_missing`；只有所有目标都
/// 不可用时才拒绝创建 delivery。
pub fn plan_delivery(snapshot: &ChannelSnapshot) -> Result<DeliveryPlan, PlanError> {
    let accounts = validate_accounts_and_mode(snapshot)?;
    validate_recipients_and_bindings(snapshot, &accounts)?;
    if snapshot.targets.is_empty() {
        return Err(PlanError::NoTargets);
    }

    let usable = snapshot
        .targets
        .iter()
        .any(|target| target_is_usable_at_runtime(snapshot, &accounts, target).unwrap_or(false));
    if !usable {
        return Err(PlanError::NoUsableTargets {
            mode: snapshot.mode,
        });
    }

    let bindings = binding_index(snapshot);
    let mut legs = Vec::with_capacity(2);
    match snapshot.mode {
        ChannelMode::Single => {
            let account = snapshot.accounts.first().expect("账号集合已校验");
            let targets = snapshot
                .targets
                .iter()
                .filter(|target| target.provider.applies_to(account.provider))
                .map(|target| planned_target(target, account, &bindings))
                .collect();
            legs.push(LegPlan {
                provider: account.provider,
                delivery_account_id: account.id,
                role: LegRole::Primary,
                targets,
            });
        }
        ChannelMode::Parallel => {
            for provider in [Provider::Qq, Provider::WechatIlink] {
                let account = accounts[&provider];
                let targets: Vec<PlannedTarget> = snapshot
                    .targets
                    .iter()
                    .filter(|target| target.provider.applies_to(provider))
                    .map(|target| planned_target(target, account, &bindings))
                    .collect();
                if !targets.is_empty() {
                    legs.push(LegPlan {
                        provider,
                        delivery_account_id: account.id,
                        role: LegRole::Primary,
                        targets,
                    });
                }
            }
        }
        ChannelMode::Failover => {
            let provider = snapshot
                .primary_provider
                .expect("主备模式已校验主 provider");
            let account = accounts[&provider];
            let targets = snapshot
                .targets
                .iter()
                .filter(|target| target.kind == TargetKind::Recipient)
                .map(|target| planned_target(target, account, &bindings))
                .collect();
            legs.push(LegPlan {
                provider,
                delivery_account_id: account.id,
                role: LegRole::Primary,
                targets,
            });
        }
    }

    if legs.iter().all(|leg| leg.targets.is_empty()) {
        return Err(PlanError::NoUsableTargets {
            mode: snapshot.mode,
        });
    }

    Ok(DeliveryPlan {
        mode: snapshot.mode,
        primary_provider: snapshot.primary_provider,
        legs,
    })
}

/// 主 leg 结束后选择备用 leg 的 target。
///
/// 只有失败、过期或等待微信上下文的接收人会进入备用 leg；已送达、已取消或
/// 正常执行中的 target 不参与主备切换。QQ 群不参与主备。
pub fn select_fallback_targets(
    snapshot: &ChannelSnapshot,
    primary_provider: Provider,
    fallback_provider: Provider,
    results: &[TargetResultSnapshot],
) -> Vec<FallbackCandidate> {
    if snapshot.mode != ChannelMode::Failover || primary_provider == fallback_provider {
        return Vec::new();
    }
    let Some(fallback_account) = snapshot
        .accounts
        .iter()
        .find(|account| account.provider == fallback_provider && account.enabled)
    else {
        return Vec::new();
    };
    let binding_by_recipient: HashMap<i64, i64> = snapshot
        .bindings
        .iter()
        .filter(|binding| {
            binding.enabled
                && binding.provider == fallback_provider
                && binding.delivery_account_id == fallback_account.id
        })
        .map(|binding| (binding.recipient_id, binding.id))
        .collect();

    let mut seen_recipients = HashSet::new();
    results
        .iter()
        .filter(|result| result.provider == primary_provider)
        .filter(|result| {
            result.status == TargetStatus::Failed
                || result.status == TargetStatus::Expired
                || (result.status == TargetStatus::Pending && result.context_expired)
        })
        .filter_map(|result| {
            let target = snapshot
                .targets
                .iter()
                .find(|target| target.id == result.logical_target_id)?;
            if target.kind != TargetKind::Recipient {
                return None;
            }
            let recipient_id = target.recipient_id?;
            let binding_id = binding_by_recipient.get(&recipient_id).copied()?;
            if !seen_recipients.insert(recipient_id) {
                return None;
            }
            Some(FallbackCandidate {
                source_target_id: result.target_id,
                logical_target_id: target.id,
                recipient_id,
                binding_id,
                fallback_provider,
                fallback_account_id: fallback_account.id,
            })
        })
        .collect()
}

/// 备用 leg 的 target 选择结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FallbackCandidate {
    /// 主 leg 的失败 target。
    pub source_target_id: i64,
    /// 同一 delivery 内的逻辑 target。
    pub logical_target_id: i64,
    /// 逻辑接收人。
    pub recipient_id: i64,
    /// 备用账号下的绑定。
    pub binding_id: i64,
    /// 备用 provider。
    pub fallback_provider: Provider,
    /// 备用投递账号。
    pub fallback_account_id: i64,
}

/// target 结果快照，用于主备选择、汇总与重试。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetResultSnapshot {
    /// `delivery_leg_targets` 主键。
    pub target_id: i64,
    /// 同一 delivery 内由通道目标生成的逻辑键。
    pub logical_target_id: i64,
    /// provider。
    pub provider: Provider,
    /// leg 角色。
    pub leg_role: LegRole,
    /// 当前状态。
    pub status: TargetStatus,
    /// 是否因微信上下文失效而等待补发。
    pub context_expired: bool,
}

/// delivery 汇总输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryState {
    /// delivery 下全部 target 的当前状态。
    pub targets: Vec<TargetResultSnapshot>,
    /// 是否已有 leg 入队或被 worker 领取。
    pub dispatch_started: bool,
    /// delivery 是否被人工取消。
    pub cancelled: bool,
}

/// 单个逻辑 target 在 failover/parallel 组合后的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupStatus {
    /// 尚未开始。
    Pending,
    /// 正在执行。
    Running,
    /// 已送达。
    Delivered,
    /// 部分 provider 成功。
    Partial,
    /// 终态失败。
    Failed,
    /// 只存在过期失败。
    Expired,
    /// 至少一个微信 target 等待上下文。
    Waiting,
    /// 已取消。
    Cancelled,
}

/// delivery 按逻辑 target 汇总后的状态与计数。
///
/// 同一逻辑 target 的 primary/fallback 或 parallel 行只贡献一个计数：
/// primary 失败但 fallback 成功时计为 delivered，不再把原 primary 行计为 failed。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliverySummary {
    /// 汇总状态。
    pub status: DeliveryStatus,
    /// 逻辑 target 总数。
    pub total_targets: i32,
    /// 已送达的逻辑 target 数，含仅由未确认结果送达的目标。
    pub delivered_targets: i32,
    /// 仅由 `delivered_unconfirmed` 结果送达的逻辑 target 数。
    pub unconfirmed_targets: i32,
    /// 未完全送达的逻辑 target 数，含 parallel 部分成功。
    pub failed_targets: i32,
    /// 尚未完成的逻辑 target 数。
    pub pending_targets: i32,
    /// 已取消的逻辑 target 数。
    pub cancelled_targets: i32,
    /// 已过期的逻辑 target 数。
    pub expired_targets: i32,
}

/// 按 target 结果汇总 delivery 状态。
///
/// 调用方必须在数据库事务中锁定 delivery 行后，用最新 target 集合调用本函数，
/// 避免 parallel 两个 leg 以旧快照覆盖彼此的终态。
pub fn aggregate_delivery(state: &DeliveryState) -> DeliveryStatus {
    summarize_delivery(state).status
}

/// 按逻辑 target 汇总 delivery 状态与计数。
pub fn summarize_delivery(state: &DeliveryState) -> DeliverySummary {
    let groups = group_targets(state);
    let statuses: Vec<GroupStatus> = groups.iter().map(|rows| aggregate_group(rows)).collect();
    let status = delivery_status(state, &statuses);
    let mut summary = DeliverySummary {
        status,
        total_targets: groups.len() as i32,
        delivered_targets: 0,
        unconfirmed_targets: 0,
        failed_targets: 0,
        pending_targets: 0,
        cancelled_targets: 0,
        expired_targets: 0,
    };

    for (rows, group) in groups.iter().zip(statuses.iter()) {
        match group {
            GroupStatus::Delivered => {
                summary.delivered_targets += 1;
                if !rows.iter().any(|row| row.status == TargetStatus::Delivered)
                    && rows
                        .iter()
                        .any(|row| row.status == TargetStatus::DeliveredUnconfirmed)
                {
                    summary.unconfirmed_targets += 1;
                }
            }
            GroupStatus::Partial | GroupStatus::Failed => summary.failed_targets += 1,
            GroupStatus::Pending | GroupStatus::Running | GroupStatus::Waiting => {
                summary.pending_targets += 1;
            }
            GroupStatus::Cancelled => summary.cancelled_targets += 1,
            GroupStatus::Expired => summary.expired_targets += 1,
        }
    }
    summary
}

fn group_targets(state: &DeliveryState) -> Vec<Vec<&TargetResultSnapshot>> {
    let mut groups: HashMap<i64, Vec<&TargetResultSnapshot>> = HashMap::new();
    for target in &state.targets {
        groups
            .entry(target.logical_target_id)
            .or_default()
            .push(target);
    }
    groups.into_values().collect()
}

fn delivery_status(state: &DeliveryState, statuses: &[GroupStatus]) -> DeliveryStatus {
    if state.cancelled {
        return DeliveryStatus::Cancelled;
    }
    if statuses.is_empty() {
        return if state.dispatch_started {
            DeliveryStatus::Running
        } else {
            DeliveryStatus::Pending
        };
    }

    if statuses.contains(&GroupStatus::Running) {
        return DeliveryStatus::Running;
    }
    if statuses.contains(&GroupStatus::Pending) {
        return if state.dispatch_started {
            DeliveryStatus::Running
        } else {
            DeliveryStatus::Pending
        };
    }

    let delivered = statuses
        .iter()
        .filter(|status| **status == GroupStatus::Delivered)
        .count();
    let waiting = statuses
        .iter()
        .filter(|status| **status == GroupStatus::Waiting)
        .count();
    let partial = statuses
        .iter()
        .filter(|status| **status == GroupStatus::Partial)
        .count();
    let failed = statuses
        .iter()
        .filter(|status| **status == GroupStatus::Failed)
        .count();
    let expired = statuses
        .iter()
        .filter(|status| **status == GroupStatus::Expired)
        .count();
    let cancelled = statuses
        .iter()
        .filter(|status| **status == GroupStatus::Cancelled)
        .count();

    if waiting > 0 {
        return if partial > 0 || failed > 0 || expired > 0 {
            DeliveryStatus::Partial
        } else {
            DeliveryStatus::WaitingToken
        };
    }
    if delivered == statuses.len() {
        return DeliveryStatus::Delivered;
    }
    if delivered > 0 || partial > 0 {
        return if partial > 0 || failed > 0 || expired > 0 {
            DeliveryStatus::Partial
        } else {
            DeliveryStatus::Delivered
        };
    }
    if cancelled == statuses.len() {
        return DeliveryStatus::Cancelled;
    }
    if failed == 0 && expired > 0 {
        return DeliveryStatus::Expired;
    }
    if failed > 0 || expired > 0 {
        return DeliveryStatus::Failed;
    }
    DeliveryStatus::Cancelled
}

/// 手动重试选择结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetrySelection {
    /// 需要复制的原 delivery target ID。
    pub source_target_ids: Vec<i64>,
}

/// 手动重试不可用原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RetryError {
    /// delivery 不处于可重试状态。
    #[error("delivery 状态 {0} 不允许重试")]
    NotRetryable(DeliveryStatus),
    /// 没有失败或过期 target 可复制。
    #[error("delivery 没有可重试的失败或过期 target")]
    NothingToRetry,
}

/// 选择手动重试要复制的 target。
pub fn plan_retry(
    status: DeliveryStatus,
    targets: &[TargetResultSnapshot],
) -> Result<RetrySelection, RetryError> {
    if !matches!(
        status,
        DeliveryStatus::Partial | DeliveryStatus::Failed | DeliveryStatus::Expired
    ) {
        return Err(RetryError::NotRetryable(status));
    }

    let mut groups: HashMap<i64, Vec<&TargetResultSnapshot>> = HashMap::new();
    for target in targets {
        groups
            .entry(target.logical_target_id)
            .or_default()
            .push(target);
    }

    let mut ids = Vec::new();
    for rows in groups.values() {
        let group = aggregate_group(rows);
        if group == GroupStatus::Delivered || group == GroupStatus::Cancelled {
            continue;
        }
        ids.extend(
            rows.iter()
                .filter(|target| {
                    target.status == TargetStatus::Failed || target.status == TargetStatus::Expired
                })
                .map(|target| target.target_id),
        );
    }
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Err(RetryError::NothingToRetry);
    }
    Ok(RetrySelection {
        source_target_ids: ids,
    })
}

/// 生成手动重试的稳定 request ID。
///
/// 同一源 delivery 与同一 API 幂等键得到相同 request ID；新 delivery 的
/// `request_id` 唯一约束即可阻止重复提交，同时不会命中旧 delivery 的 guard。
pub fn retry_request_id(source_delivery_id: i64, idempotency_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"retry:");
    hasher.update(source_delivery_id.to_string().as_bytes());
    hasher.update(b":");
    hasher.update(idempotency_key.as_bytes());
    let digest = hasher.finalize();
    crate::crypto::hex_lower(&digest[..16])
}

fn validate_accounts_and_mode(
    snapshot: &ChannelSnapshot,
) -> Result<HashMap<Provider, &AccountSnapshot>, PlanError> {
    if snapshot.accounts.is_empty() {
        return Err(PlanError::NoAccounts);
    }
    let mut accounts = HashMap::new();
    let mut identities = HashSet::new();
    for account in &snapshot.accounts {
        if account.owner_user_id != snapshot.owner_user_id {
            return Err(PlanError::AccountOwnerMismatch {
                account_id: account.id,
            });
        }
        if !account.enabled {
            return Err(PlanError::AccountDisabled {
                account_id: account.id,
            });
        }
        let identity = account.public_identity.trim();
        if identity.is_empty() {
            return Err(PlanError::AccountIdentityMissing {
                account_id: account.id,
            });
        }
        if !identities.insert((account.provider, identity.to_string())) {
            return Err(PlanError::DuplicateAccountIdentity {
                provider: account.provider,
                identity: identity.to_string(),
            });
        }
        if accounts.insert(account.provider, account).is_some() {
            return Err(PlanError::DuplicateAccountProvider {
                provider: account.provider,
            });
        }
    }

    let actual = provider_set_label(accounts.keys().copied());
    match snapshot.mode {
        ChannelMode::Single => {
            if accounts.len() != 1 {
                return Err(PlanError::InvalidAccountSet {
                    mode: snapshot.mode,
                    expected: "恰好一个 provider 账号",
                    actual,
                });
            }
            if snapshot.primary_provider.is_some() {
                return Err(PlanError::UnexpectedPrimaryProvider {
                    mode: snapshot.mode,
                });
            }
        }
        ChannelMode::Failover => {
            require_both_accounts(snapshot.mode, &accounts, actual)?;
            let primary = snapshot
                .primary_provider
                .ok_or(PlanError::MissingPrimaryProvider)?;
            if !accounts.contains_key(&primary) {
                return Err(PlanError::PrimaryProviderMissingAccount(primary));
            }
        }
        ChannelMode::Parallel => {
            require_both_accounts(snapshot.mode, &accounts, actual)?;
            if snapshot.primary_provider.is_some() {
                return Err(PlanError::UnexpectedPrimaryProvider {
                    mode: snapshot.mode,
                });
            }
        }
    }
    Ok(accounts)
}

fn require_both_accounts(
    mode: ChannelMode,
    accounts: &HashMap<Provider, &AccountSnapshot>,
    actual: String,
) -> Result<(), PlanError> {
    if accounts.len() != 2
        || !accounts.contains_key(&Provider::Qq)
        || !accounts.contains_key(&Provider::WechatIlink)
    {
        return Err(PlanError::InvalidAccountSet {
            mode,
            expected: "QQ 与微信各一个投递账号",
            actual,
        });
    }
    Ok(())
}

fn provider_set_label(providers: impl Iterator<Item = Provider>) -> String {
    let mut providers: Vec<&str> = providers.map(Provider::as_str).collect();
    providers.sort_unstable();
    providers.join(",")
}

fn validate_recipients_and_bindings(
    snapshot: &ChannelSnapshot,
    accounts: &HashMap<Provider, &AccountSnapshot>,
) -> Result<(), PlanError> {
    let recipients: HashMap<i64, &RecipientSnapshot> = snapshot
        .recipients
        .iter()
        .map(|recipient| (recipient.id, recipient))
        .collect();
    for recipient in &snapshot.recipients {
        if recipient.owner_user_id != snapshot.owner_user_id {
            return Err(PlanError::RecipientOwnerMismatch {
                target_id: recipient.id,
            });
        }
    }

    let account_ids = accounts
        .values()
        .map(|account| (account.id, account.provider))
        .collect::<HashMap<_, _>>();
    let mut binding_keys = HashSet::new();
    let mut platform_keys = HashSet::new();
    for binding in &snapshot.bindings {
        let Some(account_provider) = account_ids.get(&binding.delivery_account_id) else {
            return Err(PlanError::InvalidBinding {
                binding_id: binding.id,
            });
        };
        if *account_provider != binding.provider {
            return Err(PlanError::InvalidBinding {
                binding_id: binding.id,
            });
        }
        let Some(recipient) = recipients.get(&binding.recipient_id) else {
            return Err(PlanError::InvalidBinding {
                binding_id: binding.id,
            });
        };
        if recipient.owner_user_id != snapshot.owner_user_id {
            return Err(PlanError::BindingOwnerMismatch {
                binding_id: binding.id,
            });
        }
        if !binding_keys.insert((
            binding.recipient_id,
            binding.delivery_account_id,
            binding.provider,
        )) {
            return Err(PlanError::DuplicateRecipientBinding {
                recipient_id: binding.recipient_id,
                account_id: binding.delivery_account_id,
                provider: binding.provider,
            });
        }
        let identity = binding.platform_identity_hash.trim();
        if identity.is_empty() {
            return Err(PlanError::BindingIdentityMissing {
                binding_id: binding.id,
            });
        }
        if !platform_keys.insert((
            binding.delivery_account_id,
            binding.provider,
            identity.to_string(),
        )) {
            return Err(PlanError::DuplicatePlatformIdentity {
                account_id: binding.delivery_account_id,
                provider: binding.provider,
            });
        }
    }
    Ok(())
}

fn validate_targets_strict(
    snapshot: &ChannelSnapshot,
    accounts: &HashMap<Provider, &AccountSnapshot>,
) -> Result<(), PlanError> {
    if snapshot.targets.is_empty() {
        return Err(PlanError::NoTargets);
    }
    let recipients: HashMap<i64, &RecipientSnapshot> = snapshot
        .recipients
        .iter()
        .map(|recipient| (recipient.id, recipient))
        .collect();
    let bindings = binding_index(snapshot);
    let mut target_ids = HashSet::new();
    let mut qq_side = 0usize;
    let mut wechat_side = 0usize;

    for target in &snapshot.targets {
        if !target_ids.insert(target.id) {
            return Err(PlanError::DuplicateTarget {
                target_id: target.id,
            });
        }
        match target.kind {
            TargetKind::QqGroup => {
                if target.provider != TargetProvider::Qq
                    || target.recipient_id.is_some()
                    || target
                        .qq_group_id
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                {
                    return Err(PlanError::InvalidQqGroupTarget);
                }
                if snapshot.mode == ChannelMode::Failover {
                    return Err(PlanError::QqGroupInFailover);
                }
                if !accounts.contains_key(&Provider::Qq) {
                    return Err(PlanError::TargetProviderNotConfigured {
                        target_id: target.id,
                    });
                }
                qq_side += 1;
            }
            TargetKind::Recipient => {
                let recipient_id = target
                    .recipient_id
                    .ok_or(PlanError::InvalidRecipientTarget)?;
                if target.qq_group_id.is_some() {
                    return Err(PlanError::InvalidRecipientTarget);
                }
                let Some(recipient) = recipients.get(&recipient_id) else {
                    return Err(PlanError::MissingRecipient {
                        target_id: target.id,
                    });
                };
                if !recipient.enabled {
                    return Err(PlanError::RecipientDisabled {
                        target_id: target.id,
                    });
                }
                if recipient.owner_user_id != snapshot.owner_user_id {
                    return Err(PlanError::RecipientOwnerMismatch {
                        target_id: target.id,
                    });
                }

                match snapshot.mode {
                    ChannelMode::Single => {
                        let provider = snapshot.accounts[0].provider;
                        if !target.provider.applies_to(provider) {
                            return Err(PlanError::TargetProviderNotConfigured {
                                target_id: target.id,
                            });
                        }
                        let account = accounts[&provider];
                        require_binding(&bindings, target.id, recipient_id, account.id, provider)?;
                        if provider == Provider::Qq {
                            qq_side += 1;
                        } else {
                            wechat_side += 1;
                        }
                    }
                    ChannelMode::Failover => {
                        if target.provider != TargetProvider::Both {
                            return Err(PlanError::FailoverNeedsDualBinding);
                        }
                        for provider in [Provider::Qq, Provider::WechatIlink] {
                            require_binding(
                                &bindings,
                                target.id,
                                recipient_id,
                                accounts[&provider].id,
                                provider,
                            )?;
                        }
                        qq_side += 1;
                        wechat_side += 1;
                    }
                    ChannelMode::Parallel => match target.provider {
                        TargetProvider::Both => {
                            for provider in [Provider::Qq, Provider::WechatIlink] {
                                require_binding(
                                    &bindings,
                                    target.id,
                                    recipient_id,
                                    accounts[&provider].id,
                                    provider,
                                )?;
                            }
                            qq_side += 1;
                            wechat_side += 1;
                        }
                        TargetProvider::Qq => {
                            require_binding(
                                &bindings,
                                target.id,
                                recipient_id,
                                accounts[&Provider::Qq].id,
                                Provider::Qq,
                            )?;
                            qq_side += 1;
                        }
                        TargetProvider::Wechat => {
                            require_binding(
                                &bindings,
                                target.id,
                                recipient_id,
                                accounts[&Provider::WechatIlink].id,
                                Provider::WechatIlink,
                            )?;
                            wechat_side += 1;
                        }
                    },
                }
            }
        }
    }

    if snapshot.mode == ChannelMode::Failover && (qq_side == 0 || wechat_side == 0) {
        return Err(PlanError::FailoverNeedsDualBinding);
    }
    if snapshot.mode == ChannelMode::Parallel && (qq_side == 0 || wechat_side == 0) {
        return Err(PlanError::ParallelSideMissing);
    }
    Ok(())
}

fn binding_index(snapshot: &ChannelSnapshot) -> HashMap<(i64, i64, Provider), i64> {
    snapshot
        .bindings
        .iter()
        .filter(|binding| binding.enabled)
        .map(|binding| {
            (
                (
                    binding.delivery_account_id,
                    binding.recipient_id,
                    binding.provider,
                ),
                binding.id,
            )
        })
        .collect()
}

fn require_binding(
    bindings: &HashMap<(i64, i64, Provider), i64>,
    target_id: i64,
    recipient_id: i64,
    account_id: i64,
    provider: Provider,
) -> Result<(), PlanError> {
    if bindings.contains_key(&(account_id, recipient_id, provider)) {
        Ok(())
    } else {
        Err(PlanError::BindingMissing {
            target_id,
            provider,
        })
    }
}

fn planned_target(
    target: &ChannelTargetSnapshot,
    account: &AccountSnapshot,
    bindings: &HashMap<(i64, i64, Provider), i64>,
) -> PlannedTarget {
    let recipient_id = target.recipient_id;
    let binding_id = match (target.kind, recipient_id) {
        (TargetKind::Recipient, Some(recipient_id)) => bindings
            .get(&(account.id, recipient_id, account.provider))
            .copied(),
        _ => None,
    };
    PlannedTarget {
        logical_target_id: target.id,
        kind: target.kind,
        recipient_id,
        binding_id,
        qq_group_id: target.qq_group_id.clone(),
    }
}

fn target_is_usable_at_runtime(
    snapshot: &ChannelSnapshot,
    accounts: &HashMap<Provider, &AccountSnapshot>,
    target: &ChannelTargetSnapshot,
) -> Result<bool, PlanError> {
    match target.kind {
        TargetKind::QqGroup => Ok(snapshot.mode != ChannelMode::Failover
            && target.provider == TargetProvider::Qq
            && target
                .qq_group_id
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
            && accounts.contains_key(&Provider::Qq)),
        TargetKind::Recipient => {
            let recipient_id = target
                .recipient_id
                .ok_or(PlanError::InvalidRecipientTarget)?;
            let Some(recipient) = snapshot
                .recipients
                .iter()
                .find(|recipient| recipient.id == recipient_id)
            else {
                return Ok(false);
            };
            if !recipient.enabled || recipient.owner_user_id != snapshot.owner_user_id {
                return Ok(false);
            }
            Ok(snapshot.bindings.iter().any(|binding| {
                binding.enabled
                    && binding.recipient_id == recipient_id
                    && target.provider.applies_to(binding.provider)
                    && accounts
                        .get(&binding.provider)
                        .is_some_and(|account| account.id == binding.delivery_account_id)
            }))
        }
    }
}

fn aggregate_group(rows: &[&TargetResultSnapshot]) -> GroupStatus {
    if rows.is_empty() {
        return GroupStatus::Cancelled;
    }
    if rows.iter().any(|row| row.leg_role == LegRole::Fallback) {
        return aggregate_failover_group(rows);
    }
    if rows.len() == 1 {
        return group_status_from_target(rows[0]);
    }
    aggregate_parallel_group(rows)
}

fn aggregate_failover_group(rows: &[&TargetResultSnapshot]) -> GroupStatus {
    if rows.iter().any(|row| row.status.is_delivered()) {
        return GroupStatus::Delivered;
    }
    if rows.iter().any(|row| row.status == TargetStatus::Running) {
        return GroupStatus::Running;
    }
    if rows
        .iter()
        .any(|row| row.status == TargetStatus::Pending && row.context_expired)
    {
        return GroupStatus::Waiting;
    }
    if rows.iter().any(|row| row.status == TargetStatus::Pending) {
        return GroupStatus::Pending;
    }
    if rows.iter().any(|row| row.status == TargetStatus::Cancelled) {
        return GroupStatus::Cancelled;
    }
    if rows.iter().all(|row| row.status == TargetStatus::Expired) {
        return GroupStatus::Expired;
    }
    GroupStatus::Failed
}

fn aggregate_parallel_group(rows: &[&TargetResultSnapshot]) -> GroupStatus {
    if rows.iter().any(|row| row.status == TargetStatus::Running) {
        return GroupStatus::Running;
    }
    let pending: Vec<&&TargetResultSnapshot> = rows
        .iter()
        .filter(|row| row.status == TargetStatus::Pending)
        .collect();
    if !pending.is_empty() && pending.iter().all(|row| row.context_expired) {
        return GroupStatus::Waiting;
    }
    if !pending.is_empty() {
        return GroupStatus::Pending;
    }

    let delivered = rows.iter().filter(|row| row.status.is_delivered()).count();
    let failed = rows
        .iter()
        .filter(|row| row.status == TargetStatus::Failed)
        .count();
    let expired = rows
        .iter()
        .filter(|row| row.status == TargetStatus::Expired)
        .count();
    let cancelled = rows
        .iter()
        .filter(|row| row.status == TargetStatus::Cancelled)
        .count();

    if delivered == rows.len() {
        return GroupStatus::Delivered;
    }
    if delivered > 0 && failed + expired > 0 {
        return GroupStatus::Partial;
    }
    if delivered > 0 && cancelled > 0 {
        return GroupStatus::Delivered;
    }
    if failed == 0 && expired > 0 {
        return GroupStatus::Expired;
    }
    if failed > 0 || expired > 0 {
        return GroupStatus::Failed;
    }
    if cancelled == rows.len() {
        return GroupStatus::Cancelled;
    }
    GroupStatus::Failed
}

fn group_status_from_target(target: &TargetResultSnapshot) -> GroupStatus {
    match target.status {
        TargetStatus::Pending if target.context_expired => GroupStatus::Waiting,
        TargetStatus::Pending => GroupStatus::Pending,
        TargetStatus::Running => GroupStatus::Running,
        TargetStatus::Delivered | TargetStatus::DeliveredUnconfirmed => GroupStatus::Delivered,
        TargetStatus::Failed => GroupStatus::Failed,
        TargetStatus::Cancelled => GroupStatus::Cancelled,
        TargetStatus::Expired => GroupStatus::Expired,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: i64, provider: Provider, identity: &str) -> AccountSnapshot {
        AccountSnapshot {
            id,
            owner_user_id: 1,
            provider,
            public_identity: identity.to_string(),
            enabled: true,
        }
    }

    fn recipient(id: i64) -> RecipientSnapshot {
        RecipientSnapshot {
            id,
            owner_user_id: 1,
            enabled: true,
        }
    }

    fn binding(
        id: i64,
        recipient_id: i64,
        account_id: i64,
        provider: Provider,
        identity: &str,
    ) -> BindingSnapshot {
        BindingSnapshot {
            id,
            recipient_id,
            delivery_account_id: account_id,
            provider,
            platform_identity_hash: identity.to_string(),
            enabled: true,
        }
    }

    fn target(id: i64, recipient_id: i64, provider: TargetProvider) -> ChannelTargetSnapshot {
        ChannelTargetSnapshot {
            id,
            kind: TargetKind::Recipient,
            provider,
            recipient_id: Some(recipient_id),
            qq_group_id: None,
        }
    }

    fn dual_snapshot(mode: ChannelMode) -> ChannelSnapshot {
        ChannelSnapshot {
            channel_id: 7,
            owner_user_id: 1,
            mode,
            primary_provider: (mode == ChannelMode::Failover).then_some(Provider::Qq),
            accounts: vec![
                account(10, Provider::Qq, "qq-app"),
                account(20, Provider::WechatIlink, "ilink-bot"),
            ],
            recipients: vec![recipient(30)],
            targets: vec![target(100, 30, TargetProvider::Both)],
            bindings: vec![
                binding(1000, 30, 10, Provider::Qq, "qq-user"),
                binding(2000, 30, 20, Provider::WechatIlink, "wechat-user"),
            ],
        }
    }

    fn result(
        target_id: i64,
        logical_target_id: i64,
        provider: Provider,
        leg_role: LegRole,
        status: TargetStatus,
    ) -> TargetResultSnapshot {
        TargetResultSnapshot {
            target_id,
            logical_target_id,
            provider,
            leg_role,
            status,
            context_expired: false,
        }
    }

    #[test]
    fn single_configuration_uses_selected_provider() {
        let mut snapshot = dual_snapshot(ChannelMode::Single);
        snapshot.accounts.truncate(1);
        snapshot.bindings.truncate(1);
        snapshot.primary_provider = None;

        validate_channel_configuration(&snapshot).expect("单通道配置应有效");
        let plan = plan_delivery(&snapshot).expect("单通道计划应有效");
        assert_eq!(plan.legs.len(), 1);
        assert_eq!(plan.legs[0].provider, Provider::Qq);
        assert_eq!(plan.legs[0].targets[0].binding_id, Some(1000));
    }

    #[test]
    fn failover_plan_contains_only_primary_leg() {
        let snapshot = dual_snapshot(ChannelMode::Failover);
        let plan = plan_delivery(&snapshot).expect("主备计划应有效");
        assert_eq!(plan.legs.len(), 1);
        assert_eq!(plan.legs[0].role, LegRole::Primary);
        assert_eq!(plan.legs[0].provider, Provider::Qq);
    }

    #[test]
    fn parallel_plan_splits_shared_target_per_provider() {
        let snapshot = dual_snapshot(ChannelMode::Parallel);
        let plan = plan_delivery(&snapshot).expect("并行计划应有效");
        assert_eq!(plan.legs.len(), 2);
        assert_eq!(plan.legs[0].targets[0].binding_id, Some(1000));
        assert_eq!(plan.legs[1].targets[0].binding_id, Some(2000));
    }

    #[test]
    fn parallel_side_specific_targets_stay_on_their_side() {
        let mut snapshot = dual_snapshot(ChannelMode::Parallel);
        snapshot.recipients.push(recipient(31));
        snapshot.targets = vec![
            target(100, 30, TargetProvider::Qq),
            target(101, 31, TargetProvider::Wechat),
        ];
        snapshot.bindings = vec![
            binding(1000, 30, 10, Provider::Qq, "qq-user"),
            binding(2000, 31, 20, Provider::WechatIlink, "wechat-user"),
        ];

        let plan = plan_delivery(&snapshot).expect("并行分侧计划应有效");
        assert_eq!(plan.legs[0].targets[0].logical_target_id, 100);
        assert_eq!(plan.legs[1].targets[0].logical_target_id, 101);
    }

    #[test]
    fn failover_requires_dual_binding() {
        let mut snapshot = dual_snapshot(ChannelMode::Failover);
        snapshot.bindings.truncate(1);
        assert_eq!(
            validate_channel_configuration(&snapshot),
            Err(PlanError::BindingMissing {
                target_id: 100,
                provider: Provider::WechatIlink,
            })
        );
    }

    #[test]
    fn failover_rejects_qq_group() {
        let mut snapshot = dual_snapshot(ChannelMode::Failover);
        snapshot.targets.push(ChannelTargetSnapshot {
            id: 101,
            kind: TargetKind::QqGroup,
            provider: TargetProvider::Qq,
            recipient_id: None,
            qq_group_id: Some("group-1".to_string()),
        });
        assert_eq!(
            validate_channel_configuration(&snapshot),
            Err(PlanError::QqGroupInFailover)
        );
    }

    #[test]
    fn parallel_requires_targets_on_both_sides() {
        let mut snapshot = dual_snapshot(ChannelMode::Parallel);
        snapshot.targets = vec![target(100, 30, TargetProvider::Qq)];
        snapshot.bindings.truncate(1);
        assert_eq!(
            validate_channel_configuration(&snapshot),
            Err(PlanError::ParallelSideMissing)
        );
    }

    #[test]
    fn account_owner_and_identity_conflicts_are_rejected() {
        let mut snapshot = dual_snapshot(ChannelMode::Parallel);
        snapshot.accounts[1].owner_user_id = 2;
        assert_eq!(
            validate_channel_configuration(&snapshot),
            Err(PlanError::AccountOwnerMismatch { account_id: 20 })
        );

        let mut snapshot = dual_snapshot(ChannelMode::Parallel);
        snapshot.accounts.push(account(11, Provider::Qq, "qq-app"));
        assert_eq!(
            validate_channel_configuration(&snapshot),
            Err(PlanError::DuplicateAccountIdentity {
                provider: Provider::Qq,
                identity: "qq-app".to_string(),
            })
        );
    }

    #[test]
    fn duplicate_bindings_and_platform_identities_are_rejected() {
        let mut snapshot = dual_snapshot(ChannelMode::Parallel);
        snapshot
            .bindings
            .push(binding(3000, 30, 10, Provider::Qq, "qq-user-2"));
        assert_eq!(
            validate_channel_configuration(&snapshot),
            Err(PlanError::DuplicateRecipientBinding {
                recipient_id: 30,
                account_id: 10,
                provider: Provider::Qq,
            })
        );

        let mut snapshot = dual_snapshot(ChannelMode::Parallel);
        snapshot.recipients.push(recipient(31));
        snapshot.targets.push(target(101, 31, TargetProvider::Both));
        snapshot
            .bindings
            .push(binding(3000, 31, 10, Provider::Qq, "qq-user"));
        snapshot.bindings.push(binding(
            3001,
            31,
            20,
            Provider::WechatIlink,
            "wechat-user-2",
        ));
        assert_eq!(
            validate_channel_configuration(&snapshot),
            Err(PlanError::DuplicatePlatformIdentity {
                account_id: 10,
                provider: Provider::Qq,
            })
        );
    }

    #[test]
    fn runtime_all_targets_invalid_is_rejected() {
        let mut snapshot = dual_snapshot(ChannelMode::Single);
        snapshot.accounts.truncate(1);
        snapshot.primary_provider = None;
        snapshot.bindings.clear();
        assert_eq!(
            plan_delivery(&snapshot),
            Err(PlanError::NoUsableTargets {
                mode: ChannelMode::Single,
            })
        );
    }

    #[test]
    fn fallback_selection_only_contains_failed_recipients_with_bindings() {
        let snapshot = dual_snapshot(ChannelMode::Failover);
        let results = vec![
            result(1, 100, Provider::Qq, LegRole::Primary, TargetStatus::Failed),
            result(
                2,
                101,
                Provider::Qq,
                LegRole::Primary,
                TargetStatus::Delivered,
            ),
        ];
        assert_eq!(
            select_fallback_targets(&snapshot, Provider::Qq, Provider::WechatIlink, &results),
            vec![FallbackCandidate {
                source_target_id: 1,
                logical_target_id: 100,
                recipient_id: 30,
                binding_id: 2000,
                fallback_provider: Provider::WechatIlink,
                fallback_account_id: 20,
            }]
        );
    }

    #[test]
    fn fallback_is_not_needed_when_primary_all_succeeds() {
        let snapshot = dual_snapshot(ChannelMode::Failover);
        let results = vec![result(
            1,
            100,
            Provider::Qq,
            LegRole::Primary,
            TargetStatus::Delivered,
        )];
        assert!(
            select_fallback_targets(&snapshot, Provider::Qq, Provider::WechatIlink, &results)
                .is_empty()
        );
    }

    #[test]
    fn fallback_skips_failed_recipient_without_binding() {
        let mut snapshot = dual_snapshot(ChannelMode::Failover);
        snapshot.bindings.truncate(1);
        let results = vec![result(
            1,
            100,
            Provider::Qq,
            LegRole::Primary,
            TargetStatus::Failed,
        )];
        assert!(
            select_fallback_targets(&snapshot, Provider::Qq, Provider::WechatIlink, &results)
                .is_empty()
        );
    }

    #[test]
    fn aggregation_delivers_when_all_targets_succeed() {
        let state = DeliveryState {
            targets: vec![
                result(
                    1,
                    100,
                    Provider::Qq,
                    LegRole::Primary,
                    TargetStatus::Delivered,
                ),
                result(
                    2,
                    100,
                    Provider::WechatIlink,
                    LegRole::Primary,
                    TargetStatus::DeliveredUnconfirmed,
                ),
            ],
            dispatch_started: true,
            cancelled: false,
        };
        assert_eq!(aggregate_delivery(&state), DeliveryStatus::Delivered);
    }

    #[test]
    fn aggregation_handles_parallel_concurrent_completion() {
        let mut state = DeliveryState {
            targets: vec![
                result(
                    1,
                    100,
                    Provider::Qq,
                    LegRole::Primary,
                    TargetStatus::Delivered,
                ),
                result(
                    2,
                    100,
                    Provider::WechatIlink,
                    LegRole::Primary,
                    TargetStatus::Running,
                ),
            ],
            dispatch_started: true,
            cancelled: false,
        };
        assert_eq!(aggregate_delivery(&state), DeliveryStatus::Running);

        state.targets[1].status = TargetStatus::Delivered;
        assert_eq!(aggregate_delivery(&state), DeliveryStatus::Delivered);
    }

    #[test]
    fn aggregation_reports_partial_failed_and_expired() {
        let partial = DeliveryState {
            targets: vec![
                result(
                    1,
                    100,
                    Provider::Qq,
                    LegRole::Primary,
                    TargetStatus::Delivered,
                ),
                result(
                    2,
                    101,
                    Provider::WechatIlink,
                    LegRole::Primary,
                    TargetStatus::Failed,
                ),
            ],
            dispatch_started: true,
            cancelled: false,
        };
        assert_eq!(aggregate_delivery(&partial), DeliveryStatus::Partial);

        let failed = DeliveryState {
            targets: vec![
                result(1, 100, Provider::Qq, LegRole::Primary, TargetStatus::Failed),
                result(
                    2,
                    101,
                    Provider::WechatIlink,
                    LegRole::Primary,
                    TargetStatus::Failed,
                ),
            ],
            dispatch_started: true,
            cancelled: false,
        };
        assert_eq!(aggregate_delivery(&failed), DeliveryStatus::Failed);

        let expired = DeliveryState {
            targets: vec![result(
                1,
                100,
                Provider::WechatIlink,
                LegRole::Primary,
                TargetStatus::Expired,
            )],
            dispatch_started: true,
            cancelled: false,
        };
        assert_eq!(aggregate_delivery(&expired), DeliveryStatus::Expired);
    }

    #[test]
    fn aggregation_marks_waiting_token_for_unfinished_wechat_targets() {
        let mut waiting = result(
            1,
            100,
            Provider::WechatIlink,
            LegRole::Primary,
            TargetStatus::Pending,
        );
        waiting.context_expired = true;
        let state = DeliveryState {
            targets: vec![waiting],
            dispatch_started: true,
            cancelled: false,
        };
        assert_eq!(aggregate_delivery(&state), DeliveryStatus::WaitingToken);
    }

    #[test]
    fn failover_success_overrides_primary_failure() {
        let state = DeliveryState {
            targets: vec![
                result(1, 100, Provider::Qq, LegRole::Primary, TargetStatus::Failed),
                result(
                    2,
                    100,
                    Provider::WechatIlink,
                    LegRole::Fallback,
                    TargetStatus::Delivered,
                ),
            ],
            dispatch_started: true,
            cancelled: false,
        };
        assert_eq!(aggregate_delivery(&state), DeliveryStatus::Delivered);
    }

    #[test]
    fn failover_summary_counts_recipient_once_as_delivered() {
        let state = DeliveryState {
            targets: vec![
                result(1, 100, Provider::Qq, LegRole::Primary, TargetStatus::Failed),
                result(
                    2,
                    100,
                    Provider::WechatIlink,
                    LegRole::Fallback,
                    TargetStatus::Delivered,
                ),
            ],
            dispatch_started: true,
            cancelled: false,
        };
        let summary = summarize_delivery(&state);
        assert_eq!(summary.status, DeliveryStatus::Delivered);
        assert_eq!(summary.total_targets, 1);
        assert_eq!(summary.delivered_targets, 1);
        assert_eq!(summary.failed_targets, 0);
        assert_eq!(summary.unconfirmed_targets, 0);
    }

    #[test]
    fn summary_counts_partial_parallel_target_as_not_fully_delivered() {
        let state = DeliveryState {
            targets: vec![
                result(
                    1,
                    100,
                    Provider::Qq,
                    LegRole::Primary,
                    TargetStatus::Delivered,
                ),
                result(
                    2,
                    100,
                    Provider::WechatIlink,
                    LegRole::Primary,
                    TargetStatus::Failed,
                ),
            ],
            dispatch_started: true,
            cancelled: false,
        };
        let summary = summarize_delivery(&state);
        assert_eq!(summary.status, DeliveryStatus::Partial);
        assert_eq!(summary.total_targets, 1);
        assert_eq!(summary.delivered_targets, 0);
        assert_eq!(summary.failed_targets, 1);
        assert_eq!(
            summary.delivered_targets
                + summary.failed_targets
                + summary.pending_targets
                + summary.cancelled_targets
                + summary.expired_targets,
            summary.total_targets
        );
    }

    #[test]
    fn summary_marks_unconfirmed_only_when_no_confirmed_delivery_exists() {
        let unconfirmed = DeliveryState {
            targets: vec![result(
                1,
                100,
                Provider::WechatIlink,
                LegRole::Primary,
                TargetStatus::DeliveredUnconfirmed,
            )],
            dispatch_started: true,
            cancelled: false,
        };
        let summary = summarize_delivery(&unconfirmed);
        assert_eq!(summary.delivered_targets, 1);
        assert_eq!(summary.unconfirmed_targets, 1);

        let confirmed = DeliveryState {
            targets: vec![
                result(
                    1,
                    100,
                    Provider::Qq,
                    LegRole::Primary,
                    TargetStatus::Delivered,
                ),
                result(
                    2,
                    100,
                    Provider::WechatIlink,
                    LegRole::Primary,
                    TargetStatus::DeliveredUnconfirmed,
                ),
            ],
            dispatch_started: true,
            cancelled: false,
        };
        let summary = summarize_delivery(&confirmed);
        assert_eq!(summary.delivered_targets, 1);
        assert_eq!(summary.unconfirmed_targets, 0);
    }

    #[test]
    fn retry_selects_only_failed_or_expired_targets() {
        let targets = vec![
            result(
                1,
                100,
                Provider::Qq,
                LegRole::Primary,
                TargetStatus::Delivered,
            ),
            result(
                2,
                101,
                Provider::WechatIlink,
                LegRole::Primary,
                TargetStatus::Failed,
            ),
            result(
                3,
                102,
                Provider::WechatIlink,
                LegRole::Primary,
                TargetStatus::Expired,
            ),
        ];
        assert_eq!(
            plan_retry(DeliveryStatus::Partial, &targets),
            Ok(RetrySelection {
                source_target_ids: vec![2, 3]
            })
        );
    }

    #[test]
    fn retry_rejects_delivered_and_has_no_targets_when_nothing_failed() {
        assert_eq!(
            plan_retry(DeliveryStatus::Delivered, &[]),
            Err(RetryError::NotRetryable(DeliveryStatus::Delivered))
        );
        assert_eq!(
            plan_retry(
                DeliveryStatus::Failed,
                &[result(
                    1,
                    100,
                    Provider::Qq,
                    LegRole::Primary,
                    TargetStatus::Delivered,
                )]
            ),
            Err(RetryError::NothingToRetry)
        );
    }

    #[test]
    fn retry_request_id_is_stable_and_distinct_from_source_request() {
        let first = retry_request_id(42, "client-key");
        assert_eq!(first.len(), 32);
        assert_eq!(first, retry_request_id(42, "client-key"));
        assert_ne!(first, retry_request_id(42, "other-key"));
        assert_ne!(first, retry_request_id(43, "client-key"));
    }
}
