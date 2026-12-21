//! 从数据库加载投递通道快照。
//!
//! 快照只包含投递决策所需的公开信息：账号 ID、provider 稳定身份、接收人和
//! 绑定 ID；凭据与平台身份密文留在提交/执行阶段按需读取，不进入快照。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use sqlx::MySqlPool;

use crate::db::models::{
    ChannelTarget, DeliveryAccount, QqAccount, Recipient, RecipientBinding, WechatIlinkAccount,
};
use crate::db::queries;
use crate::services::delivery::domain::{
    AccountSnapshot, BindingSnapshot, ChannelMode, ChannelSnapshot, ChannelTargetSnapshot,
    DeliveryPlan, Provider, RecipientSnapshot, TargetKind, TargetProvider,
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
    let channel_owner = state.owner_user_id;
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
        if account.owner_user_id != channel_owner {
            return Err(SnapshotError::Invalid(
                "通道引用的投递账号不属于通道所有者".to_string(),
            ));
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
    let recipients: HashMap<i64, Recipient> =
        queries::recipients::find_by_ids(pool, &recipient_ids)
            .await?
            .into_iter()
            .map(|recipient| (recipient.id, recipient))
            .collect();
    for recipient_id in &recipient_ids {
        let Some(recipient) = recipients.get(recipient_id) else {
            return Err(SnapshotError::Invalid("通道目标的接收人不存在".to_string()));
        };
        if recipient.owner_user_id != channel_owner {
            return Err(SnapshotError::Invalid(
                "通道目标的接收人不属于通道所有者".to_string(),
            ));
        }
    }

    let account_providers: HashMap<i64, Provider> = account_snapshots
        .iter()
        .map(|account| (account.id, account.provider))
        .collect();
    let binding_recipient_ids: Vec<i64> = recipients.keys().copied().collect();
    let binding_accounts: Vec<(i64, &str)> = account_providers
        .iter()
        .map(|(account_id, provider)| (*account_id, provider.as_str()))
        .collect();
    let loaded_bindings = queries::recipient_bindings::list_for_recipient_accounts(
        pool,
        &binding_recipient_ids,
        &binding_accounts,
    )
    .await?;
    let mut bindings_by_pair = HashMap::with_capacity(loaded_bindings.len());
    for binding in loaded_bindings {
        bindings_by_pair.insert((binding.recipient_id, binding.delivery_account_id), binding);
    }
    let mut bindings = HashMap::with_capacity(bindings_by_pair.len());
    let mut binding_snapshots = Vec::with_capacity(bindings_by_pair.len());
    for recipient_id in recipients.keys() {
        for (account_id, provider) in &account_providers {
            let Some(binding) = bindings_by_pair.remove(&(*recipient_id, *account_id)) else {
                continue;
            };
            if binding.recipient_id != *recipient_id
                || binding.delivery_account_id != *account_id
                || binding.provider != provider.as_str()
            {
                return Err(SnapshotError::Invalid(
                    "接收人绑定与通道账号或接收人不匹配".to_string(),
                ));
            }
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

    let snapshot = ChannelSnapshot {
        channel_id,
        owner_user_id: channel_owner,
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

/// delivery 创建时持久化的备用侧投递快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryFallbackSnapshot {
    /// 通道所有者。
    pub owner_user_id: i64,
    /// 备用投递账号 ID。
    pub delivery_account_id: i64,
    /// 备用 provider。
    pub provider: String,
    /// 具备备用绑定的逻辑目标快照。
    pub targets: Vec<FallbackTargetSnapshot>,
}

/// 单个逻辑目标在备用侧的投递快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackTargetSnapshot {
    /// 通道目标 ID，同一 delivery 内的逻辑键。
    pub channel_target_id: i64,
    /// 逻辑接收人。
    pub recipient_id: i64,
    /// 备用账号下的绑定。
    pub recipient_binding_id: i64,
    /// 创建时加密的平台目标。
    pub platform_target: String,
    /// 创建时平台目标哈希。
    pub target_hash: String,
    /// 接收人展示标签。
    pub target_label: String,
}

/// 从创建时的通道快照构造备用侧快照；非 failover 返回 `None`。
///
/// `binding_ciphers` 提供绑定 ID 对应的加密平台身份，`recipient_labels`
/// 提供接收人展示名；缺失的绑定不会进入备用快照。
pub fn build_fallback_snapshot(
    snapshot: &ChannelSnapshot,
    plan: &DeliveryPlan,
    binding_ciphers: &HashMap<i64, String>,
    recipient_labels: &HashMap<i64, String>,
) -> Option<DeliveryFallbackSnapshot> {
    if plan.mode != ChannelMode::Failover {
        return None;
    }
    let primary_provider = plan.primary_provider?;
    let fallback_account = snapshot
        .accounts
        .iter()
        .find(|account| account.provider != primary_provider)?;
    let bindings: HashMap<i64, &BindingSnapshot> = snapshot
        .bindings
        .iter()
        .filter(|binding| {
            binding.enabled
                && binding.provider == fallback_account.provider
                && binding.delivery_account_id == fallback_account.id
        })
        .map(|binding| (binding.recipient_id, binding))
        .collect();
    let mut targets = Vec::new();
    for target in &snapshot.targets {
        if target.kind != TargetKind::Recipient {
            continue;
        }
        let Some(recipient_id) = target.recipient_id else {
            continue;
        };
        let Some(binding) = bindings.get(&recipient_id) else {
            continue;
        };
        let Some(platform_target) = binding_ciphers.get(&binding.id) else {
            continue;
        };
        let label = recipient_labels
            .get(&recipient_id)
            .cloned()
            .unwrap_or_else(|| "接收人".to_string());
        targets.push(FallbackTargetSnapshot {
            channel_target_id: target.id,
            recipient_id,
            recipient_binding_id: binding.id,
            platform_target: platform_target.clone(),
            target_hash: binding.platform_identity_hash.clone(),
            target_label: label,
        });
    }
    targets.sort_by_key(|target| target.channel_target_id);
    Some(DeliveryFallbackSnapshot {
        owner_user_id: snapshot.owner_user_id,
        delivery_account_id: fallback_account.id,
        provider: fallback_account.provider.as_str().to_string(),
        targets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::delivery::domain::{DeliveryPlan, LegPlan, LegRole};

    fn failover_snapshot() -> ChannelSnapshot {
        ChannelSnapshot {
            channel_id: 10,
            owner_user_id: 7,
            mode: ChannelMode::Failover,
            legacy_parallel: false,
            primary_provider: Some(Provider::Qq),
            accounts: vec![
                AccountSnapshot {
                    id: 1,
                    owner_user_id: 7,
                    provider: Provider::Qq,
                    public_identity: "app-1".to_string(),
                    enabled: true,
                },
                AccountSnapshot {
                    id: 2,
                    owner_user_id: 7,
                    provider: Provider::WechatIlink,
                    public_identity: "bot-1".to_string(),
                    enabled: true,
                },
            ],
            recipients: vec![
                RecipientSnapshot {
                    id: 11,
                    owner_user_id: 7,
                    enabled: true,
                },
                RecipientSnapshot {
                    id: 12,
                    owner_user_id: 7,
                    enabled: true,
                },
            ],
            targets: vec![
                ChannelTargetSnapshot {
                    id: 101,
                    kind: TargetKind::Recipient,
                    provider: TargetProvider::Both,
                    recipient_id: Some(11),
                    qq_group_id: None,
                },
                ChannelTargetSnapshot {
                    id: 102,
                    kind: TargetKind::Recipient,
                    provider: TargetProvider::Both,
                    recipient_id: Some(12),
                    qq_group_id: None,
                },
                ChannelTargetSnapshot {
                    id: 103,
                    kind: TargetKind::QqGroup,
                    provider: TargetProvider::Qq,
                    recipient_id: None,
                    qq_group_id: Some("group-1".to_string()),
                },
            ],
            bindings: vec![
                BindingSnapshot {
                    id: 201,
                    recipient_id: 11,
                    delivery_account_id: 2,
                    provider: Provider::WechatIlink,
                    platform_identity_hash: "hash-11".to_string(),
                    enabled: true,
                },
                BindingSnapshot {
                    id: 202,
                    recipient_id: 12,
                    delivery_account_id: 2,
                    provider: Provider::WechatIlink,
                    platform_identity_hash: "hash-12".to_string(),
                    enabled: false,
                },
                BindingSnapshot {
                    id: 203,
                    recipient_id: 11,
                    delivery_account_id: 1,
                    provider: Provider::Qq,
                    platform_identity_hash: "qq-hash-11".to_string(),
                    enabled: true,
                },
            ],
        }
    }

    #[test]
    fn fallback_snapshot_copies_primary_fallback_and_filters_targets() {
        let snapshot = failover_snapshot();
        let plan = DeliveryPlan {
            mode: ChannelMode::Failover,
            primary_provider: Some(Provider::Qq),
            legs: vec![LegPlan {
                provider: Provider::Qq,
                delivery_account_id: 1,
                role: LegRole::Primary,
                targets: Vec::new(),
            }],
        };
        let ciphers = HashMap::from([(201_i64, "enc-11".to_string()), (202, "enc-12".to_string())]);
        let labels = HashMap::from([
            (11_i64, "接收人 A".to_string()),
            (12, "接收人 B".to_string()),
        ]);

        let fallback = build_fallback_snapshot(&snapshot, &plan, &ciphers, &labels)
            .expect("failover 应生成备用快照");
        assert_eq!(fallback.owner_user_id, 7);
        assert_eq!(fallback.delivery_account_id, 2);
        assert_eq!(fallback.provider, "wechat_ilink");
        assert_eq!(fallback.targets.len(), 1);
        let target = &fallback.targets[0];
        assert_eq!(target.channel_target_id, 101);
        assert_eq!(target.recipient_id, 11);
        assert_eq!(target.recipient_binding_id, 201);
        assert_eq!(target.platform_target, "enc-11");
        assert_eq!(target.target_hash, "hash-11");
        assert_eq!(target.target_label, "接收人 A");

        let single = DeliveryPlan {
            mode: ChannelMode::Single,
            primary_provider: None,
            legs: Vec::new(),
        };
        assert!(build_fallback_snapshot(&snapshot, &single, &ciphers, &labels).is_none());
    }
}
