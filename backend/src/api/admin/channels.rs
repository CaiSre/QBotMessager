//! 通道管理端点与 Webhook 凭据视图。
//!
//! 通道配置校验与目标事务写入委托给 `services::delivery::channel_admin`；
//! 这里只处理请求解析、owner 上下文、响应映射与审计。

use actix_web::{HttpRequest, HttpResponse, web};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{MySql, QueryBuilder};

use crate::api::AuthUser;
use crate::crypto::{hash_token, random_token};
use crate::db::models::{ACCOUNT_PROVIDER_WECHAT_ILINK, Channel, ChannelTarget, User};
use crate::db::queries;
use crate::db::queries::channels::NewChannel;
use crate::error::AppError;
use crate::plugins;
use crate::services::delivery::{
    ChannelDestinationIn, ChannelTargetIn, Provider, insert_channel_configuration,
    validate_channel_configuration_input,
};
use crate::services::users;
use crate::state::AppState;

use super::{WEBHOOK_TOKEN_PLACEHOLDER, audit_best_effort, default_true, webhook_base};

/// 新建通道。
#[derive(Debug, Deserialize)]
pub(super) struct ChannelIn {
    hook_type: String,
    #[serde(default)]
    push_source: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    auth_mode: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    primary_provider: Option<String>,
    #[serde(default)]
    wechat_pending_ttl_seconds: Option<i32>,
    #[serde(default)]
    destinations: Option<Vec<ChannelDestinationIn>>,
    #[serde(default)]
    targets: Option<Vec<ChannelTargetIn>>,
}

/// 修改通道。
#[derive(Debug, Deserialize)]
pub(super) struct ChannelPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    primary_provider: Option<String>,
    #[serde(default)]
    wechat_pending_ttl_seconds: Option<i32>,
    #[serde(default)]
    destinations: Option<Vec<ChannelDestinationIn>>,
    #[serde(default)]
    targets: Option<Vec<ChannelTargetIn>>,
}

/// 读取通道并校验其所有者归属。
async fn owned_channel(
    state: &AppState,
    actor: &User,
    channel_id: i64,
) -> Result<Channel, AppError> {
    let Some(channel) = queries::channels::find_by_id(&state.pool, channel_id).await? else {
        return Err(AppError::not_found("通道不存在"));
    };
    if channel.owner_user_id != actor.id && !users::is_admin_or_owner(actor) {
        return Err(AppError::not_found("通道不存在"));
    }
    Ok(channel)
}

fn channel_target_input(target: ChannelTarget) -> ChannelTargetIn {
    ChannelTargetIn {
        provider: target.provider,
        target_kind: target.target_kind,
        recipient_id: target.recipient_id,
        group_openid: target.qq_group_openid.clone(),
        qq_group_openid: target.qq_group_openid,
    }
}

fn display_channel_provider(provider: &str) -> &str {
    if provider == ACCOUNT_PROVIDER_WECHAT_ILINK {
        "wechat"
    } else {
        provider
    }
}

/// JSON 值是否视为配置了密钥（用于 `has_secret`）。
fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// 通道 `extra.secret_cipher` 是否存在。
fn channel_has_secret(channel: &Channel) -> bool {
    channel
        .extra
        .as_ref()
        .and_then(|extra| extra.get("secret_cipher"))
        .is_some_and(json_truthy)
}

/// 通道认证模式；无显式字段时自定义插件按签名模式处理，其余按是否保存签名密钥推断。
fn channel_auth_mode(channel: &Channel) -> &'static str {
    if channel.hook_type.starts_with(plugins::custom::ID_PREFIX) {
        return plugins::custom::effective_auth_mode(channel).as_str();
    }
    if let Some(mode) = plugins::custom::auth_mode(channel) {
        return mode.as_str();
    }
    if channel_has_secret(channel) {
        "signature"
    } else {
        "token"
    }
}

// ------------------------------------------------------------------------- 通道

/// 通道列表项；字段与 `web/lib/types.ts` 的 `Channel` 对齐。
#[derive(Debug, Serialize)]
struct ChannelView {
    id: i64,
    owner_user_id: i64,
    owner_email: String,
    owner_name: String,
    hook_type: String,
    push_source: String,
    webhook_url: String,
    has_secret: bool,
    auth_mode: String,
    plugin_available: bool,
    enabled: bool,
    mode: String,
    migration_required: bool,
    primary_provider: Option<String>,
    wechat_pending_ttl_seconds: i32,
    destinations: Vec<ChannelDestinationView>,
    targets: Vec<ChannelTargetView>,
}

/// 通道 destination 展示项。
#[derive(Debug, Serialize)]
struct ChannelDestinationView {
    provider: String,
    delivery_account_id: i64,
    delivery_account_name: Option<String>,
}

