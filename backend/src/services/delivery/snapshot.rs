//! 从数据库加载投递通道快照。
//!
//! 快照只包含投递决策所需的公开信息：账号 ID、provider 稳定身份、接收人和
//! 绑定 ID；凭据与平台身份密文留在提交/执行阶段按需读取，不进入快照。

use std::collections::HashMap;

use sqlx::MySqlPool;

use crate::db::models::{
    ChannelTarget, DeliveryAccount, QqAccount, Recipient, RecipientBinding, WechatIlinkAccount,
};
use crate::db::queries;
use crate::services::delivery::domain::{
    AccountSnapshot, BindingSnapshot, ChannelMode, ChannelSnapshot, ChannelTargetSnapshot,
    Provider, RecipientSnapshot, TargetKind, TargetProvider,
};

/// 快照加载失败。
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// 通道不存在或已停用。
    #[error("投递通道不存在或已停用")]
    Unavailable,
    /// 通道没有任何投递账号。
    #[error("通道未配置投递账号")]
    NoAccounts,
    /// 通道配置不完整。
    #[error("投递配置不可用：{0}")]
    Invalid(String),
    /// 数据库不可用。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// 已加载的通道快照及其明细。
#[derive(Debug, Clone)]
pub struct LoadedChannel {
    /// 领域快照。
    pub snapshot: ChannelSnapshot,
    /// 接收人明细，用于生成安全的 target 标签。
    pub recipients: HashMap<i64, Recipient>,
    /// 绑定明细，用于复制平台身份密文与快照哈希。
    pub bindings: HashMap<i64, RecipientBinding>,
    /// 账号明细，用于确认 provider 私有配置存在。
    pub accounts: HashMap<i64, LoadedAccount>,
}

/// 一个投递账号及其 provider 私有配置。
#[derive(Debug, Clone)]
pub struct LoadedAccount {
    /// 通用账号。
    pub account: DeliveryAccount,
    /// QQ 配置。
    pub qq: Option<QqAccount>,
    /// 微信配置。
    pub wechat: Option<WechatIlinkAccount>,
}

