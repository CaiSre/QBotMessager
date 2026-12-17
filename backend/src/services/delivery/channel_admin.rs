//! 通道配置校验与事务写入。
//!
//! 把通道 destination / target 的 owner、启用状态、provider 身份与投递规划
//! 校验收敛为深 module；HTTP handler 只负责请求映射与响应组装，校验失败仍
//! 映射为 `AppError::validation` 的中文文案。

use std::collections::HashMap;

use chrono::NaiveDateTime;
use serde::Deserialize;
use sqlx::MySql;

use crate::db::models::{ACCOUNT_PROVIDER_QQ, ACCOUNT_PROVIDER_WECHAT_ILINK};
use crate::db::queries;
use crate::error::AppError;
use crate::services::delivery::domain::{
    AccountSnapshot, BindingSnapshot, ChannelMode, ChannelSnapshot, ChannelTargetSnapshot,
    PlanError, Provider, RecipientSnapshot, TargetKind, TargetProvider,
    validate_channel_configuration,
};
use crate::state::AppState;

/// 默认目标数量上限。
const MAX_DEFAULT_TARGETS: usize = 50;

/// 通道使用的投递账号（请求输入）。
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ChannelDestinationIn {
    pub(crate) provider: String,
    pub(crate) delivery_account_id: i64,
}

/// 通道目标（请求输入）。
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ChannelTargetIn {
    pub(crate) provider: String,
    pub(crate) target_kind: String,
    #[serde(default)]
    pub(crate) recipient_id: Option<i64>,
    #[serde(default)]
    pub(crate) group_openid: Option<String>,
    #[serde(default)]
    pub(crate) qq_group_openid: Option<String>,
}

/// 已校验的通道投递配置；持久化只使用这里解析后的值。
pub(crate) struct ValidatedChannelConfiguration {
    pub(crate) mode: ChannelMode,
    pub(crate) primary_provider: Option<Provider>,
    pub(crate) wechat_pending_ttl_seconds: i32,
    destinations: Vec<(String, i64)>,
    targets: Vec<ValidatedChannelTarget>,
}

pub(crate) struct ValidatedChannelTarget {
    provider: String,
    target_kind: String,
    recipient_id: Option<i64>,
    qq_group_openid: Option<String>,
}

