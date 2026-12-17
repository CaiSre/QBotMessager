//! 历史测试入口：旧版通道快照加载与 delivery 创建。
//!
//! 生产 Webhook 投递已统一走 [`super::submit::submit_delivery`] 与
//! [`super::snapshot::load_channel`]；本模块不再被 API、worker 或队列调用，
//! 仅保留给集成测试构造早期投递场景，新代码不得依赖。

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use serde_json::Value;

use crate::crypto::{decrypt_secret, encrypt_secret, hash_token};
use crate::db::models::{
    Channel, TARGET_PROVIDER_BOTH, TARGET_PROVIDER_QQ, TARGET_PROVIDER_WECHAT,
};
use crate::db::queries;
use crate::error::AppError;
use crate::services::delivery::domain::{
    AccountSnapshot, BindingSnapshot, ChannelMode, ChannelSnapshot, ChannelTargetSnapshot,
    PlanError, Provider, RecipientSnapshot, TargetKind, TargetProvider, plan_delivery,
};
use crate::services::delivery::snapshot::build_fallback_snapshot;

/// 一次 Webhook 创建 delivery 的输入。
pub struct IngestDelivery<'a> {
    /// 已鉴权通道。
    pub channel: &'a Channel,
    /// 请求级幂等 ID。
    pub request_id: &'a str,
    /// 插件给出的平台投递 ID。
    pub provider_delivery_id: Option<&'a str>,
    /// 推送来源（可能被调试头覆盖）。
    pub push_source: &'a str,
    /// 来源消息类型。
    pub source_msgtype: &'a str,
    /// 原始请求体。
    pub payload: &'a Value,
    /// 渲染后的正文。
    pub content_text: &'a str,
    /// Webhook 解密主密钥。
    pub secret_key: Option<&'a str>,
    /// 当前时间。
    pub now: NaiveDateTime,
}

/// delivery 创建结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    /// 新建 delivery。
    Created {
        /// delivery 主键。
        delivery_id: i64,
    },
    /// 平台投递 ID 已存在，返回原 delivery。
    Duplicate {
        /// delivery 主键。
        delivery_id: i64,
    },
}

/// delivery 快照或持久化错误。
#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    /// 数据库错误。
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// 通道没有运行时可用目标。
    #[error("通道没有可用的投递目标")]
    NoTargets,
    /// 通道配置不可用于运行时投递。
    #[error("{0}")]
    Configuration(String),
}

impl IngestError {
    /// 映射为 Webhook 插件响应所需的错误语义。
    pub fn app_error(self) -> AppError {
        match self {
            Self::Database(err) => err.into(),
            Self::NoTargets => AppError::validation("通道没有可用的投递目标"),
            Self::Configuration(message) => AppError::configuration(message),
        }
    }
}