/// 通道目标展示项。
#[derive(Debug, Serialize)]
struct ChannelTargetView {
    id: i64,
    provider: String,
    target_kind: String,
    recipient_id: Option<i64>,
    recipient_name: Option<String>,
    group_openid: Option<String>,
    qq_group_openid: Option<String>,
    enabled: bool,
}

/// 创建/轮换通道时一次性返回的凭据。
#[derive(Debug, Serialize)]
struct ChannelSecretResponse {
    id: i64,
    webhook_token: String,
    webhook_url: String,
    auth_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
}

/// `GET /api/channels`
pub(super) async fn list_channels(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    let owner = if users::is_admin_or_owner(&actor) {
        None
    } else {
        Some(actor.id)
    };
    let rows = queries::channels::list_with_owner(&state.pool, owner).await?;
    let mut items = Vec::with_capacity(rows.len());
    for (channel, owner_email, owner_name) in rows {
        let plugin_available = plugins::registry().get(&channel.hook_type).is_some();
        let webhook_url = match plugins::registry().get(&channel.hook_type) {
            Some(plugin) => plugin.webhook_url(&base, WEBHOOK_TOKEN_PLACEHOLDER),
            None => format!("{base}/webhook/{}", channel.hook_type),
        };
        let has_secret = channel_has_secret(&channel);
        let auth_mode = channel_auth_mode(&channel).to_string();
        let mut destinations = Vec::new();
        for destination in
            queries::channel_destinations::list_for_channel(&state.pool, channel.id).await?
        {
            let account_name = queries::delivery_accounts::find_by_id(
                &state.pool,
                destination.delivery_account_id,
            )
            .await?
            .map(|account| account.name);
            destinations.push(ChannelDestinationView {
                provider: destination.provider,
                delivery_account_id: destination.delivery_account_id,
                delivery_account_name: account_name,
            });
        }
        let mut targets = Vec::new();
        for target in queries::channel_targets::list_for_channel(&state.pool, channel.id).await? {
            let recipient_name = match target.recipient_id {
                Some(id) => queries::recipients::find_by_id(&state.pool, id)
                    .await?
                    .map(|recipient| recipient.name),
                None => None,
            };
            targets.push(ChannelTargetView {
                id: target.id,
                provider: target.provider,
                target_kind: target.target_kind,
                recipient_id: target.recipient_id,
                recipient_name,
                group_openid: target.qq_group_openid.clone(),
                qq_group_openid: target.qq_group_openid,
                enabled: true,
            });
        }
        items.push(ChannelView {
            id: channel.id,
            owner_user_id: channel.owner_user_id,
            owner_email,
            owner_name,
            hook_type: channel.hook_type,
            push_source: channel.push_source,
            // 令牌只存哈希，明文无法再取回；路径凭据地址用占位符表示。
            webhook_url,
            has_secret,
            auth_mode,
            plugin_available,
            enabled: channel.enabled,
            migration_required: channel.mode == "parallel",
            mode: channel.mode,
            primary_provider: channel
                .primary_provider
                .map(|provider| display_channel_provider(&provider).to_string()),
            wechat_pending_ttl_seconds: channel.wechat_pending_ttl_seconds,
            destinations,
            targets,
        });
    }
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/channels`
pub(super) async fn create_channel(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<ChannelIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();
    let Some(plugin) = plugins::registry().get(&data.hook_type) else {
        return Err(AppError::bad_request("钩子类型不受支持"));
    };
    if !queries::plugins::is_enabled(&state.pool, &plugin.meta().id).await? {
        return Err(AppError::bad_request("插件未启用"));
    }
    let push_source = data.push_source.trim();
    if push_source.chars().count() > 64 {
        return Err(AppError::bad_request("推送来源最长为 64 个字符"));
    }
    let destinations = data
        .destinations
        .as_deref()
        .ok_or_else(|| AppError::validation("通道必须配置投递账号"))?;
    let targets = data
        .targets
        .as_deref()
        .ok_or_else(|| AppError::validation("通道必须配置投递目标"))?;
    let validated = validate_channel_configuration_input(
        &state,
        actor.id,
        destinations,
        targets,
        data.mode.as_deref().unwrap_or("single"),
        data.primary_provider.as_deref(),
        data.wechat_pending_ttl_seconds.unwrap_or(3600),
    )
    .await?;
    let mode = validated.mode.as_str().to_string();
    let primary_provider = validated
        .primary_provider
        .map(Provider::as_str)
        .map(str::to_string);
    let wechat_pending_ttl_seconds = validated.wechat_pending_ttl_seconds;

    // 缺省认证方式：非空 secret 视为签名意图；否则支持 token-only 的插件默认 token。
    let has_secret = data
        .secret
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let requested_auth_mode = match data.auth_mode.as_deref() {
        Some(value) => plugins::ChannelAuthMode::parse(value)
            .ok_or_else(|| AppError::validation("认证方式仅支持 signature 或 token"))?,
        None if has_secret => plugins::ChannelAuthMode::Signature,
        None if plugin.supports_token_only() => plugins::ChannelAuthMode::Token,
        None => plugins::ChannelAuthMode::Signature,
    };
    let prepared = plugin.prepare_channel_with_mode(
        data.secret.as_deref(),
        state.config.app_secret_key.as_deref(),
        requested_auth_mode,
    )?;
    let extra = prepared.extra;
    let secret_plain = prepared.secret_plain;
    let auth_mode = extra
        .as_ref()
        .and_then(|value| value.get("auth_mode"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if secret_plain.is_some() {
                plugins::ChannelAuthMode::Signature.as_str()
            } else {
                plugins::ChannelAuthMode::Token.as_str()
            }
            .to_string()
        });

    let token = random_token(24);
    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    let channel_id = queries::channels::insert(
        &mut *tx,
        &NewChannel {
            owner_user_id: actor.id,
            hook_type: &data.hook_type,
            push_source,
            // 库里只留哈希，明文仅在本次响应里交付一次。
            webhook_token_hash: &hash_token(&token),
            enabled: data.enabled,
            extra: extra.as_ref(),
            mode: &mode,
            primary_provider: primary_provider.as_deref(),
            wechat_pending_ttl_seconds,
            created_at: now,
        },
    )
    .await?;
    insert_channel_configuration(&mut tx, channel_id, &validated, now).await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "channel.create",
        "channel",
        Some(channel_id.to_string()),
        Some(json!({"hook_type": data.hook_type, "push_source": push_source})),
        ip.as_deref(),
    )
    .await;

    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    Ok(HttpResponse::Created().json(ChannelSecretResponse {
        id: channel_id,
        webhook_url: plugin.webhook_url(&base, &token),
        webhook_token: token,
        auth_mode,
        secret: secret_plain,
    }))
}

/// `PATCH /api/channels/{channel_id}`
pub(super) async fn patch_channel(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<ChannelPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let channel = owned_channel(&state, &actor, path.into_inner()).await?;
    let data = body.into_inner();

    let enabled = data.enabled;
    let config_touched = data.mode.is_some()
        || data.primary_provider.is_some()
        || data.wechat_pending_ttl_seconds.is_some()
        || data.destinations.is_some()
        || data.targets.is_some();
    let mut validated = None;
    let mut mode = channel.mode.clone();
    let mut primary_provider = channel.primary_provider.clone();
    let mut pending_ttl = channel.wechat_pending_ttl_seconds;
    if config_touched {
        mode = data.mode.clone().unwrap_or_else(|| channel.mode.clone());
        primary_provider = if mode == "failover" {
            data.primary_provider
                .clone()
                .or_else(|| {
                    (data.mode.is_none())
                        .then(|| channel.primary_provider.clone())
                        .flatten()
                })
                .or_else(|| Some("qq".to_string()))
        } else {
            data.primary_provider.clone()
        };
        pending_ttl = data
            .wechat_pending_ttl_seconds
            .unwrap_or(channel.wechat_pending_ttl_seconds);
        let destinations = match data.destinations.clone() {
            Some(destinations) => destinations,
            None => queries::channel_destinations::list_for_channel(&state.pool, channel.id)
                .await?
                .into_iter()
                .map(|destination| ChannelDestinationIn {
                    provider: destination.provider,
                    delivery_account_id: destination.delivery_account_id,
                })
                .collect(),
        };
        let targets = match data.targets.clone() {
            Some(targets) => targets,
            None => queries::channel_targets::list_for_channel(&state.pool, channel.id)
                .await?
                .into_iter()
                .map(channel_target_input)
                .collect(),
        };
        validated = Some(
            validate_channel_configuration_input(
                &state,
                channel.owner_user_id,
                &destinations,
                &targets,
                &mode,
                primary_provider.as_deref(),
                pending_ttl,
            )
            .await?,
        );
        let checked = validated.as_ref().expect("刚写入的配置");
        mode = checked.mode.as_str().to_string();
        primary_provider = checked
            .primary_provider
            .map(Provider::as_str)
            .map(str::to_string);
        pending_ttl = checked.wechat_pending_ttl_seconds;
    }

    let ip = state.client_ip(&req);
    let mut tx = state.pool.begin().await?;
    let mut fields: Vec<&'static str> = Vec::new();
    if enabled.is_some() || config_touched {
        let mut update = QueryBuilder::<MySql>::new("UPDATE channels SET ");
        let mut separator = "";
        if let Some(value) = enabled {
            update.push(separator).push("enabled = ").push_bind(value);
            separator = ", ";
            fields.push("enabled");
        }
        if config_touched {
            update
                .push(separator)
                .push("mode = ")
                .push_bind(&mode)
                .push(", primary_provider = ")
                .push_bind(&primary_provider)
                .push(", wechat_pending_ttl_seconds = ")
                .push_bind(pending_ttl);
            fields.extend(["mode", "primary_provider", "wechat_pending_ttl_seconds"]);
            fields.push("destinations");
            fields.push("targets");
        }
        update.push(" WHERE id = ").push_bind(channel.id);
        update.build().execute(&mut *tx).await?;
    }
    if let Some(validated) = validated.as_ref() {
        queries::channel_destinations::delete_for_channel(&mut *tx, channel.id).await?;
        queries::channel_targets::delete_for_channel(&mut *tx, channel.id).await?;
        insert_channel_configuration(&mut tx, channel.id, validated, Utc::now().naive_utc())
            .await?;
    }
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "channel.update",
        "channel",
        Some(channel.id.to_string()),
        Some(json!({"fields": fields})),
        ip.as_deref(),
    )
    .await;

    Ok(HttpResponse::Ok().json(json!({
        "id": channel.id,
        "enabled": enabled.unwrap_or(channel.enabled),
    })))
}

/// `POST /api/channels/{channel_id}/rotate`
pub(super) async fn rotate_channel(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let channel = owned_channel(&state, &actor, path.into_inner()).await?;
    let Some(plugin) = plugins::registry().get(&channel.hook_type) else {
        return Err(AppError::bad_request("插件不可用，无法轮换凭据"));
    };
    let prepared = plugin.rotate_channel(&channel, state.config.app_secret_key.as_deref())?;
    let token = random_token(24);
    let extra = prepared.extra;
    let secret_plain = prepared.secret_plain;
    let auth_mode = if secret_plain.is_some() {
        plugins::ChannelAuthMode::Signature.as_str()
    } else {
        channel_auth_mode(&channel)
    }
    .to_string();

    let ip = state.client_ip(&req);
    let mut tx = state.pool.begin().await?;
    sqlx::query("UPDATE channels SET webhook_token_hash = ?, extra = ? WHERE id = ?")
        .bind(hash_token(&token))
        .bind(extra.as_ref())
        .bind(channel.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "channel.rotate_token",
        "channel",
        Some(channel.id.to_string()),
        None,
        ip.as_deref(),
    )
    .await;

    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    Ok(HttpResponse::Ok().json(ChannelSecretResponse {
        id: channel.id,
        webhook_url: plugin.webhook_url(&base, &token),
        webhook_token: token,
        auth_mode,
        secret: secret_plain,
    }))
}

/// `DELETE /api/channels/{channel_id}`
pub(super) async fn delete_channel(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let channel = owned_channel(&state, &actor, path.into_inner()).await?;
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    queries::channels::delete(&mut *tx, channel.id).await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "channel.delete",
        "channel",
        Some(channel.id.to_string()),
        None,
        ip.as_deref(),
    )
    .await;

    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// 断言序列化后的顶层字段集合，防止重命名漂移与前端契约脱节。
    fn assert_fields(value: &Value, expected: &[&str]) {
        let object = value.as_object().expect("响应必须是 JSON 对象");
        let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
        let mut expected: Vec<&str> = expected.to_vec();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn channel_views_match_frontend_contract() {
        let channel = ChannelView {
            id: 1,
            owner_user_id: 2,
            owner_email: "owner@example.com".to_string(),
            owner_name: "owner".to_string(),
            hook_type: "feishu".to_string(),
            push_source: "监控".to_string(),
            webhook_url: "/webhook/feishu".to_string(),
            has_secret: false,
            auth_mode: "token".to_string(),
            plugin_available: true,
            enabled: true,
            mode: "single".to_string(),
            migration_required: false,
            primary_provider: None,
            wechat_pending_ttl_seconds: 3600,
            destinations: Vec::new(),
            targets: Vec::new(),
        };
        assert_fields(
            &serde_json::to_value(&channel).unwrap(),
            &[
                "id",
                "owner_user_id",
                "owner_email",
                "owner_name",
                "hook_type",
                "push_source",
                "webhook_url",
                "has_secret",
                "auth_mode",
                "plugin_available",
                "enabled",
                "mode",
                "migration_required",
                "primary_provider",
                "wechat_pending_ttl_seconds",
                "destinations",
                "targets",
            ],
        );

        let secret = ChannelSecretResponse {
            id: 1,
            webhook_token: "token".to_string(),
            webhook_url: "/webhook/feishu".to_string(),
            auth_mode: "signature".to_string(),
            secret: Some("secret".to_string()),
        };
        assert_fields(
            &serde_json::to_value(&secret).unwrap(),
            &["id", "webhook_token", "webhook_url", "auth_mode", "secret"],
        );
    }
}