/// 加载通道快照。
pub async fn load_channel(
    pool: &MySqlPool,
    channel_id: i64,
) -> Result<LoadedChannel, SnapshotError> {
    let state = queries::channels::find_runtime_state(pool, channel_id)
        .await?
        .ok_or(SnapshotError::Unavailable)?;
    if !state.enabled {
        return Err(SnapshotError::Unavailable);
    }
    let config = queries::channels::find_delivery_config(pool, channel_id)
        .await?
        .ok_or(SnapshotError::Unavailable)?;
    let legacy_parallel = config.mode == "parallel";
    let mode = if legacy_parallel {
        // 历史并行快照只用于边界拒绝；mode 占位为 Single，不会进入规划。
        ChannelMode::Single
    } else {
        config
            .mode
            .parse::<ChannelMode>()
            .map_err(|err| SnapshotError::Invalid(err.to_string()))?
    };
    let primary_provider = config
        .primary_provider
        .as_deref()
        .map(str::parse::<Provider>)
        .transpose()
        .map_err(|err: String| SnapshotError::Invalid(err))?;

    let destinations = queries::channel_destinations::list_for_channel(pool, channel_id).await?;
    if destinations.is_empty() {
        return Err(SnapshotError::NoAccounts);
    }

    let mut accounts = HashMap::with_capacity(destinations.len());
    let mut account_snapshots = Vec::with_capacity(destinations.len());
    let mut owner_user_id = None;
    for destination in destinations {
        let provider = destination
            .provider
            .parse::<Provider>()
            .map_err(|err| SnapshotError::Invalid(err.to_string()))?;
        let account = queries::delivery_accounts::find_by_id(pool, destination.delivery_account_id)
            .await?
            .ok_or_else(|| SnapshotError::Invalid("通道引用的投递账号不存在".to_string()))?;
        if account.provider.parse::<Provider>().ok() != Some(provider) {
            return Err(SnapshotError::Invalid(
                "通道 destination 与投递账号 provider 不一致".to_string(),
            ));
        }
        match owner_user_id {
            Some(existing) if existing != account.owner_user_id => {
                return Err(SnapshotError::Invalid(
                    "通道引用的投递账号属于不同所有者".to_string(),
                ));
            }
            Some(_) => {}
            None => owner_user_id = Some(account.owner_user_id),
        }

        let (qq, wechat, identity) = match provider {
            Provider::Qq => {
                let qq = queries::qq_accounts::find_by_delivery_account_id(pool, account.id)
                    .await?
                    .ok_or_else(|| SnapshotError::Invalid("QQ 投递账号缺少私有配置".to_string()))?;
                let identity = qq.qq_appid.trim().to_string();
                (Some(qq), None, identity)
            }
            Provider::WechatIlink => {
                let wechat =
                    queries::wechat_ilink_accounts::find_by_delivery_account_id(pool, account.id)
                        .await?
                        .ok_or_else(|| {
                            SnapshotError::Invalid("微信投递账号缺少私有配置".to_string())
                        })?;
                let identity = wechat.ilink_bot_id.trim().to_string();
                (None, Some(wechat), identity)
            }
        };

        account_snapshots.push(AccountSnapshot {
            id: account.id,
            owner_user_id: account.owner_user_id,
            provider,
            public_identity: identity,
            enabled: account.enabled,
        });
        accounts.insert(
            account.id,
            LoadedAccount {
                account,
                qq,
                wechat,
            },
        );
    }

    let targets = queries::channel_targets::list_for_channel(pool, channel_id).await?;
    let channel_targets = targets
        .into_iter()
        .map(channel_target_snapshot)
        .collect::<Result<Vec<_>, _>>()?;

    let recipient_ids: Vec<i64> = channel_targets
        .iter()
        .filter_map(|target| target.recipient_id)
        .collect();
    let mut recipients = HashMap::with_capacity(recipient_ids.len());
    for recipient_id in recipient_ids {
        if let Some(recipient) = queries::recipients::find_by_id(pool, recipient_id).await? {
            recipients.insert(recipient_id, recipient);
        }
    }

    let account_providers: HashMap<i64, Provider> = account_snapshots
        .iter()
        .map(|account| (account.id, account.provider))
        .collect();
    let mut bindings = HashMap::new();
    let mut binding_snapshots = Vec::new();
    for recipient_id in recipients.keys() {
        for (account_id, provider) in &account_providers {
            let Some(binding) = queries::recipient_bindings::find_for_recipient_account_provider(
                pool,
                *recipient_id,
                *account_id,
                provider.as_str(),
            )
            .await?
            else {
                continue;
            };
            binding_snapshots.push(BindingSnapshot {
                id: binding.id,
                recipient_id: binding.recipient_id,
                delivery_account_id: binding.delivery_account_id,
                provider: *provider,
                platform_identity_hash: binding.platform_user_hash.clone(),
                enabled: true,
            });
            bindings.insert(binding.id, binding);
        }
    }

    let owner_user_id = owner_user_id.ok_or(SnapshotError::NoAccounts)?;
    let snapshot = ChannelSnapshot {
        channel_id,
        owner_user_id,
        mode,
        legacy_parallel,
        primary_provider,
        accounts: account_snapshots,
        recipients: recipients
            .values()
            .map(|recipient| RecipientSnapshot {
                id: recipient.id,
                owner_user_id: recipient.owner_user_id,
                enabled: recipient.enabled,
            })
            .collect(),
        targets: channel_targets,
        bindings: binding_snapshots,
    };

    Ok(LoadedChannel {
        snapshot,
        recipients,
        bindings,
        accounts,
    })
}

fn channel_target_snapshot(target: ChannelTarget) -> Result<ChannelTargetSnapshot, SnapshotError> {
    let provider = target
        .provider
        .parse::<TargetProvider>()
        .map_err(|err| SnapshotError::Invalid(err.to_string()))?;
    let kind = match target.target_kind.as_str() {
        "recipient" => TargetKind::Recipient,
        "qq_group" => TargetKind::QqGroup,
        other => {
            return Err(SnapshotError::Invalid(format!("未知通道目标类型：{other}")));
        }
    };
    if kind == TargetKind::QqGroup
        && !target
            .qq_group_openid
            .as_deref()
            .is_some_and(crate::services::qq::is_valid_target)
    {
        return Err(SnapshotError::Invalid(
            "QQ 群 group_openid 只能包含字母、数字、下划线与连字符，且不超过 128 字符".to_string(),
        ));
    }
    Ok(ChannelTargetSnapshot {
        id: target.id,
        kind,
        provider,
        recipient_id: target.recipient_id,
        qq_group_id: target.qq_group_openid,
    })
}