/// 历史测试用快照加载。账号或目标已删除时返回配置错误，不借用其他账号。
pub async fn load_channel_snapshot(
    state: &crate::state::AppState,
    channel: &Channel,
    secret_key: Option<&str>,
) -> Result<ChannelSnapshot, IngestError> {
    let accounts = queries::channel_destinations::list_for_channel(&state.pool, channel.id).await?;
    let mut account_snapshots = Vec::with_capacity(accounts.len());
    for destination in accounts {
        let provider = destination.provider.parse::<Provider>().map_err(|err| {
            IngestError::Configuration(format!("通道 destination 配置无效：{err}"))
        })?;
        let account =
            queries::delivery_accounts::find_by_id(&state.pool, destination.delivery_account_id)
                .await?
                .ok_or_else(|| {
                    IngestError::Configuration("通道引用的投递账号已删除".to_string())
                })?;
        if account.owner_user_id != channel.owner_user_id {
            return Err(IngestError::Configuration(
                "通道引用的投递账号不属于通道所有者".to_string(),
            ));
        }
        let identity = match provider {
            Provider::Qq => {
                let qq = queries::qq_accounts::find_by_delivery_account_id(&state.pool, account.id)
                    .await?;
                if let Some(qq) = qq.as_ref()
                    && decrypt_secret(&qq.qq_app_secret, secret_key).is_err()
                {
                    return Err(IngestError::Configuration(
                        "投递配置不可用：QQ 账号密钥无法解密".to_string(),
                    ));
                }
                qq.map(|qq| qq.qq_appid)
            }
            Provider::WechatIlink => {
                match queries::wechat_ilink_accounts::find_by_delivery_account_id(
                    &state.pool,
                    account.id,
                )
                .await?
                {
                    Some(wechat) if wechat.login_state == "active" => {
                        if decrypt_secret(&wechat.bot_token, secret_key).is_err()
                            || wechat
                                .ilink_user_id
                                .as_deref()
                                .filter(|value| !value.is_empty())
                                .is_some_and(|value| decrypt_secret(value, secret_key).is_err())
                        {
                            return Err(IngestError::Configuration(
                                "投递配置不可用：微信账号凭据无法解密".to_string(),
                            ));
                        }
                        Some(wechat.ilink_bot_id)
                    }
                    _ => None,
                }
            }
        };
        let public_identity = identity
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                IngestError::Configuration(format!("投递账号 {} 缺少可用身份", account.name))
            })?;
        account_snapshots.push(AccountSnapshot {
            id: account.id,
            owner_user_id: account.owner_user_id,
            provider,
            public_identity,
            enabled: account.enabled,
        });
    }

    let targets = queries::channel_targets::list_for_channel(&state.pool, channel.id).await?;
    let mut recipient_ids = HashSet::new();
    let mut target_snapshots = Vec::with_capacity(targets.len());
    for target in targets {
        let provider = match target.provider.as_str() {
            TARGET_PROVIDER_QQ => TargetProvider::Qq,
            TARGET_PROVIDER_WECHAT => TargetProvider::Wechat,
            TARGET_PROVIDER_BOTH => TargetProvider::Both,
            other => {
                return Err(IngestError::Configuration(format!(
                    "通道目标 provider 无效：{other}"
                )));
            }
        };
        let kind = match target.target_kind.as_str() {
            "recipient" => TargetKind::Recipient,
            "qq_group" => TargetKind::QqGroup,
            other => {
                return Err(IngestError::Configuration(format!(
                    "通道目标类型无效：{other}"
                )));
            }
        };
        if let Some(recipient_id) = target.recipient_id {
            recipient_ids.insert(recipient_id);
        }
        target_snapshots.push(ChannelTargetSnapshot {
            id: target.id,
            kind,
            provider,
            recipient_id: target.recipient_id,
            qq_group_id: target.qq_group_openid,
        });
    }

    let mut recipients = Vec::with_capacity(recipient_ids.len());
    for recipient_id in recipient_ids {
        let recipient = queries::recipients::find_by_id(&state.pool, recipient_id)
            .await?
            .ok_or_else(|| {
                IngestError::Configuration(format!("通道目标引用的接收人 #{recipient_id} 已删除"))
            })?;
        if recipient.owner_user_id != channel.owner_user_id {
            return Err(IngestError::Configuration(
                "通道目标的接收人不属于通道所有者".to_string(),
            ));
        }
        recipients.push(RecipientSnapshot {
            id: recipient.id,
            owner_user_id: recipient.owner_user_id,
            enabled: recipient.enabled,
        });
    }

    let mut bindings = Vec::new();
    let account_owner = account_snapshots
        .iter()
        .map(|account| (account.id, account.provider))
        .collect::<HashMap<_, _>>();
    for recipient in &recipients {
        for (account_id, provider) in &account_owner {
            if let Some(binding) = queries::recipient_bindings::find_for_recipient_account_provider(
                &state.pool,
                recipient.id,
                *account_id,
                provider.as_str(),
            )
            .await?
            {
                bindings.push(BindingSnapshot {
                    id: binding.id,
                    recipient_id: binding.recipient_id,
                    delivery_account_id: binding.delivery_account_id,
                    provider: *provider,
                    platform_identity_hash: binding.platform_user_hash,
                    enabled: true,
                });
            }
        }
    }

    let legacy_parallel = channel.mode == "parallel";
    let mode = if legacy_parallel {
        // 历史并行通道只用于入口返回迁移错误；mode 占位为 Single，不会进入规划。
        ChannelMode::Single
    } else {
        channel
            .mode
            .parse::<ChannelMode>()
            .map_err(|err| IngestError::Configuration(err.to_string()))?
    };
    let primary_provider = channel
        .primary_provider
        .as_deref()
        .map(str::parse::<Provider>)
        .transpose()
        .map_err(|err| IngestError::Configuration(err.to_string()))?;
    Ok(ChannelSnapshot {
        channel_id: channel.id,
        owner_user_id: channel.owner_user_id,
        mode,
        legacy_parallel,
        primary_provider,
        accounts: account_snapshots,
        recipients,
        targets: target_snapshots,
        bindings,
    })
}