pub(crate) async fn validate_channel_configuration_input(
    state: &AppState,
    owner_user_id: i64,
    destinations: &[ChannelDestinationIn],
    targets: &[ChannelTargetIn],
    mode_raw: &str,
    primary_raw: Option<&str>,
    wechat_pending_ttl_seconds: i32,
) -> Result<ValidatedChannelConfiguration, AppError> {
    const MAX_PENDING_TTL: i32 = 30 * 24 * 60 * 60;
    if !(0..=MAX_PENDING_TTL).contains(&wechat_pending_ttl_seconds) {
        return Err(AppError::validation(format!(
            "微信待补发窗口需在 0 到 {MAX_PENDING_TTL} 秒之间"
        )));
    }
    if mode_raw.trim() == "parallel" {
        return Err(AppError::validation(
            "并行模式已移除，请将通道显式迁移为 single 或 failover",
        ));
    }
    let mode = mode_raw
        .parse::<ChannelMode>()
        .map_err(AppError::validation)?;
    let expected_destinations = match mode {
        ChannelMode::Single => 1,
        ChannelMode::Failover => 2,
    };
    if destinations.len() != expected_destinations {
        return Err(AppError::validation(format!(
            "{mode} 模式需要 {expected_destinations} 个投递账号"
        )));
    }
    if targets.is_empty() {
        return Err(AppError::validation("通道至少需要一个投递目标"));
    }
    if targets.len() > MAX_DEFAULT_TARGETS {
        return Err(AppError::validation(format!(
            "单条通道最多配置 {MAX_DEFAULT_TARGETS} 个目标"
        )));
    }

    let primary_provider = match mode {
        ChannelMode::Failover => Some(match primary_raw.unwrap_or(ACCOUNT_PROVIDER_QQ) {
            "qq" => Provider::Qq,
            "wechat" | ACCOUNT_PROVIDER_WECHAT_ILINK => Provider::WechatIlink,
            other => {
                return Err(AppError::validation(format!(
                    "主 provider 仅支持 qq 或 wechat：{other}"
                )));
            }
        }),
        _ => None,
    };
    let mut accounts = Vec::with_capacity(destinations.len());
    let mut account_ids = HashMap::new();
    let mut resolved_destinations = Vec::with_capacity(destinations.len());
    for destination in destinations {
        let provider = destination
            .provider
            .parse::<Provider>()
            .map_err(AppError::validation)?;
        if account_ids.contains_key(&provider) {
            return Err(AppError::validation("同一 provider 只能配置一个投递账号"));
        }
        let Some(account) =
            queries::delivery_accounts::find_by_id(&state.pool, destination.delivery_account_id)
                .await?
        else {
            return Err(AppError::not_found("投递账号不存在"));
        };
        if account.owner_user_id != owner_user_id {
            return Err(AppError::not_found("投递账号不属于通道所有者"));
        }
        if !account.enabled {
            return Err(AppError::validation(format!(
                "投递账号 {} 已停用",
                account.name
            )));
        }
        if account.provider != provider.as_str() {
            return Err(AppError::validation("投递账号类型与 destination 不一致"));
        }
        let public_identity = match provider {
            Provider::Qq => {
                queries::qq_accounts::find_by_delivery_account_id(&state.pool, account.id)
                    .await?
                    .map(|qq| qq.qq_appid)
            }
            Provider::WechatIlink => {
                match queries::wechat_ilink_accounts::find_by_delivery_account_id(
                    &state.pool,
                    account.id,
                )
                .await?
                {
                    Some(wechat) if wechat.login_state == "active" => Some(wechat.ilink_bot_id),
                    Some(_) => {
                        return Err(AppError::validation(format!(
                            "微信账号 {} 尚未完成扫码登录",
                            account.name
                        )));
                    }
                    None => {
                        return Err(AppError::validation(format!(
                            "微信账号 {} 尚未完成扫码登录",
                            account.name
                        )));
                    }
                }
            }
        }
        .filter(|identity| !identity.trim().is_empty())
        .ok_or_else(|| {
            AppError::validation(format!("投递账号 {} 缺少 provider 身份", account.name))
        })?;
        account_ids.insert(provider, account.id);
        resolved_destinations.push((provider.as_str().to_string(), account.id));
        accounts.push(AccountSnapshot {
            id: account.id,
            owner_user_id: account.owner_user_id,
            provider,
            public_identity,
            enabled: account.enabled,
        });
    }

    let mut recipient_map: HashMap<i64, RecipientSnapshot> = HashMap::new();
    let mut target_snapshots = Vec::with_capacity(targets.len());
    let mut resolved_targets = Vec::with_capacity(targets.len());
    for (index, target) in targets.iter().enumerate() {
        let provider = target
            .provider
            .parse::<TargetProvider>()
            .map_err(AppError::validation)?;
        let kind = match target.target_kind.as_str() {
            "recipient" => TargetKind::Recipient,
            "qq_group" => TargetKind::QqGroup,
            _ => return Err(AppError::validation("目标类型仅支持 recipient 或 qq_group")),
        };
        let (recipient_id, group_openid) = match kind {
            TargetKind::Recipient => {
                let recipient_id = target
                    .recipient_id
                    .ok_or_else(|| AppError::validation("接收人目标缺少 recipient_id"))?;
                let Some(recipient) =
                    queries::recipients::find_by_id(&state.pool, recipient_id).await?
                else {
                    return Err(AppError::not_found("接收人不存在"));
                };
                if recipient.owner_user_id != owner_user_id {
                    return Err(AppError::not_found("接收人不属于通道所有者"));
                }
                if !recipient.enabled {
                    return Err(AppError::validation(format!(
                        "接收人 {} 已停用",
                        recipient.name
                    )));
                }
                recipient_map
                    .entry(recipient.id)
                    .or_insert(RecipientSnapshot {
                        id: recipient.id,
                        owner_user_id: recipient.owner_user_id,
                        enabled: recipient.enabled,
                    });
                (Some(recipient.id), None)
            }
            TargetKind::QqGroup => {
                let group = target
                    .group_openid
                    .as_deref()
                    .or(target.qq_group_openid.as_deref())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| AppError::validation("QQ 群目标缺少 group_openid"))?;
                if !crate::services::qq::is_valid_target(group) {
                    return Err(AppError::validation(
                        "QQ 群 group_openid 只能包含字母、数字、下划线与连字符，且不超过 128 字符",
                    ));
                }
                (None, Some(group.to_string()))
            }
        };
        target_snapshots.push(ChannelTargetSnapshot {
            // 保存前的临时 ID 只用于领域校验；真正主键由插入后生成。
            id: index as i64 + 1,
            kind,
            provider,
            recipient_id,
            qq_group_id: group_openid.clone(),
        });
        resolved_targets.push(ValidatedChannelTarget {
            provider: provider.as_str().to_string(),
            target_kind: kind.as_str().to_string(),
            recipient_id,
            qq_group_openid: group_openid,
        });
    }

    let mut bindings = Vec::new();
    for recipient in recipient_map.values() {
        for account in &accounts {
            if let Some(binding) = queries::recipient_bindings::find_for_recipient_account_provider(
                &state.pool,
                recipient.id,
                account.id,
                account.provider.as_str(),
            )
            .await?
            {
                bindings.push(BindingSnapshot {
                    id: binding.id,
                    recipient_id: binding.recipient_id,
                    delivery_account_id: binding.delivery_account_id,
                    provider: account.provider,
                    platform_identity_hash: binding.platform_user_hash,
                    enabled: true,
                });
            }
        }
    }

    let snapshot = ChannelSnapshot {
        channel_id: 0,
        owner_user_id,
        mode,
        legacy_parallel: false,
        primary_provider,
        accounts,
        recipients: recipient_map.into_values().collect(),
        targets: target_snapshots,
        bindings,
    };
    validate_channel_configuration(&snapshot).map_err(plan_error)?;
    Ok(ValidatedChannelConfiguration {
        mode,
        primary_provider,
        wechat_pending_ttl_seconds,
        destinations: resolved_destinations,
        targets: resolved_targets,
    })
}

pub(crate) async fn insert_channel_configuration(
    tx: &mut sqlx::Transaction<'_, MySql>,
    channel_id: i64,
    configuration: &ValidatedChannelConfiguration,
    now: NaiveDateTime,
) -> Result<(), AppError> {
    for (provider, account_id) in &configuration.destinations {
        queries::channel_destinations::insert(
            &mut **tx,
            &queries::channel_destinations::NewChannelDestination {
                channel_id,
                provider,
                delivery_account_id: *account_id,
                created_at: now,
                updated_at: now,
            },
        )
        .await?;
    }
    for target in &configuration.targets {
        queries::channel_targets::insert(
            &mut **tx,
            &queries::channel_targets::NewChannelTarget {
                channel_id,
                provider: &target.provider,
                target_kind: &target.target_kind,
                recipient_id: target.recipient_id,
                qq_group_openid: target.qq_group_openid.as_deref(),
                created_at: now,
            },
        )
        .await?;
    }
    Ok(())
}

fn plan_error(error: PlanError) -> AppError {
    AppError::validation(format!("通道配置无效：{error}"))
}