/// 历史测试用 delivery 创建；生产入口为 `submit::submit_delivery`。
pub async fn ingest_delivery(
    state: &crate::state::AppState,
    input: IngestDelivery<'_>,
) -> Result<IngestOutcome, IngestError> {
    if let Some(provider_delivery_id) = input.provider_delivery_id {
        let provider_hash = hash_token(provider_delivery_id);
        if let Some(existing) = queries::deliveries::find_by_provider_delivery_hash(
            &state.pool,
            input.channel.id,
            &provider_hash,
        )
        .await?
        {
            return Ok(IngestOutcome::Duplicate {
                delivery_id: existing.id,
            });
        }
    }

    let secret_key = input.secret_key.or(state.config.app_secret_key.as_deref());
    let snapshot = match load_channel_snapshot(state, input.channel, secret_key).await {
        Ok(snapshot) => snapshot,
        Err(IngestError::Configuration(message)) => {
            return Err(IngestError::Configuration(message));
        }
        Err(err) => return Err(err),
    };
    let plan = match plan_delivery(&snapshot) {
        Ok(plan) => plan,
        Err(PlanError::NoTargets | PlanError::NoUsableTargets { .. }) => {
            return Err(IngestError::NoTargets);
        }
        Err(error) => return Err(IngestError::Configuration(plan_message(error))),
    };
    let logical_target_count = plan
        .legs
        .iter()
        .flat_map(|leg| leg.targets.iter().map(|target| target.logical_target_id))
        .collect::<HashSet<_>>()
        .len();
    let total_targets = logical_target_count as i32;
    if total_targets == 0 {
        return Err(IngestError::NoTargets);
    }

    let mut binding_ciphers = HashMap::new();
    for binding in &snapshot.bindings {
        if let Some(row) = queries::recipient_bindings::find_by_id(&state.pool, binding.id).await? {
            binding_ciphers.insert(binding.id, row.platform_user_id);
        }
    }
    let mut recipient_labels = HashMap::new();
    for recipient in &snapshot.recipients {
        if let Some(row) = queries::recipients::find_by_id(&state.pool, recipient.id).await? {
            recipient_labels.insert(recipient.id, row.name);
        }
    }
    let fallback_snapshot =
        build_fallback_snapshot(&snapshot, &plan, &binding_ciphers, &recipient_labels)
            .map(|value| {
                serde_json::to_value(&value).map_err(|err| {
                    IngestError::Configuration(format!("备用投递快照序列化失败：{err}"))
                })
            })
            .transpose()?;

    let mut tx = state.pool.begin().await?;
    let delivery_id = queries::deliveries::insert(
        &mut *tx,
        &queries::deliveries::NewDelivery {
            owner_user_id: input.channel.owner_user_id,
            channel_id: Some(input.channel.id),
            request_id: input.request_id,
            provider_delivery_id: input.provider_delivery_id,
            provider_delivery_hash: input.provider_delivery_id.map(hash_token).as_deref(),
            retry_of_delivery_id: None,
            mode: plan.mode.as_str(),
            primary_provider: plan.primary_provider.map(Provider::as_str),
            fallback_snapshot: fallback_snapshot.as_ref(),
            hook_type: &input.channel.hook_type,
            push_source: input.push_source,
            source_msgtype: input.source_msgtype,
            payload: Some(input.payload),
            content_text: input.content_text,
            content_msg_type: 0,
            content_markdown: None,
            content_len: input.content_text.chars().count() as i32,
            total_targets,
            created_at: input.now,
            updated_at: input.now,
        },
    )
    .await?;

    let binding_map = snapshot
        .bindings
        .iter()
        .map(|binding| (binding.id, binding))
        .collect::<HashMap<_, _>>();
    let target_map = snapshot
        .targets
        .iter()
        .map(|target| (target.id, target))
        .collect::<HashMap<_, _>>();
    // 名称只在展示层使用；领域快照不保存名称，这里按 ID 回查一次展示标签。
    let recipient_names = snapshot
        .recipients
        .iter()
        .map(|recipient| (recipient.id, recipient.id))
        .collect::<HashMap<_, _>>();
    for leg in plan.legs {
        let leg_role = leg.role.as_str();
        let leg_id = queries::delivery_legs::insert(
            &mut *tx,
            &queries::delivery_legs::NewDeliveryLeg {
                delivery_id,
                owner_user_id: input.channel.owner_user_id,
                provider: leg.provider.as_str(),
                delivery_account_id: Some(leg.delivery_account_id),
                leg_role,
                target_count: leg.targets.len() as i32,
                status: "pending",
                created_at: input.now,
            },
        )
        .await?;
        for planned in leg.targets {
            let target = target_map.get(&planned.logical_target_id);
            let binding = planned
                .binding_id
                .and_then(|binding_id| binding_map.get(&binding_id).copied());
            let (platform_target, target_hash, target_label) = match planned.kind {
                TargetKind::Recipient => {
                    let (cipher, hash, label) = match binding {
                        Some(binding) => {
                            let cipher =
                                queries::recipient_bindings::find_by_id(&mut *tx, binding.id)
                                    .await?
                                    .map(|row| row.platform_user_id)
                                    .unwrap_or_default();
                            let label = planned
                                .recipient_id
                                .and_then(|id| recipient_names.get(&id).copied())
                                .map_or_else(|| "接收人".to_string(), |id| format!("接收人 #{id}"));
                            (Some(cipher), binding.platform_identity_hash.clone(), label)
                        }
                        None => (
                            None,
                            hash_token(&format!(
                                "missing:{}:{}",
                                planned.logical_target_id,
                                planned.recipient_id.unwrap_or_default()
                            )),
                            planned
                                .recipient_id
                                .map_or_else(|| "接收人".to_string(), |id| format!("接收人 #{id}")),
                        ),
                    };
                    (cipher, hash, label)
                }
                TargetKind::QqGroup => {
                    let group = planned.qq_group_id.as_deref().ok_or_else(|| {
                        IngestError::Configuration("QQ 群目标缺少 openid".to_string())
                    })?;
                    (
                        Some(encrypt_secret(group, secret_key)),
                        hash_token(group),
                        "QQ 群".to_string(),
                    )
                }
            };
            let _ = target;
            queries::delivery_leg_targets::insert(
                &mut *tx,
                &queries::delivery_leg_targets::NewDeliveryLegTarget {
                    delivery_id,
                    delivery_leg_id: leg_id,
                    channel_target_id: Some(planned.logical_target_id),
                    recipient_id: planned.recipient_id,
                    recipient_binding_id: planned.binding_id,
                    target_kind: planned.kind.as_str(),
                    platform_target: platform_target.as_deref(),
                    target_hash: &target_hash,
                    target_label: &target_label,
                    created_at: input.now,
                },
            )
            .await?;
        }
    }
    tx.commit().await?;
    Ok(IngestOutcome::Created { delivery_id })
}

fn plan_message(error: PlanError) -> String {
    format!("通道配置不可用于投递：{error}")
}
