//! 控制台端点。
//!
//! 仅需登录、按 owner 隔离的用户级资源：
//! - `GET/POST   /api/bot-profiles`；`PATCH/DELETE /api/bot-profiles/{id}`
//! - `GET/POST   /api/channels`；`PATCH/DELETE /api/channels/{id}`；
//!   `POST /api/channels/{id}/rotate`
//! - `GET  /api/logs?page=&page_size=&hook_type=&status=&keyword=`；
//!   `GET /api/logs/{log_id}`
//! - `GET  /api/stats`
//!
//! 超级管理员资源（`/api/admin`）：
//! - `GET  /api/admin/audit?page=&page_size=&action=&actor_user_id=&keyword=&since=&until=`
//! - `GET  /api/admin/users`；`PATCH /api/admin/users/{id}`
//! - `GET/POST   /api/admin/invites`；`DELETE /api/admin/invites/{id}`
//! - `GET/POST   /api/admin/oauth-providers`；
//!   `PATCH/DELETE /api/admin/oauth-providers/{id}`
//! - `GET  /api/plugins`（登录即可查看元数据，供创建通道使用）；
//!   `GET/PATCH /api/admin/plugins/{plugin_id}`
//! - `GET/POST   /api/admin/custom-plugins`；
//!   `PATCH/DELETE /api/admin/custom-plugins/{slug}`
//! - `GET/PATCH  /api/admin/settings`
//!
//! 鉴权在路由层完成：用户级作用域挂 [`require_user_mw`]，超管资源挂
//! [`require_super_admin_step_up_mw`]；处理器从 [`AuthUser`] 读取已认证用户。

use std::collections::HashMap;

use actix_web::middleware::from_fn;
use actix_web::web;
use actix_web::{HttpRequest, HttpResponse};
use chrono::{Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{MySql, QueryBuilder};

use super::{AuthUser, require_super_admin_step_up_mw, require_user_mw};

use crate::crypto::{encrypt_secret, hash_token, mask_stored_secret, random_token};
use crate::db::models::{
    ACCOUNT_PROVIDER_QQ, ACCOUNT_PROVIDER_WECHAT_ILINK, BotProfile, Channel, ChannelTarget,
    CustomPluginRow, PluginRow, PushLog, User,
};
use crate::db::queries;
use crate::db::queries::bots::NewBotProfile;
use crate::db::queries::channels::NewChannel;
use crate::db::queries::invites::NewInviteCode;
use crate::error::AppError;
use crate::plugins::{self, HookPlugin};
use crate::services::audit::{self, AuditEntry};
use crate::services::delivery::{
    AccountSnapshot, BindingSnapshot, ChannelMode, ChannelSnapshot, ChannelTargetSnapshot,
    PlanError, Provider, RecipientSnapshot, TargetKind, TargetProvider,
    validate_channel_configuration,
};
use crate::services::qq;
use crate::services::qq_bind;
use crate::services::runtime_settings::{
    self, RuntimeSettings, SettingKind, SettingSource, SettingValue,
};
use crate::services::users::{self, AdminUserPatch};
use crate::state::AppState;

/// 默认目标数量上限。
const MAX_DEFAULT_TARGETS: usize = 50;
/// 机器人名称 / AppID 上限。
const BOT_TEXT_MAX: usize = 128;
/// AppSecret 上限。
const BOT_SECRET_MAX: usize = 512;
/// 用户名上限。
const USER_NAME_MAX: usize = 128;

/// GitHub OAuth 预设值。
const GITHUB_PRESET_AUTHORIZATION_URL: &str = "https://github.com/login/oauth/authorize";
const GITHUB_PRESET_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_PRESET_USERINFO_URL: &str = "https://api.github.com/user";
const GITHUB_PRESET_SCOPES: &str = "read:user user:email";
const GITHUB_PRESET_EMAIL_FIELD: &str = "email";
const GITHUB_PRESET_ID_FIELD: &str = "id";
const GITHUB_PRESET_NAME_FIELD: &str = "login";

/// 注册控制台路由。
pub fn configure(cfg: &mut web::ServiceConfig) {
    // 用户级资源：仅要求登录，按 owner 在处理器内隔离。
    cfg.service(
        web::scope("/api/bot-profiles")
            .app_data(json_config())
            .wrap(from_fn(require_user_mw))
            .service(
                web::resource("")
                    .route(web::get().to(list_bots))
                    .route(web::post().to(create_bot)),
            )
            .service(
                web::resource("/{bot_id}")
                    .route(web::patch().to(patch_bot))
                    .route(web::delete().to(delete_bot)),
            )
            .service(web::resource("/{bot_id}/bind-codes").route(web::post().to(create_bind_code)))
            .service(
                web::resource("/{bot_id}/bind-codes/{code}").route(web::get().to(get_bind_code)),
            ),
    )
    .service(
        web::scope("/api/channels")
            .app_data(json_config())
            .wrap(from_fn(require_user_mw))
            .service(
                web::resource("")
                    .route(web::get().to(list_channels))
                    .route(web::post().to(create_channel)),
            )
            .service(
                web::resource("/{channel_id}")
                    .route(web::patch().to(patch_channel))
                    .route(web::delete().to(delete_channel)),
            )
            .route("/{channel_id}/rotate", web::post().to(rotate_channel)),
    )
    .service(
        web::scope("/api/logs")
            .wrap(from_fn(require_user_mw))
            .route("", web::get().to(list_logs))
            .route("/{log_id}", web::get().to(get_log)),
    )
    .service(
        web::scope("/api/stats")
            .wrap(from_fn(require_user_mw))
            .route("", web::get().to(get_stats)),
    )
    // 插件元数据登录用户即可读取（新增通道时选择插件）；管理写操作在下方
    // /api/admin 下单独要求超管。
    .service(
        web::scope("/api/plugins")
            .wrap(from_fn(require_user_mw))
            .route("", web::get().to(list_plugins)),
    );

    // 超级管理员资源：读取仅要求角色；写操作统一要求 step-up。
    cfg.service(
        web::scope("/api/admin")
            .app_data(json_config())
            .wrap(from_fn(require_super_admin_step_up_mw))
            .service(web::resource("/plugins").route(web::get().to(list_plugins)))
            .service(web::resource("/plugins/{plugin_id}").route(web::patch().to(patch_plugin)))
            .service(
                web::resource("/custom-plugins")
                    .route(web::get().to(list_custom_plugins))
                    .route(web::post().to(create_custom_plugin)),
            )
            .service(
                web::resource("/custom-plugins/{slug}")
                    .route(web::patch().to(patch_custom_plugin))
                    .route(web::delete().to(delete_custom_plugin)),
            )
            .service(web::resource("/audit").route(web::get().to(list_audit_logs)))
            .service(web::resource("/users").route(web::get().to(list_users)))
            .service(web::resource("/users/{user_id}").route(web::patch().to(patch_user)))
            .service(
                web::resource("/invites")
                    .route(web::get().to(list_invites))
                    .route(web::post().to(create_invite)),
            )
            .service(web::resource("/invites/{invite_id}").route(web::delete().to(revoke_invite)))
            .service(
                web::resource("/oauth-providers")
                    .route(web::get().to(list_oauth_providers))
                    .route(web::post().to(create_oauth_provider)),
            )
            .service(
                web::resource("/oauth-providers/{provider_id}")
                    .route(web::patch().to(patch_oauth_provider))
                    .route(web::delete().to(delete_oauth_provider)),
            )
            .service(
                web::resource("/settings")
                    .route(web::get().to(get_settings))
                    .route(web::patch().to(patch_settings)),
            )
            .service(web::resource("/alerts").route(web::get().to(list_alerts))),
    );
}

// --------------------------------------------------------------------- 请求体

/// 新建机器人配置。
#[derive(Debug, Deserialize)]
struct BotIn {
    name: String,
    qq_appid: String,
    qq_app_secret: String,
    #[serde(default = "default_qq_host")]
    qq_host: String,
    #[serde(default)]
    default_openids: Vec<String>,
    #[serde(default)]
    default_group_openid: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
}

/// 修改机器人配置；缺失字段保持不变。
#[derive(Debug, Deserialize)]
struct BotPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    qq_appid: Option<String>,
    #[serde(default)]
    qq_app_secret: Option<String>,
    #[serde(default)]
    qq_host: Option<String>,
    #[serde(default)]
    default_openids: Option<Vec<String>>,
    #[serde(default)]
    default_group_openid: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// 新建通道。
#[derive(Debug, Deserialize)]
struct ChannelIn {
    hook_type: String,
    #[serde(default)]
    bot_profile_id: Option<i64>,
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
struct ChannelPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    bot_profile_id: Option<i64>,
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

/// 通道使用的投递账号。
#[derive(Debug, Clone, Deserialize)]
struct ChannelDestinationIn {
    provider: String,
    delivery_account_id: i64,
}

/// 通道目标。
#[derive(Debug, Clone, Deserialize)]
struct ChannelTargetIn {
    provider: String,
    target_kind: String,
    #[serde(default)]
    recipient_id: Option<i64>,
    #[serde(default)]
    group_openid: Option<String>,
    #[serde(default)]
    qq_group_openid: Option<String>,
}

/// 启停插件。
#[derive(Debug, Deserialize)]
struct PluginPatch {
    #[serde(default)]
    enabled: Option<bool>,
}

/// 新建自定义插件。
#[derive(Debug, Deserialize)]
struct CustomPluginIn {
    slug: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    body_limit: Option<i64>,
    #[serde(default)]
    delivery_headers: Vec<String>,
    #[serde(default)]
    message_rules: Value,
}

/// 修改自定义插件；`None` 表示本次不更新。
#[derive(Debug, Deserialize)]
struct CustomPluginPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    /// 缺省不更新；传 0 表示清除覆盖，恢复全局上限。
    #[serde(default)]
    body_limit: Option<i64>,
    #[serde(default)]
    delivery_headers: Option<Vec<String>>,
    #[serde(default)]
    message_rules: Option<Value>,
}

/// 修改账号。
#[derive(Debug, Deserialize)]
struct UserPatch {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// 新建邀请码。
#[derive(Debug, Deserialize)]
struct InviteIn {
    #[serde(default)]
    email: Option<String>,
    #[serde(default = "default_one")]
    max_uses: i64,
    #[serde(default = "default_seven")]
    expires_in_days: i64,
}

/// 新建 OAuth 提供方。
#[derive(Debug, Deserialize)]
struct OAuthIn {
    key: String,
    display_name: String,
    client_id: String,
    client_secret: String,
    #[serde(default)]
    authorization_url: String,
    #[serde(default)]
    token_url: String,
    #[serde(default)]
    userinfo_url: String,
    #[serde(default)]
    scopes: String,
    #[serde(default = "default_email_field")]
    email_field: String,
    #[serde(default = "default_id_field")]
    id_field: String,
    #[serde(default = "default_name_field")]
    name_field: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    email_verified: Option<bool>,
    #[serde(default)]
    use_github_preset: bool,
}

/// 修改 OAuth 提供方；缺失字段保持不变。
#[derive(Debug, Deserialize)]
struct OAuthPatch {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    authorization_url: Option<String>,
    #[serde(default)]
    token_url: Option<String>,
    #[serde(default)]
    userinfo_url: Option<String>,
    #[serde(default)]
    scopes: Option<String>,
    #[serde(default)]
    email_field: Option<String>,
    #[serde(default)]
    id_field: Option<String>,
    #[serde(default)]
    name_field: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    email_verified: Option<bool>,
}

fn default_qq_host() -> String {
    qq::DEFAULT_HOST.to_string()
}

fn default_true() -> bool {
    true
}

fn default_one() -> i64 {
    1
}

fn default_seven() -> i64 {
    7
}

fn default_email_field() -> String {
    "email".to_string()
}

fn default_id_field() -> String {
    "id".to_string()
}

fn default_name_field() -> String {
    "name".to_string()
}

// ------------------------------------------------------------------ 请求解析

/// JSON 解析配置：错误映射复用 [`crate::error::json_payload_error`]。
fn json_config() -> web::JsonConfig {
    web::JsonConfig::default()
        // 管理端配置有明确字段上限，128 KiB 足够覆盖批量填写（与认证端 64 KiB 不同）。
        .limit(128 * 1024)
        .error_handler(|err, _req| crate::error::json_payload_error(err).into())
}

// ----------------------------------------------------------------------- 通用

/// 按字符数校验长度上限。
fn ensure_max_length(label: &str, value: &str, max: usize) -> Result<(), AppError> {
    if value.chars().count() > max {
        return Err(AppError::validation(format!("{label}最长 {max} 个字符")));
    }
    Ok(())
}

/// 必填字段的最小长度。
fn ensure_min_length(label: &str, value: &str, min: usize) -> Result<(), AppError> {
    if value.chars().count() < min {
        return Err(AppError::validation(format!("{label}至少 {min} 个字符")));
    }
    Ok(())
}

/// 可选字段的字符数区间；`None` 表示本次不更新。
fn ensure_optional_length(
    label: &str,
    value: Option<&str>,
    min: usize,
    max: usize,
) -> Result<(), AppError> {
    let Some(value) = value else {
        return Ok(());
    };
    ensure_min_length(label, value, min)?;
    ensure_max_length(label, value, max)
}

/// 校验并规范化 QQ 接口地址。
///
/// 返回小写主机、无尾斜杠、无默认端口的规范形式：写库的是规范值，
/// `account_key`（token 缓存与频控键）与 `shard_of`（分片键）才不会因为
/// 大小写或 `:443` 把同一个机器人拆成两份。
fn validate_qq_host(value: &str, allowed_hosts: &[String]) -> Result<String, AppError> {
    let value = value.trim().trim_end_matches('/');
    if value.is_empty() {
        return Ok(qq::DEFAULT_HOST.to_string());
    }
    qq::validate_host(value).map_err(AppError::validation)?;
    let parsed = url::Url::parse(value)
        .map_err(|_| AppError::validation("QQ 接口地址必须是以 https:// 开头的完整地址"))?;
    let Some(hostname) = parsed.host_str() else {
        return Err(AppError::validation(
            "QQ 接口地址必须是以 https:// 开头的完整地址",
        ));
    };
    let allowed = allowed_hosts
        .iter()
        .any(|item| item.trim().eq_ignore_ascii_case(hostname));
    if !allowed {
        return Err(AppError::validation("QQ 接口地址不在允许的主机列表中"));
    }
    // 上面的校验已限定 https、默认端口与根路径，规范形式只剩 scheme + 主机。
    Ok(format!("https://{}", hostname.to_ascii_lowercase()))
}

/// 校验单个推送目标（默认群 openid 等）。
fn validate_target(label: &str, value: &str) -> Result<String, AppError> {
    let value = value.trim();
    if !qq::is_valid_target(value) {
        return Err(AppError::validation(format!(
            "{label}只能包含字母、数字、下划线和连字符，且最长 {} 个字符",
            qq::MAX_TARGET_LEN
        )));
    }
    Ok(value.to_string())
}

/// 校验默认目标列表。
fn validate_openids(values: &[String]) -> Result<Vec<String>, AppError> {
    if values.len() > MAX_DEFAULT_TARGETS {
        return Err(AppError::validation(format!(
            "默认目标最多 {MAX_DEFAULT_TARGETS} 个"
        )));
    }
    let mut out = Vec::with_capacity(values.len());
    for item in values {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        out.push(validate_target("单个 openid", item)?);
    }
    Ok(out)
}

/// 读取机器人配置并校验归属；超级管理员可操作全部。
async fn owned_bot(state: &AppState, actor: &User, bot_id: i64) -> Result<BotProfile, AppError> {
    let Some(bot) = queries::bots::find_by_id(&state.pool, bot_id).await? else {
        return Err(AppError::not_found("机器人配置不存在"));
    };
    if bot.owner_user_id != actor.id && !users::is_super_admin(actor) {
        return Err(AppError::not_found("机器人配置不存在"));
    }
    Ok(bot)
}

/// 读取通道并校验其机器人归属。
async fn owned_channel(
    state: &AppState,
    actor: &User,
    channel_id: i64,
) -> Result<Channel, AppError> {
    let Some(channel) = queries::channels::find_by_id(&state.pool, channel_id).await? else {
        return Err(AppError::not_found("通道不存在"));
    };
    if channel.owner_user_id != actor.id && !users::is_super_admin(actor) {
        return Err(AppError::not_found("通道不存在"));
    }
    Ok(channel)
}

/// 已校验的通道投递配置；持久化只使用这里解析后的值。
struct ValidatedChannelConfiguration {
    mode: ChannelMode,
    primary_provider: Option<Provider>,
    wechat_pending_ttl_seconds: i32,
    destinations: Vec<(String, i64)>,
    targets: Vec<ValidatedChannelTarget>,
}

struct ValidatedChannelTarget {
    provider: String,
    target_kind: String,
    recipient_id: Option<i64>,
    qq_group_openid: Option<String>,
}

async fn validate_channel_configuration_input(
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
    let mode = mode_raw
        .parse::<ChannelMode>()
        .map_err(AppError::validation)?;
    if mode == ChannelMode::Parallel {
        return Err(AppError::validation(
            "并行模式已移除，请选择 single 或 failover",
        ));
    }
    let expected_destinations = match mode {
        ChannelMode::Single => 1,
        ChannelMode::Failover => 2,
        ChannelMode::Parallel => unreachable!("并行模式已在入口拒绝"),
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

async fn insert_channel_configuration(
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

fn channel_target_input(target: ChannelTarget) -> ChannelTargetIn {
    ChannelTargetIn {
        provider: target.provider,
        target_kind: target.target_kind,
        recipient_id: target.recipient_id,
        group_openid: target.qq_group_openid.clone(),
        qq_group_openid: target.qq_group_openid,
    }
}

fn plan_error(error: PlanError) -> AppError {
    AppError::validation(format!("通道配置无效：{error}"))
}

fn display_channel_provider(provider: &str) -> &str {
    if provider == ACCOUNT_PROVIDER_WECHAT_ILINK {
        "wechat"
    } else {
        provider
    }
}

/// 写入审计记录（同事务）。
async fn audit_tx(
    tx: &mut sqlx::Transaction<'_, MySql>,
    actor: &User,
    action: &str,
    target_type: &str,
    target_id: Option<String>,
    detail: Option<Value>,
    ip: Option<&str>,
) -> Result<(), AppError> {
    audit::record_audit_on(
        &mut **tx,
        AuditEntry {
            actor_user_id: Some(actor.id),
            action,
            target_type: Some(target_type),
            target_id,
            detail,
            ip,
        },
    )
    .await
}

/// RFC 3339 时间戳（整秒省略小数部分）。
fn isoformat(value: NaiveDateTime) -> String {
    if value.and_utc().timestamp_subsec_micros() == 0 {
        value.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        value.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

fn isoformat_opt(value: Option<NaiveDateTime>) -> Value {
    value.map_or(Value::Null, |value| Value::String(isoformat(value)))
}

/// `default_openids` 字段：`null` 视为空数组。
fn json_openids(value: &Value) -> Value {
    if value.is_null() {
        json!([])
    } else {
        value.clone()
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

/// 通道认证模式；旧通道没有显式字段时按是否保存签名密钥推断。
fn channel_auth_mode(channel: &Channel) -> &'static str {
    if let Some(mode) = plugins::custom::auth_mode(channel) {
        return mode.as_str();
    }
    if channel_has_secret(channel) {
        "signature"
    } else {
        "token"
    }
}

/// 生成 Webhook 地址前缀：只使用运行期 `public_base_url`。
///
/// 未配置时返回空前缀（前端展示的是 `/webhook/...` 相对路径），不回退信任请求
/// 的 Host 头：反向代理场景下 Host 可由客户端伪造，拼出的地址可能指向攻击者的
/// 主机，导致凭据被投递到错误位置。
fn webhook_base(_req: &HttpRequest, settings: &RuntimeSettings) -> String {
    let configured = settings.public_base_url().trim();
    if configured.is_empty() {
        tracing::warn!(
            "未配置对外访问地址（PUBLIC_BASE_URL），Webhook 地址仅返回相对路径；请在系统设置中配置"
        );
        return String::new();
    }
    configured.trim_end_matches('/').to_string()
}

/// 通道列表里代替令牌明文的占位符。
const WEBHOOK_TOKEN_PLACEHOLDER: &str = "{token}";

/// 插件列表项。
fn plugin_view(
    plugin: &dyn HookPlugin,
    row: Option<&PluginRow>,
    base: &str,
    channel_count: i64,
) -> Value {
    let meta = plugin.meta();
    json!({
        "id": meta.id,
        "name": meta.name,
        "description": meta.description,
        "version": meta.version,
        "source": row.map(|row| row.source.as_str()).unwrap_or("builtin"),
        "available": true,
        "installed": row.is_some(),
        "enabled": row.is_some_and(|row| row.enabled),
        "channel_count": channel_count,
        "webhook_url": plugin.webhook_url(base, WEBHOOK_TOKEN_PLACEHOLDER),
        "channel_fields": meta.channel_fields,
        "supports_token_only": plugin.supports_token_only(),
        "installed_at": row.map(|row| isoformat(row.installed_at)),
        "updated_at": row.map(|row| isoformat(row.updated_at)),
    })
}

/// 安装记录仍存在、但代码注册表已无对应插件的条目。
fn orphan_plugin_view(row: &PluginRow, base: &str, channel_count: i64) -> Value {
    json!({
        "id": row.id,
        "name": row.id,
        "description": "插件代码缺失，无法启用。",
        "version": "",
        "source": row.source,
        "available": false,
        "installed": true,
        "enabled": row.enabled,
        "channel_count": channel_count,
        "webhook_url": format!("{base}/webhook/{}", row.id),
        "channel_fields": [],
        "supports_token_only": false,
        "installed_at": isoformat(row.installed_at),
        "updated_at": isoformat(row.updated_at),
    })
}

/// 解析查询参数；同名参数取最后一个（与 Starlette 的 `.get` 一致）。
fn query_params(req: &HttpRequest) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(req.query_string().as_bytes()) {
        params.insert(key.into_owned(), value.into_owned());
    }
    params
}

// ------------------------------------------------------------------- 机器人配置

/// 机器人列表项；字段与 `web/lib/types.ts` 的 `BotProfile` 对齐。
#[derive(Debug, Serialize)]
struct BotProfileView {
    id: i64,
    owner_user_id: i64,
    owner_email: String,
    owner_name: String,
    name: String,
    qq_appid: String,
    qq_app_secret_masked: String,
    has_secret: bool,
    qq_host: String,
    default_openids: Value,
    default_group_openid: Option<String>,
    enabled: bool,
}

impl BotProfileView {
    fn new(bot: BotProfile, owner_email: String, owner_name: String) -> Self {
        Self {
            has_secret: !bot.qq_app_secret.is_empty(),
            qq_app_secret_masked: mask_stored_secret(&bot.qq_app_secret),
            default_openids: json_openids(&bot.default_openids),
            id: bot.id,
            owner_user_id: bot.owner_user_id,
            owner_email,
            owner_name,
            name: bot.name,
            qq_appid: bot.qq_appid,
            qq_host: bot.qq_host,
            default_group_openid: bot.default_group_openid,
            enabled: bot.enabled,
        }
    }
}

/// `GET /api/bot-profiles`
async fn list_bots(actor: AuthUser, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let owner = if users::is_super_admin(&actor) {
        None
    } else {
        Some(actor.id)
    };
    let rows = queries::bots::list_with_owner(&state.pool, owner).await?;
    let items: Vec<BotProfileView> = rows
        .into_iter()
        .map(|(bot, owner_email, owner_name)| BotProfileView::new(bot, owner_email, owner_name))
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/bot-profiles`
async fn create_bot(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<BotIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();
    ensure_min_length("名称", &data.name, 1)?;
    ensure_max_length("名称", &data.name, BOT_TEXT_MAX)?;
    ensure_min_length("AppID", &data.qq_appid, 1)?;
    ensure_max_length("AppID", &data.qq_appid, BOT_TEXT_MAX)?;
    ensure_min_length("AppSecret", &data.qq_app_secret, 1)?;
    ensure_max_length("AppSecret", &data.qq_app_secret, BOT_SECRET_MAX)?;
    let qq_host = validate_qq_host(&data.qq_host, &state.config.qq_allowed_hosts)?;
    let openids = validate_openids(&data.default_openids)?;
    let group_openid = data
        .default_group_openid
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| validate_target("默认群 openid", value))
        .transpose()?;

    let encrypted = encrypt_secret(&data.qq_app_secret, state.config.app_secret_key.as_deref());
    let openids_value = Value::Array(openids.into_iter().map(Value::String).collect());
    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    // 同一用户的行锁串行化 AppID 唯一性检查：并发创建不会各自通过检查。
    queries::bots::lock_owner(&mut *tx, actor.id).await?;
    if queries::bots::app_id_taken(&mut *tx, actor.id, &data.qq_appid, None).await? {
        return Err(AppError::conflict("该 AppID 已绑定到您的其他机器人"));
    }
    let bot_id = queries::bots::insert(
        &mut *tx,
        &NewBotProfile {
            owner_user_id: actor.id,
            name: &data.name,
            qq_appid: &data.qq_appid,
            qq_app_secret: &encrypted,
            qq_host: &qq_host,
            default_openids: &openids_value,
            default_group_openid: group_openid.as_deref(),
            enabled: data.enabled,
            created_at: now,
        },
    )
    .await?;
    audit_tx(
        &mut tx,
        &actor,
        "bot.create",
        "bot_profile",
        Some(bot_id.to_string()),
        Some(json!({"name": data.name, "appid": data.qq_appid})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Created().json(json!({"id": bot_id})))
}

/// `PATCH /api/bot-profiles/{bot_id}`
async fn patch_bot(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<BotPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let bot = owned_bot(&state, &actor, path.into_inner()).await?;
    let data = body.into_inner();
    let ip = state.client_ip(&req);

    // 先校验全部字段，再在同一事务里更新并写审计。
    if let Some(name) = data.name.as_deref() {
        ensure_min_length("名称", name, 1)?;
        ensure_max_length("名称", name, BOT_TEXT_MAX)?;
    }
    if let Some(appid) = data.qq_appid.as_deref() {
        ensure_min_length("AppID", appid, 1)?;
        ensure_max_length("AppID", appid, BOT_TEXT_MAX)?;
    }
    if let Some(secret) = data.qq_app_secret.as_deref() {
        ensure_max_length("AppSecret", secret, BOT_SECRET_MAX)?;
    }
    let qq_host = match data.qq_host.as_deref() {
        Some(value) => Some(validate_qq_host(value, &state.config.qq_allowed_hosts)?),
        None => None,
    };
    // 轮换 AppID/域名/密钥后旧 token 已不属于当前配置，提交后需清缓存。
    let credential_changed =
        data.qq_app_secret.is_some() || qq_host.is_some() || data.qq_appid.is_some();
    let openids = match data.default_openids.as_deref() {
        Some(values) => Some(validate_openids(values)?),
        None => None,
    };
    let group_openid = data
        .default_group_openid
        .as_deref()
        .map(|value| {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else {
                validate_target("默认群 openid", value).map(Some)
            }
        })
        .transpose()?;
    let new_appid = data.qq_appid.clone();

    let mut fields: Vec<&'static str> = Vec::new();
    let mut has_updates = false;
    let mut update = QueryBuilder::<MySql>::new("UPDATE bot_profiles SET ");
    let mut separator = "";

    if let Some(name) = data.name {
        update.push(separator).push("name = ").push_bind(name);
        separator = ", ";
        has_updates = true;
        fields.push("name");
    }
    if let Some(appid) = data.qq_appid {
        update.push(separator).push("qq_appid = ").push_bind(appid);
        separator = ", ";
        has_updates = true;
        fields.push("qq_appid");
    }
    if let Some(secret) = data.qq_app_secret {
        // 空串表示清空；非空值加密后入库。
        let stored = if secret.is_empty() {
            secret
        } else {
            encrypt_secret(&secret, state.config.app_secret_key.as_deref())
        };
        update
            .push(separator)
            .push("qq_app_secret = ")
            .push_bind(stored);
        separator = ", ";
        has_updates = true;
    }
    if let Some(host) = qq_host {
        update.push(separator).push("qq_host = ").push_bind(host);
        separator = ", ";
        has_updates = true;
        fields.push("qq_host");
    }
    if let Some(values) = openids {
        let value = Value::Array(values.into_iter().map(Value::String).collect());
        update
            .push(separator)
            .push("default_openids = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("default_openids");
    }
    if let Some(group) = group_openid {
        update
            .push(separator)
            .push("default_group_openid = ")
            .push_bind(group);
        separator = ", ";
        has_updates = true;
        fields.push("default_group_openid");
    }
    if let Some(enabled) = data.enabled {
        update.push(separator).push("enabled = ").push_bind(enabled);
        has_updates = true;
        fields.push("enabled");
    }

    fields.sort_unstable();

    let mut tx = state.pool.begin().await?;
    if let Some(appid) = new_appid.as_deref() {
        queries::bots::lock_owner(&mut *tx, bot.owner_user_id).await?;
        if queries::bots::app_id_taken(&mut *tx, bot.owner_user_id, appid, Some(bot.id)).await? {
            return Err(AppError::conflict("该 AppID 已绑定到您的其他机器人"));
        }
    }
    if has_updates {
        update.push(" WHERE id = ").push_bind(bot.id);
        update.build().execute(&mut *tx).await?;
    }
    audit_tx(
        &mut tx,
        &actor,
        "bot.update",
        "bot_profile",
        Some(bot.id.to_string()),
        Some(json!({"fields": fields})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    // 缓存键含 AppSecret 指纹，轮换后旧条目已不会命中；这里仍显式清理，
    // 避免旧密钥的 token 长期滞留内存。
    if credential_changed {
        state
            .qq
            .invalidate(&qq::account_key(&bot.qq_host, &bot.qq_appid));
    }

    Ok(HttpResponse::Ok().json(json!({"id": bot.id})))
}

/// `DELETE /api/bot-profiles/{bot_id}`
async fn delete_bot(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let bot = owned_bot(&state, &actor, path.into_inner()).await?;
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    // 级联删除的通道一并记入审计：通道凭据随机器人消失后，这是唯一的追溯线索。
    let channel_ids: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM channels WHERE bot_profile_id = ?")
            .bind(bot.id)
            .fetch_all(&mut *tx)
            .await?;
    // 与旧实现一致：先删通道，再删机器人（push_logs 的外键会置空）。
    sqlx::query("DELETE FROM channels WHERE bot_profile_id = ?")
        .bind(bot.id)
        .execute(&mut *tx)
        .await?;
    queries::bots::delete(&mut *tx, bot.id).await?;
    audit_tx(
        &mut tx,
        &actor,
        "bot.delete",
        "bot_profile",
        Some(bot.id.to_string()),
        Some(json!({"channel_ids": channel_ids})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

/// `POST /api/bot-profiles/{bot_id}/bind-codes`
///
/// 生成一次性绑定码，并向 QQ 换取带 `callback_data` 的分享链接。二维码由
/// 前端渲染；后端只返回官方链接，避免把任意 URL 当作可扫码内容。
async fn create_bind_code(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let bot = owned_bot(&state, &actor, path.into_inner()).await?;
    let now = Utc::now().naive_utc();
    let expires_at = now + ChronoDuration::seconds(qq_bind::BIND_CODE_TTL_SECONDS);
    let secret = decrypt_bot_secret(&bot.qq_app_secret, state.config.app_secret_key.as_deref())?;

    // 清理该机器人的过期会话，控制表规模。
    queries::qq_bind::delete_expired_for_bot(&state.pool, bot.id, now).await?;

    let mut session_id = None;
    let mut code = String::new();
    for _ in 0..3 {
        let candidate = qq_bind::generate_code();
        match queries::qq_bind::insert(
            &state.pool,
            &queries::qq_bind::NewBindSession {
                code: &candidate,
                bot_profile_id: bot.id,
                created_by: actor.id,
                created_at: now,
                expires_at,
            },
        )
        .await
        {
            Ok(id) => {
                code = candidate;
                session_id = Some(id);
                break;
            }
            Err(err) if is_duplicate(&err) => continue,
            Err(err) => return Err(err.into()),
        }
    }
    let Some(session_id) = session_id else {
        return Err(AppError::Internal("生成绑定码失败，请重试".to_string()));
    };

    let key = qq::account_key(&bot.qq_host, &bot.qq_appid);
    let url = match state
        .qq
        .generate_url_link(&key, &bot.qq_host, &bot.qq_appid, &secret, &code)
        .await
    {
        Ok(url) => url,
        Err(err) => {
            // 链接没生成成功时不能留下可被回调消费的会话。
            let _ = queries::qq_bind::delete_by_id(&state.pool, session_id).await;
            return Err(AppError::ExternalService(err.message));
        }
    };

    audit::record_audit(
        &state.pool,
        AuditEntry {
            actor_user_id: Some(actor.id),
            action: "bot.bind_code",
            target_type: Some("bot_profile"),
            target_id: Some(bot.id.to_string()),
            detail: Some(json!({"expires_at": expires_at})),
            ip: state.client_ip(&req).as_deref(),
        },
    )
    .await?;

    Ok(HttpResponse::Ok().json(json!({
        "code": code,
        "url": url,
        "expires_at": expires_at,
    })))
}

/// `GET /api/bot-profiles/{bot_id}/bind-codes/{code}`
async fn get_bind_code(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<(i64, String)>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let (bot_id, code) = path.into_inner();
    let bot = owned_bot(&state, &actor, bot_id).await?;
    let now = Utc::now().naive_utc();
    let Some(status) = qq_bind::binding_status(&state.pool, bot.id, &code, now).await? else {
        return Err(AppError::not_found("绑定码不存在或已失效"));
    };
    Ok(HttpResponse::Ok().json(status))
}

/// 唯一键冲突（绑定码碰撞）返回 true。
fn is_duplicate(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .is_some_and(|error| error.is_unique_violation())
}

/// 还原机器人 AppSecret 明文；未配置加密主密钥时与入库逻辑一致地按明文处理。
fn decrypt_bot_secret(stored: &str, key: Option<&str>) -> Result<String, AppError> {
    crate::crypto::decrypt_secret(stored, key)
        .map_err(|err| AppError::Internal(format!("机器人 AppSecret 解密失败：{err}")))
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
    bot_profile_id: Option<i64>,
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
async fn list_channels(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    let owner = if users::is_super_admin(&actor) {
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
            bot_profile_id: channel.bot_profile_id,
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
async fn create_channel(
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
    if let Some(bot_profile_id) = data.bot_profile_id {
        owned_bot(&state, &actor, bot_profile_id).await?;
    }

    let has_configuration = data.mode.is_some()
        || data.primary_provider.is_some()
        || data.wechat_pending_ttl_seconds.is_some()
        || data.destinations.is_some()
        || data.targets.is_some();
    let (mode, primary_provider, wechat_pending_ttl_seconds, validated) = if has_configuration {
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
        (
            validated.mode.as_str().to_string(),
            validated
                .primary_provider
                .map(Provider::as_str)
                .map(str::to_string),
            validated.wechat_pending_ttl_seconds,
            Some(validated),
        )
    } else {
        if data.bot_profile_id.is_none() {
            return Err(AppError::validation("通道必须配置投递账号和目标"));
        }
        // 升级窗口内的旧请求：保留 legacy 机器人关联，由回填任务补齐新配置。
        ("single".to_string(), None, 3600, None)
    };

    let requested_auth_mode = match data.auth_mode.as_deref() {
        Some(value) => plugins::ChannelAuthMode::parse(value)
            .ok_or_else(|| AppError::validation("认证方式仅支持 signature 或 token"))?,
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
            bot_profile_id: data.bot_profile_id,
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
    if let Some(validated) = validated.as_ref() {
        insert_channel_configuration(&mut tx, channel_id, validated, now).await?;
    }
    audit_tx(
        &mut tx,
        &actor,
        "channel.create",
        "channel",
        Some(channel_id.to_string()),
        Some(json!({"hook_type": data.hook_type, "push_source": push_source})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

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
async fn patch_channel(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<ChannelPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let channel = owned_channel(&state, &actor, path.into_inner()).await?;
    let data = body.into_inner();

    let mut bot_profile_id = None;
    if let Some(value) = data.bot_profile_id {
        let bot = owned_bot(&state, &actor, value).await?;
        bot_profile_id = Some(bot.id);
    }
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
    if bot_profile_id.is_some() || enabled.is_some() || config_touched {
        let mut update = QueryBuilder::<MySql>::new("UPDATE channels SET ");
        let mut separator = "";
        if let Some(value) = bot_profile_id {
            update
                .push(separator)
                .push("bot_profile_id = ")
                .push_bind(value);
            separator = ", ";
            fields.push("bot_profile_id");
        }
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
    audit_tx(
        &mut tx,
        &actor,
        "channel.update",
        "channel",
        Some(channel.id.to_string()),
        Some(json!({"fields": fields})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Ok().json(json!({
        "id": channel.id,
        "enabled": enabled.unwrap_or(channel.enabled),
    })))
}

/// `POST /api/channels/{channel_id}/rotate`
async fn rotate_channel(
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
    audit_tx(
        &mut tx,
        &actor,
        "channel.rotate_token",
        "channel",
        Some(channel.id.to_string()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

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
async fn delete_channel(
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
    audit_tx(
        &mut tx,
        &actor,
        "channel.delete",
        "channel",
        Some(channel.id.to_string()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

// ------------------------------------------------------------------------- 插件

/// `GET /api/plugins`（用户级）与 `GET /api/admin/plugins`（超管）共用。
async fn list_plugins(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    let rows = queries::plugins::list(&state.pool).await?;
    // 超管看全站统计；普通用户只看自己拥有的通道数，避免泄露全局数据。
    let counts = if users::is_super_admin(&actor.0) {
        queries::plugins::channel_counts(&state.pool).await?
    } else {
        queries::plugins::channel_counts_for_owner(&state.pool, actor.0.id).await?
    };

    let all = plugins::registry().all();
    let mut items = Vec::with_capacity(rows.len().max(all.len()));
    for plugin in &all {
        let id = plugin.meta().id.as_ref();
        let row = rows.iter().find(|row| row.id == id);
        let channel_count = counts.get(id).copied().unwrap_or(0);
        items.push(plugin_view(plugin.as_ref(), row, &base, channel_count));
    }

    // 自定义插件由独立区块管理；停用后注册表不再包含它，安装行不应作为
    // 「代码缺失」的孤儿条目重复出现。
    let mut orphans: Vec<&PluginRow> = rows
        .iter()
        .filter(|row| !row.id.starts_with(plugins::custom::ID_PREFIX))
        .filter(|row| plugins::registry().get(&row.id).is_none())
        .collect();
    orphans.sort_by(|left, right| left.id.cmp(&right.id));
    for row in orphans {
        let channel_count = counts.get(&row.id).copied().unwrap_or(0);
        items.push(orphan_plugin_view(row, &base, channel_count));
    }

    Ok(HttpResponse::Ok().json(items))
}

/// `PATCH /api/admin/plugins/{plugin_id}`
async fn patch_plugin(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
    body: web::Json<PluginPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;

    let id = path.into_inner();
    if id.starts_with(plugins::custom::ID_PREFIX) {
        return Err(AppError::bad_request("自定义插件请通过自定义插件接口启停"));
    }
    let Some(plugin) = plugins::registry().get(&id) else {
        return Err(AppError::not_found("插件不存在"));
    };
    let enabled = body
        .into_inner()
        .enabled
        .ok_or_else(|| AppError::bad_request("缺少 enabled"))?;
    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    if queries::plugins::set_enabled(&mut *tx, &id, enabled, now).await? == 0 {
        return Err(AppError::not_found("插件未安装"));
    }
    audit_tx(
        &mut tx,
        &actor,
        if enabled {
            "plugin.enable"
        } else {
            "plugin.disable"
        },
        "plugin",
        Some(id.clone()),
        Some(json!({"enabled": enabled})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    let row = queries::plugins::find(&state.pool, &id).await?;
    let channel_count = queries::plugins::channel_counts(&state.pool)
        .await?
        .get(&id)
        .copied()
        .unwrap_or(0);
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    Ok(HttpResponse::Ok().json(plugin_view(
        plugin.as_ref(),
        row.as_ref(),
        &base,
        channel_count,
    )))
}

// ------------------------------------------------------------- 自定义插件

/// `GET /api/admin/custom-plugins`
async fn list_custom_plugins(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    let rows = queries::custom_plugins::list(&state.pool).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| custom_plugin_view(row, &base))
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/admin/custom-plugins`
async fn create_custom_plugin(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<CustomPluginIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();

    let slug = data.slug.trim();
    if !plugins::custom::valid_slug(slug) {
        return Err(AppError::validation(
            "slug 只能包含小写字母、数字与连字符，且长度不超过 64",
        ));
    }
    let name = data.name.trim();
    ensure_min_length("插件名称", name, 1)?;
    ensure_max_length("插件名称", name, plugins::custom::NAME_MAX_LEN)?;
    let description = data.description.trim();
    ensure_max_length(
        "插件说明",
        description,
        plugins::custom::DESCRIPTION_MAX_LEN,
    )?;
    let delivery_headers = plugins::custom::normalize_delivery_headers(&data.delivery_headers)
        .map_err(AppError::validation)?;
    let message_rules = if data.message_rules.is_null() {
        json!({})
    } else {
        data.message_rules
    };
    plugins::custom::validate_message_rules(&message_rules).map_err(AppError::validation)?;
    let body_limit = validate_custom_body_limit(data.body_limit)?;

    if queries::custom_plugins::find_by_slug(&state.pool, slug)
        .await?
        .is_some()
    {
        return Err(AppError::conflict("slug 已存在"));
    }

    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);
    let headers_json = Value::Array(
        delivery_headers
            .iter()
            .map(|header| Value::String(header.clone()))
            .collect(),
    );
    let mut tx = state.pool.begin().await?;
    let id = match queries::custom_plugins::insert(
        &mut *tx,
        &queries::custom_plugins::NewCustomPlugin {
            slug,
            name,
            description,
            enabled: data.enabled,
            body_limit,
            delivery_headers: &headers_json,
            message_rules: &message_rules,
            created_by: actor.id,
            created_at: now,
        },
    )
    .await
    {
        Ok(id) => id,
        // 并发创建同 slug 时预检查可能同时通过，最终以唯一索引为准。
        Err(err) if is_unique_violation(&err) => {
            return Err(AppError::conflict("slug 已存在"));
        }
        Err(err) => return Err(AppError::from(err)),
    };
    let plugin_id = plugins::custom_plugin_id(slug);
    queries::plugins::insert_custom_if_missing(&mut *tx, &plugin_id, data.enabled, now).await?;
    audit_tx(
        &mut tx,
        &actor,
        "custom_plugin.create",
        "custom_plugin",
        Some(slug.to_string()),
        Some(json!({"name": name})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    reload_custom_after_update(&state.pool, slug).await;
    let row = queries::custom_plugins::find_by_slug(&state.pool, slug)
        .await?
        .ok_or_else(|| AppError::internal("自定义插件创建后查询失败"))?;
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    let view = custom_plugin_view(&row, &base);
    tracing::info!(custom_plugin_id = id, slug, "已创建自定义插件");
    Ok(HttpResponse::Created().json(view))
}

/// `PATCH /api/admin/custom-plugins/{slug}`
async fn patch_custom_plugin(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
    body: web::Json<CustomPluginPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let slug = path.into_inner();
    if queries::custom_plugins::find_by_slug(&state.pool, &slug)
        .await?
        .is_none()
    {
        return Err(AppError::not_found("自定义插件不存在"));
    }
    let data = body.into_inner();

    let name = data.name.as_deref().map(str::trim);
    if let Some(name) = name {
        ensure_min_length("插件名称", name, 1)?;
        ensure_max_length("插件名称", name, plugins::custom::NAME_MAX_LEN)?;
    }
    let description = data.description.as_deref().map(str::trim);
    if let Some(description) = description {
        ensure_max_length(
            "插件说明",
            description,
            plugins::custom::DESCRIPTION_MAX_LEN,
        )?;
    }
    let delivery_headers = data
        .delivery_headers
        .as_deref()
        .map(plugins::custom::normalize_delivery_headers)
        .transpose()
        .map_err(AppError::validation)?;
    let headers_json = delivery_headers.as_ref().map(|headers| {
        Value::Array(
            headers
                .iter()
                .map(|header| Value::String(header.clone()))
                .collect(),
        )
    });
    if let Some(rules) = data.message_rules.as_ref() {
        plugins::custom::validate_message_rules(rules).map_err(AppError::validation)?;
    }
    let body_limit = match data.body_limit {
        None => None,
        // 0 表示清除覆盖，恢复运行设置中的全局上限。
        Some(0) => Some(None),
        Some(value) => Some(validate_custom_body_limit(Some(value))?),
    };

    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);
    let mut tx = state.pool.begin().await?;
    queries::custom_plugins::update(
        &mut *tx,
        &slug,
        &queries::custom_plugins::CustomPluginPatch {
            name,
            description,
            enabled: data.enabled,
            body_limit,
            delivery_headers: headers_json.as_ref(),
            message_rules: data.message_rules.as_ref(),
            updated_at: now,
        },
    )
    .await?;
    let plugin_id = plugins::custom_plugin_id(&slug);
    if let Some(enabled) = data.enabled {
        queries::plugins::insert_custom_if_missing(&mut *tx, &plugin_id, enabled, now).await?;
        queries::plugins::set_enabled(&mut *tx, &plugin_id, enabled, now).await?;
    }
    audit_tx(
        &mut tx,
        &actor,
        "custom_plugin.update",
        "custom_plugin",
        Some(slug.clone()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    reload_custom_after_update(&state.pool, &slug).await;
    let row = queries::custom_plugins::find_by_slug(&state.pool, &slug)
        .await?
        .ok_or_else(|| AppError::not_found("自定义插件不存在"))?;
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    Ok(HttpResponse::Ok().json(custom_plugin_view(&row, &base)))
}

/// `DELETE /api/admin/custom-plugins/{slug}`
async fn delete_custom_plugin(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let slug = path.into_inner();
    if queries::custom_plugins::find_by_slug(&state.pool, &slug)
        .await?
        .is_none()
    {
        return Err(AppError::not_found("自定义插件不存在"));
    }
    let plugin_id = plugins::custom_plugin_id(&slug);
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    queries::custom_plugins::delete(&mut *tx, &slug).await?;
    queries::plugins::delete(&mut *tx, &plugin_id).await?;
    // 保留通道数据但停用，避免重建同 slug 后旧通道与旧 token 自动复活。
    queries::channels::disable_for_hook_type(&mut *tx, &plugin_id).await?;
    audit_tx(
        &mut tx,
        &actor,
        "custom_plugin.delete",
        "custom_plugin",
        Some(slug.clone()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    reload_custom_after_update(&state.pool, &slug).await;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

/// 管理端写入成功后热加载注册表；失败只记日志，不回滚已提交的数据。
async fn reload_custom_after_update(pool: &sqlx::MySqlPool, slug: &str) {
    if let Err(err) = plugins::reload_custom(pool).await {
        tracing::error!(
            error = %err,
            slug,
            "自定义插件已保存，但注册表热加载失败；将在下次重启或后续改动时生效"
        );
    }
}

/// 是否命中唯一索引冲突（SQLSTATE 23000）。
fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db_err) if db_err.is_unique_violation())
}

/// 自定义插件视图；不含任何密钥。
fn custom_plugin_view(row: &CustomPluginRow, base: &str) -> Value {
    let hook_type = plugins::custom_plugin_id(&row.slug);
    json!({
        "id": row.id,
        "slug": row.slug,
        "name": row.name,
        "description": row.description,
        "enabled": row.enabled,
        "body_limit": row.body_limit,
        "delivery_headers": row.delivery_headers,
        "message_rules": row.message_rules,
        "hook_type": hook_type,
        // 新地址不含凭据；令牌与签名密钥只在创建/轮换通道时展示一次。
        "webhook_url": format!("{base}/webhook/{hook_type}"),
        "created_at": isoformat(row.created_at),
        "updated_at": isoformat(row.updated_at),
    })
}

/// 校验自定义请求体上限；`None` 表示使用全局值。
fn validate_custom_body_limit(value: Option<i64>) -> Result<Option<i32>, AppError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if !(plugins::custom::BODY_LIMIT_MIN..=plugins::custom::BODY_LIMIT_MAX).contains(&value) {
        return Err(AppError::validation(format!(
            "请求体上限需在 {} 到 {} 字节之间",
            plugins::custom::BODY_LIMIT_MIN,
            plugins::custom::BODY_LIMIT_MAX
        )));
    }
    Ok(Some(value as i32))
}

// ------------------------------------------------------------------------- 日志

/// 推送日志视图；字段与 `web/lib/types.ts` 的 `PushLog` 对齐。
#[derive(Debug, Serialize)]
struct PushLogView {
    id: i64,
    owner_user_id: i64,
    owner_email: Option<String>,
    delivery_id: Option<i64>,
    delivery_leg_id: Option<i64>,
    delivery_leg_target_id: Option<i64>,
    delivery_account_id: Option<i64>,
    hook_type: String,
    push_source: String,
    source_msgtype: String,
    target: String,
    qq_msg_type: Option<i32>,
    content_preview: String,
    content_len: i32,
    status: String,
    error_code: Option<String>,
    error_message: Option<String>,
    duration_ms: f64,
    request_id: String,
    created_at: String,
}

impl PushLogView {
    fn new(row: &PushLog, owner_email: Option<String>) -> Self {
        Self {
            id: row.id,
            owner_user_id: row.owner_user_id,
            owner_email,
            delivery_id: row.delivery_id,
            delivery_leg_id: row.delivery_leg_id,
            delivery_leg_target_id: row.delivery_leg_target_id,
            delivery_account_id: row.delivery_account_id,
            hook_type: row.hook_type.clone(),
            push_source: row.push_source.clone(),
            source_msgtype: row.source_msgtype.clone(),
            target: row.target.clone(),
            qq_msg_type: row.qq_msg_type,
            content_preview: row.content_preview.clone(),
            content_len: row.content_len,
            status: row.status.clone(),
            error_code: row.error_code.clone(),
            error_message: row.error_message.clone(),
            duration_ms: row.duration_ms,
            request_id: row.request_id.clone(),
            created_at: isoformat(row.created_at),
        }
    }
}

/// 日志分页视图；字段与 `web/lib/types.ts` 的 `LogPage` 对齐。
#[derive(Debug, Serialize)]
struct PushLogPage {
    total: i64,
    page: i64,
    page_size: i64,
    items: Vec<PushLogView>,
}

/// `GET /api/logs`
async fn list_logs(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let params = query_params(&req);

    let page = parse_query_int(&params, "page", 1)?;
    let page_size = parse_query_int(&params, "page_size", 20)?;
    if page < 1 {
        return Err(AppError::validation("page 必须大于等于 1"));
    }
    if page > queries::MAX_PAGE {
        return Err(AppError::validation(format!(
            "page 不能超过 {}",
            queries::MAX_PAGE
        )));
    }
    if !(1..=200).contains(&page_size) {
        return Err(AppError::validation("page_size 需在 1 到 200 之间"));
    }
    let (page_size, offset) = queries::normalize_pagination(page, page_size);

    let hook_type = params.get("hook_type").filter(|value| !value.is_empty());
    let status = params.get("status").filter(|value| !value.is_empty());
    let keyword = params.get("keyword").filter(|value| !value.is_empty());
    let owner_user_id = if users::is_super_admin(&actor) {
        None
    } else {
        Some(actor.id)
    };

    let filter = queries::push_logs::PushLogFilter {
        owner_user_id,
        hook_type: hook_type.map(String::as_str),
        status: status.map(String::as_str),
        keyword: keyword.map(String::as_str),
    };
    let total = queries::push_logs::count(&state.pool, &filter).await?;
    let rows = queries::push_logs::list(&state.pool, &filter, page_size, offset).await?;

    let items: Vec<PushLogView> = rows
        .into_iter()
        .map(|(row, owner_email)| PushLogView::new(&row, Some(owner_email)))
        .collect();
    Ok(HttpResponse::Ok().json(PushLogPage {
        total,
        page,
        page_size,
        items,
    }))
}

/// `GET /api/admin/audit`
///
/// 仅超级管理员可查询；所有过滤条件均为精确匹配（keyword 除外）。
async fn list_audit_logs(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let params = query_params(&req);
    let page = parse_query_int(&params, "page", 1)?;
    let page_size = parse_query_int(&params, "page_size", 50)?;
    // 统一走共享分页规范化：页码 1..=queries::MAX_PAGE，页大小上限 200；
    // 前端传 page_size=50 时保持原值不变。
    if !(1..=queries::MAX_PAGE).contains(&page) {
        return Err(AppError::validation(format!(
            "page 需在 1 到 {} 之间",
            queries::MAX_PAGE
        )));
    }
    let (page_size, _offset) = queries::normalize_pagination(page, page_size);
    let actor_user_id = match params.get("actor_user_id").filter(|v| !v.is_empty()) {
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| AppError::validation("actor_user_id 必须为整数"))?,
        ),
        None => None,
    };
    let since = parse_query_time(&params, "since")?;
    let until = parse_query_time(&params, "until")?;
    if let (Some(since), Some(until)) = (since, until)
        && since >= until
    {
        return Err(AppError::validation("since 必须早于 until"));
    }

    let query = audit::AuditQuery {
        page,
        page_size,
        action: params.get("action").filter(|v| !v.is_empty()).cloned(),
        actor_user_id,
        target_type: params.get("target_type").filter(|v| !v.is_empty()).cloned(),
        target_id: params.get("target_id").filter(|v| !v.is_empty()).cloned(),
        keyword: params.get("keyword").filter(|v| !v.is_empty()).cloned(),
        since,
        until,
    };
    let page = audit::list_audits(&state.pool, &query).await?;
    let items: Vec<Value> = page
        .items
        .into_iter()
        .map(|view| {
            let row = view.row;
            json!({
                "id": row.id,
                "actor_user_id": row.actor_user_id,
                "actor_name": view.actor_name,
                "action": row.action,
                "target_type": row.target_type,
                "target_id": row.target_id,
                "target_label": view.target_label,
                "detail": row.detail,
                "ip": row.ip,
                "created_at": isoformat(row.created_at),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(json!({
        "total": page.total,
        "page": page.page,
        "page_size": page.page_size,
        "items": items,
    })))
}

/// 解析可选的 RFC3339 时间参数，统一转成 UTC naive。
fn parse_query_time(
    params: &HashMap<String, String>,
    key: &str,
) -> Result<Option<NaiveDateTime>, AppError> {
    match params.get(key).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(raw) => {
            let parsed = chrono::DateTime::parse_from_rfc3339(raw)
                .map_err(|_| AppError::validation(format!("{key} 必须为 RFC3339 时间")))?;
            Ok(Some(parsed.naive_utc()))
        }
    }
}

/// `GET /api/logs/{log_id}`
async fn get_log(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let Some(row) = queries::push_logs::find_by_id(&state.pool, path.into_inner()).await? else {
        return Err(AppError::not_found("日志不存在"));
    };
    if row.owner_user_id != actor.id && !users::is_super_admin(&actor) {
        return Err(AppError::not_found("日志不存在"));
    }
    let owner_email = queries::users::find_by_id(&state.pool, row.owner_user_id)
        .await?
        .map(|user| user.email);
    Ok(HttpResponse::Ok().json(PushLogView::new(&row, owner_email)))
}

/// 读取查询参数中的整数；缺失时使用默认值。
fn parse_query_int(
    params: &HashMap<String, String>,
    key: &str,
    default: i64,
) -> Result<i64, AppError> {
    match params.get(key) {
        None => Ok(default),
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| AppError::validation(format!("{key} 必须为整数"))),
    }
}

// ------------------------------------------------------------------------- 用户

/// `GET /api/admin/alerts`
async fn list_alerts(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let rows = queries::system_alerts::list_recent(&state.pool, 200).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let status = match row.status.as_str() {
                "firing" => "active",
                "resolved" => "recovered",
                other => other,
            };
            json!({
                "id": row.id,
                "level": row.severity,
                "kind": row.alert_type,
                "title": row.title,
                "message": row.body,
                "status": status,
                "created_at": isoformat(row.created_at),
                "updated_at": isoformat(row.updated_at),
                "recovered_at": isoformat_opt(row.resolved_at),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `GET /api/admin/users`
async fn list_users(actor: AuthUser, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let rows = users::list_users(&state.pool, &actor).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "email": row.email,
                "name": row.name,
                "role": row.role,
                "status": row.status,
                "last_login_at": isoformat_opt(row.last_login_at),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `PATCH /api/admin/users/{user_id}`
async fn patch_user(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<UserPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();
    if let Some(name) = data.name.as_deref() {
        ensure_max_length("用户名", name, USER_NAME_MAX)?;
    }
    let ip = state.client_ip(&req);
    let target = users::admin_update_user(
        &state.pool,
        &actor,
        path.into_inner(),
        AdminUserPatch {
            role: data.role.as_deref(),
            status: data.status.as_deref(),
            name: data.name.as_deref(),
        },
        ip.as_deref(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(json!({"id": target.id})))
}

// ----------------------------------------------------------------------- 邀请码

/// `GET /api/admin/invites`
async fn list_invites(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let rows = queries::invites::list_desc(&state.pool).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "code": row.code,
                "email": row.email,
                "max_uses": row.max_uses,
                "used_count": row.used_count,
                "expires_at": isoformat_opt(row.expires_at),
                "revoked": row.revoked_at.is_some(),
                "created_at": isoformat(row.created_at),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/admin/invites`
async fn create_invite(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<InviteIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();
    if !(1..=100).contains(&data.max_uses) {
        return Err(AppError::validation("max_uses 需在 1 到 100 之间"));
    }
    if !(1..=365).contains(&data.expires_in_days) {
        return Err(AppError::validation("expires_in_days 需在 1 到 365 之间"));
    }

    let now = Utc::now().naive_utc();
    let code = random_token(16);
    let expires_at = now + ChronoDuration::days(data.expires_in_days);
    // 与注册同一条路径规范化：核销时拿规范化后的登录邮箱比对，创建时只转小写会生成
    // 谁都绑定不上的邀请码。
    let email = data
        .email
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            let normalized = users::normalize_email(value);
            users::validate_email(&normalized)?;
            Ok::<_, AppError>(normalized)
        })
        .transpose()?;
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    let invite_id = queries::invites::insert(
        &mut *tx,
        &NewInviteCode {
            code: &code,
            email: email.as_deref(),
            max_uses: data.max_uses as i32,
            expires_at: Some(expires_at),
            created_by: Some(actor.id),
            created_at: now,
        },
    )
    .await?;
    audit_tx(
        &mut tx,
        &actor,
        "invite.create",
        "invite",
        Some(invite_id.to_string()),
        Some(json!({"max_uses": data.max_uses, "email": email.as_deref()})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Created().json(json!({
        "id": invite_id,
        "code": code,
        // 旧实现返回的是刚构造的 aware UTC 时间，isoformat() 带 `+00:00`。
        "expires_at": format!("{}+00:00", isoformat(expires_at)),
    })))
}

/// `DELETE /api/admin/invites/{invite_id}`
async fn revoke_invite(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let invite_id = path.into_inner();
    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM invite_codes WHERE id = ?")
        .bind(invite_id)
        .fetch_optional(&mut *tx)
        .await?;
    if exists.is_none() {
        return Err(AppError::not_found("邀请码不存在"));
    }
    if queries::invites::revoke(&mut *tx, invite_id, now).await? == 0 {
        // 已撤销的邀请码保留原始撤销时间，也不再写一条重复审计。
        return Ok(HttpResponse::Ok().json(json!({"ok": true, "already_revoked": true})));
    }
    audit_tx(
        &mut tx,
        &actor,
        "invite.revoke",
        "invite",
        Some(invite_id.to_string()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

// --------------------------------------------------------------------- 安全设置

/// `GET /api/admin/oauth-providers`
async fn list_oauth_providers(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let rows = queries::oauth::list_all(&state.pool).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "key": row.key,
                "display_name": row.display_name,
                "client_id": row.client_id,
                "client_secret_masked": mask_stored_secret(&row.client_secret),
                "authorization_url": row.authorization_url,
                "token_url": row.token_url,
                "userinfo_url": row.userinfo_url,
                "scopes": row.scopes,
                "email_field": row.email_field,
                "id_field": row.id_field,
                "name_field": row.name_field,
                "enabled": row.enabled,
                "email_verified": row.email_verified,
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/admin/oauth-providers`
async fn create_oauth_provider(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<OAuthIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();

    ensure_min_length("key", &data.key, 1)?;
    ensure_max_length("key", &data.key, 64)?;
    validate_oauth_key(&data.key)?;
    ensure_min_length("display_name", &data.display_name, 1)?;
    ensure_max_length("display_name", &data.display_name, 128)?;
    ensure_min_length("client_id", &data.client_id, 1)?;
    ensure_max_length("client_id", &data.client_id, 255)?;
    ensure_min_length("client_secret", &data.client_secret, 1)?;
    ensure_max_length("client_secret", &data.client_secret, 512)?;

    let mut authorization_url = data.authorization_url;
    let mut token_url = data.token_url;
    let mut userinfo_url = data.userinfo_url;
    let mut scopes = data.scopes.clone();
    let mut email_field = data.email_field.clone();
    let mut id_field = data.id_field.clone();
    let mut name_field = data.name_field.clone();
    let preset = data.use_github_preset && data.key == "github";
    if preset {
        if authorization_url.is_empty() {
            authorization_url = GITHUB_PRESET_AUTHORIZATION_URL.to_string();
        }
        if token_url.is_empty() {
            token_url = GITHUB_PRESET_TOKEN_URL.to_string();
        }
        if userinfo_url.is_empty() {
            userinfo_url = GITHUB_PRESET_USERINFO_URL.to_string();
        }
        if scopes.is_empty() {
            scopes = GITHUB_PRESET_SCOPES.to_string();
        }
        if email_field.is_empty() {
            email_field = GITHUB_PRESET_EMAIL_FIELD.to_string();
        }
        if id_field.is_empty() {
            id_field = GITHUB_PRESET_ID_FIELD.to_string();
        }
        if name_field.is_empty() {
            name_field = GITHUB_PRESET_NAME_FIELD.to_string();
        }
    }

    for (field, value) in [
        ("authorization_url", authorization_url.as_str()),
        ("token_url", token_url.as_str()),
        ("userinfo_url", userinfo_url.as_str()),
    ] {
        if value.is_empty() {
            return Err(AppError::bad_request(format!("{field} 不能为空")));
        }
        ensure_max_length(field, value, 512)?;
        require_https(value)?;
    }
    ensure_max_length("scopes", &scopes, 255)?;
    ensure_min_length("email_field", &email_field, 1)?;
    ensure_max_length("email_field", &email_field, 64)?;
    ensure_min_length("id_field", &id_field, 1)?;
    ensure_max_length("id_field", &id_field, 64)?;
    ensure_min_length("name_field", &name_field, 1)?;
    ensure_max_length("name_field", &name_field, 64)?;

    if queries::oauth::find_by_key(&state.pool, &data.key)
        .await?
        .is_some()
    {
        return Err(AppError::conflict("提供方已存在"));
    }

    // GitHub 预置不再隐式信任邮箱；自动账号关联只认授权响应里的逐响应 verified。
    let email_verified = data.email_verified.unwrap_or(false);
    let encrypted = encrypt_secret(&data.client_secret, state.config.app_secret_key.as_deref());
    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO oauth_providers (`key`, display_name, client_id, client_secret, \
         authorization_url, token_url, userinfo_url, scopes, email_field, id_field, name_field, \
         enabled, email_verified, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&data.key)
    .bind(&data.display_name)
    .bind(&data.client_id)
    .bind(&encrypted)
    .bind(&authorization_url)
    .bind(&token_url)
    .bind(&userinfo_url)
    .bind(&scopes)
    .bind(&email_field)
    .bind(&id_field)
    .bind(&name_field)
    .bind(data.enabled)
    .bind(email_verified)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let provider_id = result.last_insert_id() as i64;
    audit_tx(
        &mut tx,
        &actor,
        "oauth.create",
        "oauth_provider",
        Some(data.key.clone()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Created().json(json!({"id": provider_id, "key": data.key})))
}

/// `PATCH /api/admin/oauth-providers/{provider_id}`
async fn patch_oauth_provider(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<OAuthPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let provider_id = path.into_inner();
    let Some(row) = queries::oauth::find_by_id(&state.pool, provider_id).await? else {
        return Err(AppError::not_found("提供方不存在"));
    };
    let data = body.into_inner();
    ensure_optional_length("display_name", data.display_name.as_deref(), 1, 128)?;
    ensure_optional_length("client_id", data.client_id.as_deref(), 1, 255)?;
    ensure_optional_length("client_secret", data.client_secret.as_deref(), 0, 512)?;
    ensure_optional_length(
        "authorization_url",
        data.authorization_url.as_deref(),
        0,
        512,
    )?;
    ensure_optional_length("token_url", data.token_url.as_deref(), 0, 512)?;
    ensure_optional_length("userinfo_url", data.userinfo_url.as_deref(), 0, 512)?;
    ensure_optional_length("scopes", data.scopes.as_deref(), 0, 255)?;
    ensure_optional_length("email_field", data.email_field.as_deref(), 1, 64)?;
    ensure_optional_length("id_field", data.id_field.as_deref(), 1, 64)?;
    ensure_optional_length("name_field", data.name_field.as_deref(), 1, 64)?;

    for (field, value) in [
        ("authorization_url", data.authorization_url.as_deref()),
        ("token_url", data.token_url.as_deref()),
        ("userinfo_url", data.userinfo_url.as_deref()),
    ]
    .into_iter()
    .filter_map(|(field, value)| value.map(|value| (field, value)))
    {
        if value.is_empty() {
            return Err(AppError::bad_request(format!("{field} 不能为空")));
        }
        require_https(value)?;
    }

    let mut fields: Vec<&'static str> = Vec::new();
    let mut has_updates = false;
    let mut update = QueryBuilder::<MySql>::new("UPDATE oauth_providers SET ");
    let mut separator = "";

    if let Some(value) = data.display_name {
        update
            .push(separator)
            .push("display_name = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("display_name");
    }
    if let Some(value) = data.client_id {
        update.push(separator).push("client_id = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("client_id");
    }
    if let Some(value) = data.client_secret {
        let stored = if value.is_empty() {
            value
        } else {
            encrypt_secret(&value, state.config.app_secret_key.as_deref())
        };
        update
            .push(separator)
            .push("client_secret = ")
            .push_bind(stored);
        separator = ", ";
        has_updates = true;
    }
    if let Some(value) = data.authorization_url {
        update
            .push(separator)
            .push("authorization_url = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("authorization_url");
    }
    if let Some(value) = data.token_url {
        update.push(separator).push("token_url = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("token_url");
    }
    if let Some(value) = data.userinfo_url {
        update
            .push(separator)
            .push("userinfo_url = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("userinfo_url");
    }
    if let Some(value) = data.scopes {
        update.push(separator).push("scopes = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("scopes");
    }
    if let Some(value) = data.email_field {
        update
            .push(separator)
            .push("email_field = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("email_field");
    }
    if let Some(value) = data.id_field {
        update.push(separator).push("id_field = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("id_field");
    }
    if let Some(value) = data.name_field {
        update
            .push(separator)
            .push("name_field = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("name_field");
    }
    if let Some(value) = data.enabled {
        update.push(separator).push("enabled = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("enabled");
    }
    if let Some(value) = data.email_verified {
        update
            .push(separator)
            .push("email_verified = ")
            .push_bind(value);
        has_updates = true;
        fields.push("email_verified");
    }

    fields.sort_unstable();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    if has_updates {
        update.push(" WHERE id = ").push_bind(row.id);
        update.build().execute(&mut *tx).await?;
    }
    audit_tx(
        &mut tx,
        &actor,
        "oauth.update",
        "oauth_provider",
        Some(row.key.clone()),
        Some(json!({"fields": fields})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Ok().json(json!({"id": row.id})))
}

/// `DELETE /api/admin/oauth-providers/{provider_id}`
async fn delete_oauth_provider(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let provider_id = path.into_inner();
    let Some(row) = queries::oauth::find_by_id(&state.pool, provider_id).await? else {
        return Err(AppError::not_found("提供方不存在"));
    };
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    sqlx::query("DELETE FROM oauth_providers WHERE id = ?")
        .bind(row.id)
        .execute(&mut *tx)
        .await?;
    audit_tx(
        &mut tx,
        &actor,
        "oauth.delete",
        "oauth_provider",
        Some(row.key.clone()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

/// 提供方 key 会拼进登录路由 `/api/auth/oauth/{key}/...` 与前端路径。
///
/// 只接受 URL 路径安全字符：`/`、`.`、空白等会让路由永远匹配不到该提供方，
/// 而表单能创建成功。只校验新提交的值，库里既有的 key 读取时不报错。
fn validate_oauth_key(key: &str) -> Result<(), AppError> {
    let safe = key
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_');
    if !safe {
        return Err(AppError::validation("key 只能包含小写字母、数字、- 与 _"));
    }
    Ok(())
}

/// 提供方 URL 必须是 https（本地开发允许 localhost/回环地址的 http）。
fn require_https(value: &str) -> Result<(), AppError> {
    let parsed = url::Url::parse(value)
        .map_err(|_| AppError::bad_request("提供方 URL 必须为 https（本地开发可用 localhost）"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::bad_request("提供方 URL 不能包含用户信息"));
    }
    if parsed.query().is_some_and(|value| !value.is_empty())
        || parsed.fragment().is_some_and(|value| !value.is_empty())
    {
        return Err(AppError::bad_request("提供方 URL 不能包含查询参数或锚点"));
    }
    let local = parsed
        .host_str()
        .map(|host| {
            matches!(
                host.trim_matches(['[', ']']).to_ascii_lowercase().as_str(),
                "localhost" | "127.0.0.1" | "::1"
            )
        })
        .unwrap_or(false);
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if local => Ok(()),
        _ => Err(AppError::bad_request(
            "提供方 URL 必须为 https（本地开发可用 localhost）",
        )),
    }
}

// --------------------------------------------------------------------- 系统设置

/// 系统设置 PATCH 的串行化闸门：persist 与 apply 合并为同一临界区，
/// 避免并发 PATCH 交叉写入后数据库与内存缓存不一致。
static SETTINGS_PATCH_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `GET /api/admin/settings`
async fn get_settings(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let runtime = state.settings();
    Ok(HttpResponse::Ok().json(settings_payload(&runtime)))
}

/// `PATCH /api/admin/settings`
async fn patch_settings(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<Value>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let Value::Object(changes) = body.into_inner() else {
        return Err(AppError::validation("请求体必须是 JSON 对象"));
    };
    if let Some(Value::String(value)) = changes.get("qq_host") {
        if value.trim().is_empty() {
            return Err(AppError::bad_request("QQ API 域名不能为空"));
        }
        validate_qq_host(value, &state.config.qq_allowed_hosts)
            .map_err(|err| AppError::bad_request(err.detail().to_string()))?;
    }

    let values = {
        let runtime = state.settings();
        runtime.validate(&changes)?
    };
    if values.is_empty() {
        let runtime = state.settings();
        return Ok(HttpResponse::Ok().json(settings_payload(&runtime)));
    }

    // persist 成功即数据库已正确；随后无论审计成败都要更新缓存，
    // 保证库与缓存一致优先，审计属旁路（失败只记日志）。
    let _gate = SETTINGS_PATCH_GATE.lock().await;
    {
        let runtime = state.settings().clone();
        runtime.persist(&state.pool, &values).await?;
    }

    {
        let mut runtime = state
            .runtime
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runtime.apply(&values);
        runtime.apply_side_effects(&state.limiters, &state.login_limiter, &state.issue_limiter);
    }

    let mut detail = serde_json::Map::new();
    for (key, value) in &values {
        let rendered = if runtime_settings::spec(key).is_some_and(|item| item.secret) {
            "******".to_string()
        } else {
            setting_display(value)
        };
        detail.insert(key.clone(), Value::String(rendered));
    }
    let ip = state.client_ip(&req);
    if let Err(err) = audit::record_audit(
        &state.pool,
        AuditEntry {
            actor_user_id: Some(actor.id),
            action: "settings.update",
            target_type: Some("system_setting"),
            target_id: None,
            detail: Some(json!({"values": Value::Object(detail)})),
            ip: ip.as_deref(),
        },
    )
    .await
    {
        tracing::warn!(error = %err, "写入系统设置审计日志失败");
    }

    let runtime = state.settings();
    Ok(HttpResponse::Ok().json(settings_payload(&runtime)))
}

/// 管理端设置视图（`kind` 沿用前端契约的 `"string"` 拼写）。
fn settings_payload(runtime: &RuntimeSettings) -> Value {
    let groups: Vec<Value> = runtime
        .describe_groups()
        .into_iter()
        .map(|group| {
            let items: Vec<Value> = group
                .items
                .into_iter()
                .map(|item| {
                    json!({
                        "key": item.key,
                        "label": item.label,
                        "description": item.description,
                        "kind": kind_name(item.kind),
                        "value": item.value,
                        "default": item.default,
                        "minimum": item.minimum,
                        "maximum": item.maximum,
                        "options": item.options,
                        "source": item.source,
                        "secret": item.secret,
                        "has_value": item.has_value,
                    })
                })
                .collect();
            json!({"name": group.name, "items": items})
        })
        .collect();
    json!({
        "register_enabled": runtime.register_enabled(),
        "register_enabled_source": match runtime.source_of("register_enabled") {
            SettingSource::Database => "database",
            _ => "env",
        },
        "env_default": register_env_default(),
        "groups": groups,
    })
}

/// 未显式设置时关闭注册，与系统设置目录的默认值一致。
fn register_env_default() -> bool {
    std::env::var("REGISTER_ENABLED")
        .map(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on" | "y" | "t"
            )
        })
        .unwrap_or(false)
}

fn kind_name(kind: SettingKind) -> &'static str {
    match kind {
        SettingKind::Bool => "bool",
        SettingKind::Int => "int",
        SettingKind::Float => "float",
        SettingKind::Str => "string",
        SettingKind::Select => "select",
    }
}

fn setting_display(value: &SettingValue) -> String {
    match value {
        SettingValue::Bool(value) => {
            if *value {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        SettingValue::Int(value) => value.to_string(),
        SettingValue::Float(value) => value.to_string(),
        SettingValue::Str(value) => value.clone(),
    }
}

// ------------------------------------------------------------------------- 统计

/// 今日汇总；字段与 `web/lib/types.ts` 的 `Stats.today` 对齐。
#[derive(Debug, Serialize)]
struct StatsToday {
    total: i64,
    success: i64,
}

/// 推送来源计数。
#[derive(Debug, Serialize)]
struct StatsSource {
    source: String,
    count: i64,
}

/// 近 7 日趋势点。
#[derive(Debug, Serialize)]
struct StatsTrendPoint {
    date: String,
    count: i64,
}

/// 最近失败记录。
#[derive(Debug, Serialize)]
struct StatsFailure {
    id: i64,
    hook_type: String,
    push_source: String,
    target: String,
    error_code: Option<String>,
    error_message: Option<String>,
    created_at: String,
}

/// 今日业务 delivery 统计。
#[derive(Debug, Serialize)]
struct StatsBusiness {
    total: i64,
    today_total: i64,
    delivered: i64,
    success: i64,
    partial: i64,
    failed: i64,
    waiting_token: i64,
    expired: i64,
    cancelled: i64,
    success_rate: f64,
}

/// 今日 leg/target 运维统计。
#[derive(Debug, Serialize)]
struct StatsOperations {
    legs_total: i64,
    legs_succeeded: i64,
    legs_failed: i64,
    legs_skipped: i64,
    targets_total: i64,
    targets_delivered: i64,
    targets_delivered_unconfirmed: i64,
    targets_failed: i64,
    targets_expired: i64,
    fallback_count: i64,
    fallback_rate: f64,
    unconfirmed_count: i64,
    unconfirmed_rate: f64,
}

/// 概览统计；字段与 `web/lib/types.ts` 的 `Stats` 对齐。
#[derive(Debug, Serialize)]
struct StatsView {
    scope: &'static str,
    today: StatsToday,
    success_rate: f64,
    by_source: Vec<StatsSource>,
    trend: Vec<StatsTrendPoint>,
    recent_failures: Vec<StatsFailure>,
    business: StatsBusiness,
    operations: StatsOperations,
}

/// `GET /api/stats`
async fn get_stats(actor: AuthUser, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let super_admin = users::is_super_admin(&actor);
    let owner_user_id = if super_admin { None } else { Some(actor.id) };
    let timezone = state.settings().timezone().to_string();

    let now = Utc::now().naive_utc();
    let today = local_date(&timezone, now);
    let start = local_midnight_utc(today, &timezone);
    let end = local_midnight_utc(today + ChronoDuration::days(1), &timezone);

    let total_today =
        queries::push_logs::count_between(&state.pool, owner_user_id, start, end, None).await?;
    let success_today =
        queries::push_logs::count_between(&state.pool, owner_user_id, start, end, Some("success"))
            .await?;
    let recent_failures =
        queries::push_logs::recent_failures(&state.pool, owner_user_id, 5).await?;
    let by_source =
        queries::push_logs::push_source_counts_between(&state.pool, owner_user_id, start, end)
            .await?;
    let delivery_counts =
        queries::deliveries::status_counts_between(&state.pool, owner_user_id, start, end).await?;
    let leg_counts =
        queries::delivery_legs::status_counts_between(&state.pool, owner_user_id, start, end)
            .await?;
    let target_counts = queries::delivery_leg_targets::status_counts_between(
        &state.pool,
        owner_user_id,
        start,
        end,
    )
    .await?;

    let mut trend = Vec::with_capacity(7);
    for offset in (0..7).rev() {
        let day = today - ChronoDuration::days(offset);
        let day_start = local_midnight_utc(day, &timezone);
        let day_end = local_midnight_utc(day + ChronoDuration::days(1), &timezone);
        let count =
            queries::push_logs::count_between(&state.pool, owner_user_id, day_start, day_end, None)
                .await?;
        trend.push(StatsTrendPoint {
            date: day.format("%Y-%m-%d").to_string(),
            count,
        });
    }

    let success_rate = if total_today > 0 {
        (success_today as f64 / total_today as f64 * 10_000.0).round() / 10_000.0
    } else {
        0.0
    };
    let sources: Vec<StatsSource> = by_source
        .into_iter()
        .map(|(source, count)| StatsSource { source, count })
        .collect();
    let failures: Vec<StatsFailure> = recent_failures
        .into_iter()
        .map(|row| StatsFailure {
            id: row.id,
            hook_type: row.hook_type,
            push_source: row.push_source,
            target: row.target,
            error_code: row.error_code,
            error_message: row.error_message,
            created_at: isoformat(row.created_at),
        })
        .collect();
    let business_denominator = delivery_counts.delivered
        + delivery_counts.partial
        + delivery_counts.failed
        + delivery_counts.expired;
    let business_rate = if business_denominator > 0 {
        (delivery_counts.delivered as f64 / business_denominator as f64 * 10_000.0).round()
            / 10_000.0
    } else {
        0.0
    };
    let fallback_rate = if leg_counts.total > 0 {
        (leg_counts.fallback as f64 / leg_counts.total as f64 * 10_000.0).round() / 10_000.0
    } else {
        0.0
    };
    let delivered_with_unconfirmed = target_counts.delivered + target_counts.delivered_unconfirmed;
    let unconfirmed_rate = if delivered_with_unconfirmed > 0 {
        (target_counts.delivered_unconfirmed as f64 / delivered_with_unconfirmed as f64 * 10_000.0)
            .round()
            / 10_000.0
    } else {
        0.0
    };

    Ok(HttpResponse::Ok().json(StatsView {
        scope: if super_admin { "all" } else { "mine" },
        today: StatsToday {
            total: total_today,
            success: success_today,
        },
        success_rate,
        by_source: sources,
        trend,
        recent_failures: failures,
        business: StatsBusiness {
            total: delivery_counts.total,
            today_total: delivery_counts.total,
            delivered: delivery_counts.delivered,
            success: delivery_counts.delivered,
            partial: delivery_counts.partial,
            failed: delivery_counts.failed,
            waiting_token: delivery_counts.waiting_token,
            expired: delivery_counts.expired,
            cancelled: delivery_counts.cancelled,
            success_rate: business_rate,
        },
        operations: StatsOperations {
            legs_total: leg_counts.total,
            legs_succeeded: leg_counts.succeeded,
            legs_failed: leg_counts.failed,
            legs_skipped: leg_counts.skipped,
            targets_total: target_counts.total,
            targets_delivered: target_counts.delivered,
            targets_delivered_unconfirmed: target_counts.delivered_unconfirmed,
            targets_failed: target_counts.failed,
            targets_expired: target_counts.expired,
            fallback_count: leg_counts.fallback,
            fallback_rate,
            unconfirmed_count: target_counts.delivered_unconfirmed,
            unconfirmed_rate,
        },
    }))
}

// --------------------------------------------------------------------- 时区

/// 业务时区在某一 UTC 时间戳的偏移（秒，东为正）。
///
/// 优先读取系统 tzdata（容器内已安装）；Windows 开发环境没有 zoneinfo，
/// 退回进程本地时区（`TZ` 环境变量或系统设置）。
fn timezone_offset(zone: &str, at: i64) -> i32 {
    let name = zone.trim();
    if name.is_empty() {
        return local_offset();
    }
    if name.eq_ignore_ascii_case("UTC")
        || name.eq_ignore_ascii_case("Etc/UTC")
        || name.eq_ignore_ascii_case("GMT")
        || name == "Z"
    {
        return 0;
    }
    if valid_zone_name(name) {
        for root in ["/usr/share/zoneinfo", "/usr/lib/zoneinfo", "/etc/zoneinfo"] {
            if let Ok(data) = std::fs::read(format!("{root}/{name}"))
                && let Some(offset) = parse_tzif(&data, at)
            {
                return offset;
            }
        }
        // 低频路径，接受每次请求重复告警；非法或缺失的 zone 影响统计口径，需可见。
        tracing::warn!(
            zone = name,
            "业务时区缺少 tzdata 文件，统计回退到容器本地时区"
        );
    }
    local_offset()
}

fn local_offset() -> i32 {
    Local::now().offset().local_minus_utc()
}

/// 只允许安全的相对路径，避免 `..` 穿越。
fn valid_zone_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.contains("..")
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '_' | '-' | '+' | '.'))
}

/// 当前业务日期。
fn local_date(zone: &str, now_utc: NaiveDateTime) -> NaiveDate {
    let offset = timezone_offset(zone, now_utc.and_utc().timestamp());
    (now_utc + ChronoDuration::seconds(offset as i64)).date()
}

/// 业务时区某一天零点对应的 UTC 时刻（naive UTC）。
fn local_midnight_utc(day: NaiveDate, zone: &str) -> NaiveDateTime {
    local_midnight_utc_with(day, |timestamp| timezone_offset(zone, timestamp))
}

/// 用给定的偏移函数计算某天零点对应的 UTC 时刻。
///
/// 两次询问偏移：先用 naive 零点作为猜测，再按第一次偏移修正后的时刻重取，
/// 保证 DST 切换日也能落到正确的本地零点。拆出偏移函数便于用纯逻辑测试。
fn local_midnight_utc_with(day: NaiveDate, offset_at: impl Fn(i64) -> i32) -> NaiveDateTime {
    let naive = day.and_hms_opt(0, 0, 0).expect("日期零点始终是合法时间");
    let guess = naive.and_utc().timestamp();
    let first = offset_at(guess);
    let offset = offset_at(guess - first as i64);
    naive - ChronoDuration::seconds(offset as i64)
}

/// 读取 TZif 文件，返回指定时刻适用的 UTC 偏移（秒）。
fn parse_tzif(data: &[u8], at: i64) -> Option<i32> {
    fn read_header(data: &[u8], position: usize) -> Option<(u8, [usize; 6], usize)> {
        if position + 44 > data.len() || &data[position..position + 4] != b"TZif" {
            return None;
        }
        let version = data[position + 4];
        let mut counts = [0usize; 6];
        for (index, slot) in counts.iter_mut().enumerate() {
            let start = position + 20 + index * 4;
            *slot = u32::from_be_bytes(data[start..start + 4].try_into().ok()?) as usize;
        }
        Some((version, counts, position + 44))
    }

    fn block_size(counts: [usize; 6], time_size: usize) -> Option<usize> {
        let [isut, isstd, leap, timecnt, typecnt, charcnt] = counts;
        let mut total = 0usize;
        total = total.checked_add(timecnt.checked_mul(time_size)?)?;
        total = total.checked_add(timecnt)?;
        total = total.checked_add(typecnt.checked_mul(6)?)?;
        total = total.checked_add(charcnt)?;
        total = total.checked_add(leap.checked_mul(time_size + 4)?)?;
        total = total.checked_add(isstd)?;
        total = total.checked_add(isut)?;
        Some(total)
    }

    let (version, counts, start) = read_header(data, 0)?;
    let (counts, start, time_size) = if version >= b'2' {
        let next = start + block_size(counts, 4)?;
        let (_, counts, start) = read_header(data, next)?;
        (counts, start, 8usize)
    } else {
        (counts, start, 4usize)
    };

    let [_, _, _, timecnt, typecnt, _] = counts;
    if typecnt == 0 {
        return None;
    }
    let transitions_end = start.checked_add(timecnt.checked_mul(time_size)?)?;
    let indices_start = transitions_end;
    let info_start = indices_start.checked_add(timecnt)?;
    if info_start.checked_add(typecnt.checked_mul(6)?)? > data.len() {
        return None;
    }

    let read_time = |index: usize| -> Option<i64> {
        let position = start + index * time_size;
        if time_size == 4 {
            Some(i32::from_be_bytes(data[position..position + 4].try_into().ok()?) as i64)
        } else {
            Some(i64::from_be_bytes(
                data[position..position + 8].try_into().ok()?,
            ))
        }
    };

    let type_index = if timecnt == 0 {
        // 没有转换记录时使用第一个标准时间类型（规范建议）。
        (0..typecnt)
            .find(|&index| data[info_start + index * 6 + 4] == 0)
            .unwrap_or(0)
    } else if at < read_time(0)? {
        (0..typecnt)
            .find(|&index| data[info_start + index * 6 + 4] == 0)
            .unwrap_or(0)
    } else {
        // 找到最后一个 <= at 的转换。
        let mut low = 0usize;
        let mut high = timecnt;
        while low < high {
            let middle = (low + high) / 2;
            if read_time(middle)? <= at {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let index = data[indices_start + low - 1] as usize;
        if index < typecnt { index } else { 0 }
    };

    let position = info_start + type_index * 6;
    Some(i32::from_be_bytes(
        data[position..position + 4].try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 断言序列化后的顶层字段集合，防止重命名漂移与前端契约脱节。
    fn assert_fields(value: &Value, expected: &[&str]) {
        let object = value.as_object().expect("响应必须是 JSON 对象");
        let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
        let mut expected: Vec<&str> = expected.to_vec();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    fn sample_log() -> PushLog {
        PushLog {
            id: 7,
            owner_user_id: 3,
            channel_id: None,
            bot_profile_id: None,
            delivery_id: None,
            delivery_leg_id: None,
            delivery_leg_target_id: None,
            delivery_account_id: None,
            hook_type: "dingtalk".to_string(),
            push_source: "订单".to_string(),
            source_msgtype: "text".to_string(),
            target: "user-openid".to_string(),
            qq_msg_type: Some(0),
            content_preview: "hello".to_string(),
            content_len: 5,
            status: "success".to_string(),
            error_code: None,
            error_message: None,
            duration_ms: 12.5,
            request_id: "req-1".to_string(),
            created_at: Utc::now().naive_utc(),
        }
    }

    #[test]
    fn bot_and_channel_views_match_frontend_contract() {
        let bot = BotProfileView {
            id: 1,
            owner_user_id: 2,
            owner_email: "owner@example.com".to_string(),
            owner_name: "owner".to_string(),
            name: "bot".to_string(),
            qq_appid: "appid".to_string(),
            qq_app_secret_masked: "******".to_string(),
            has_secret: true,
            qq_host: "https://api.bot.qq.com".to_string(),
            default_openids: json!(["a"]),
            default_group_openid: None,
            enabled: true,
        };
        assert_fields(
            &serde_json::to_value(&bot).unwrap(),
            &[
                "id",
                "owner_user_id",
                "owner_email",
                "owner_name",
                "name",
                "qq_appid",
                "qq_app_secret_masked",
                "has_secret",
                "qq_host",
                "default_openids",
                "default_group_openid",
                "enabled",
            ],
        );

        let channel = ChannelView {
            id: 1,
            owner_user_id: 2,
            owner_email: "owner@example.com".to_string(),
            owner_name: "owner".to_string(),
            hook_type: "feishu".to_string(),
            push_source: "监控".to_string(),
            bot_profile_id: Some(1),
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
                "bot_profile_id",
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

    #[test]
    fn log_and_stats_views_match_frontend_contract() {
        let log = PushLogView::new(&sample_log(), Some("owner@example.com".to_string()));
        assert_fields(
            &serde_json::to_value(&log).unwrap(),
            &[
                "id",
                "owner_user_id",
                "owner_email",
                "delivery_id",
                "delivery_leg_id",
                "delivery_leg_target_id",
                "delivery_account_id",
                "hook_type",
                "push_source",
                "source_msgtype",
                "target",
                "qq_msg_type",
                "content_preview",
                "content_len",
                "status",
                "error_code",
                "error_message",
                "duration_ms",
                "request_id",
                "created_at",
            ],
        );

        let page = PushLogPage {
            total: 1,
            page: 1,
            page_size: 20,
            items: vec![log],
        };
        assert_fields(
            &serde_json::to_value(&page).unwrap(),
            &["total", "page", "page_size", "items"],
        );

        let stats = StatsView {
            scope: "mine",
            today: StatsToday {
                total: 1,
                success: 1,
            },
            success_rate: 1.0,
            by_source: vec![StatsSource {
                source: "订单".to_string(),
                count: 1,
            }],
            trend: vec![StatsTrendPoint {
                date: "2026-12-02".to_string(),
                count: 1,
            }],
            recent_failures: vec![StatsFailure {
                id: 1,
                hook_type: "wecom".to_string(),
                push_source: "监控".to_string(),
                target: "openid".to_string(),
                error_code: Some("500".to_string()),
                error_message: None,
                created_at: "2026-12-02T00:00:00".to_string(),
            }],
            business: StatsBusiness {
                total: 0,
                today_total: 0,
                delivered: 0,
                success: 0,
                partial: 0,
                failed: 0,
                waiting_token: 0,
                expired: 0,
                cancelled: 0,
                success_rate: 0.0,
            },
            operations: StatsOperations {
                legs_total: 0,
                legs_succeeded: 0,
                legs_failed: 0,
                legs_skipped: 0,
                targets_total: 0,
                targets_delivered: 0,
                targets_delivered_unconfirmed: 0,
                targets_failed: 0,
                targets_expired: 0,
                fallback_count: 0,
                fallback_rate: 0.0,
                unconfirmed_count: 0,
                unconfirmed_rate: 0.0,
            },
        };
        let value = serde_json::to_value(&stats).unwrap();
        assert_fields(
            &value,
            &[
                "scope",
                "today",
                "success_rate",
                "by_source",
                "trend",
                "recent_failures",
                "business",
                "operations",
            ],
        );
        assert_fields(&value["today"], &["total", "success"]);
        assert_fields(&value["by_source"][0], &["source", "count"]);
        assert_fields(&value["trend"][0], &["date", "count"]);
        assert_fields(
            &value["recent_failures"][0],
            &[
                "id",
                "hook_type",
                "push_source",
                "target",
                "error_code",
                "error_message",
                "created_at",
            ],
        );
        assert_fields(
            &value["business"],
            &[
                "total",
                "today_total",
                "delivered",
                "success",
                "partial",
                "failed",
                "waiting_token",
                "expired",
                "cancelled",
                "success_rate",
            ],
        );
        assert_fields(
            &value["operations"],
            &[
                "legs_total",
                "legs_succeeded",
                "legs_failed",
                "legs_skipped",
                "targets_total",
                "targets_delivered",
                "targets_delivered_unconfirmed",
                "targets_failed",
                "targets_expired",
                "fallback_count",
                "fallback_rate",
                "unconfirmed_count",
                "unconfirmed_rate",
            ],
        );
    }

    // ---- 最小 TZif 构造：测试不读取系统 tzdata，避免依赖宿主机时区文件。 ----

    fn tzif_header(out: &mut Vec<u8>, version: u8, timecnt: usize, typecnt: usize, charcnt: usize) {
        out.extend_from_slice(b"TZif");
        out.push(version);
        out.extend_from_slice(&[0u8; 15]);
        // 顺序：isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt。
        for count in [0u32, 0, 0, timecnt as u32, typecnt as u32, charcnt as u32] {
            out.extend_from_slice(&count.to_be_bytes());
        }
    }

    fn tzif_block(
        out: &mut Vec<u8>,
        time_size: usize,
        transitions: &[i64],
        indices: &[u8],
        types: &[(i32, bool)],
        designations: &[u8],
    ) {
        for &timestamp in transitions {
            if time_size == 4 {
                out.extend_from_slice(&(timestamp as i32).to_be_bytes());
            } else {
                out.extend_from_slice(&timestamp.to_be_bytes());
            }
        }
        out.extend_from_slice(indices);
        for &(offset, is_dst) in types {
            out.extend_from_slice(&offset.to_be_bytes());
            out.push(u8::from(is_dst));
            out.push(0);
        }
        out.extend_from_slice(designations);
    }

    fn build_tzif(
        version: u8,
        transitions: &[i64],
        indices: &[u8],
        types: &[(i32, bool)],
        designations: &[u8],
    ) -> Vec<u8> {
        assert_eq!(transitions.len(), indices.len());
        let mut out = Vec::new();
        if version >= b'2' {
            // v2 文件的首个头部也标记为 '2'，但第一块（v1 兼容块）计数为零，
            // 解析器据此跳到第二个头部再按 64 位时间解析。
            tzif_header(&mut out, version, 0, 0, 0);
        }
        let time_size = if version >= b'2' { 8 } else { 4 };
        tzif_header(
            &mut out,
            version,
            transitions.len(),
            types.len(),
            designations.len(),
        );
        tzif_block(
            &mut out,
            time_size,
            transitions,
            indices,
            types,
            designations,
        );
        out
    }

    #[test]
    fn parse_tzif_supports_v1_and_v2_fixed_offsets() {
        let types = [(28_800, false)]; // Asia/Shanghai +08:00
        for version in [0u8, b'2'] {
            let data = build_tzif(version, &[], &[], &types, b"UTC\0");
            assert_eq!(parse_tzif(&data, 1_700_000_000), Some(28_800), "v{version}");
        }
        // Asia/Kathmandu +05:45（非整点偏移）
        let data = build_tzif(b'2', &[], &[], &[(20_700, false)], b"NPT\0");
        assert_eq!(parse_tzif(&data, 0), Some(20_700));
    }

    #[test]
    fn parse_tzif_applies_dst_transitions() {
        // America/New_York：EST(-05:00) → EDT(-04:00) → EST(-05:00)。
        let transitions = [1_710_054_000, 1_730_613_600];
        let indices = [1u8, 0];
        let types = [(-18_000, false), (-14_400, true)];
        for version in [0u8, b'2'] {
            let data = build_tzif(version, &transitions, &indices, &types, b"EST\0EDT\0");
            // 首个转换之前回退到标准时间类型。
            assert_eq!(parse_tzif(&data, 0), Some(-18_000));
            assert_eq!(
                parse_tzif(&data, transitions[0] - 1),
                Some(-18_000),
                "DST 开始前"
            );
            assert_eq!(parse_tzif(&data, transitions[0]), Some(-14_400), "DST 开始");
            assert_eq!(
                parse_tzif(&data, transitions[1] - 1),
                Some(-14_400),
                "DST 结束前"
            );
            assert_eq!(parse_tzif(&data, transitions[1]), Some(-18_000), "DST 结束");
        }
    }

    #[test]
    fn parse_tzif_rejects_malformed_input() {
        assert_eq!(parse_tzif(b"", 0), None);
        assert_eq!(parse_tzif(b"TZif", 0), None);

        // typecnt 为 0 时没有可用的时间类型。
        let mut no_types = Vec::new();
        tzif_header(&mut no_types, b'\0', 0, 0, 0);
        assert_eq!(parse_tzif(&no_types, 0), None);

        // 头部声明的转换记录与类型记录超出实际数据。
        let mut truncated = Vec::new();
        tzif_header(&mut truncated, b'\0', 1, 1, 1);
        assert_eq!(parse_tzif(&truncated, 0), None);
    }

    #[test]
    fn timezone_offset_handles_utc_aliases_unknown_and_unsafe_zones() {
        for zone in ["UTC", "utc", "Etc/UTC", "GMT", "Z"] {
            assert_eq!(timezone_offset(zone, 1_700_000_000), 0, "{zone}");
        }
        // 空值、未知 zone 与含路径穿越的非法 zone 都回退到进程本地偏移。
        let local = local_offset();
        for zone in ["", "Not/AZone", "Asia/../UTC", "/etc/passwd"] {
            assert_eq!(timezone_offset(zone, 1_700_000_000), local, "{zone}");
        }
        assert!(valid_zone_name("Asia/Shanghai"));
        assert!(!valid_zone_name("../etc/passwd"));
        assert!(!valid_zone_name("/etc/passwd"));
    }

    #[test]
    fn local_midnight_utc_applies_offsets_and_dst() {
        let date = NaiveDate::from_ymd_opt(2024, 3, 10).unwrap();
        let at = |day: NaiveDate, hour: u32, minute: u32| day.and_hms_opt(hour, minute, 0).unwrap();

        // UTC 时区：零点就是零点。
        assert_eq!(local_midnight_utc(date, "UTC"), at(date, 0, 0));
        assert_eq!(local_midnight_utc_with(date, |_| 0), at(date, 0, 0));

        // Asia/Shanghai +08:00 → 前一天 16:00 UTC。
        assert_eq!(
            local_midnight_utc_with(date, |_| 28_800),
            at(NaiveDate::from_ymd_opt(2024, 3, 9).unwrap(), 16, 0)
        );
        // Asia/Kathmandu +05:45 → 前一天 18:15 UTC。
        assert_eq!(
            local_midnight_utc_with(date, |_| 20_700),
            at(NaiveDate::from_ymd_opt(2024, 3, 9).unwrap(), 18, 15)
        );

        // America/New_York：3-10 本地零点仍是 EST(-05:00)，3-11 已是 EDT(-04:00)。
        let ny_offset = |timestamp: i64| {
            if (1_710_054_000..1_730_613_600).contains(&timestamp) {
                -14_400
            } else {
                -18_000
            }
        };
        assert_eq!(local_midnight_utc_with(date, ny_offset), at(date, 5, 0));
        let after = NaiveDate::from_ymd_opt(2024, 3, 11).unwrap();
        assert_eq!(local_midnight_utc_with(after, ny_offset), at(after, 4, 0));
    }

    #[test]
    fn qq_host_is_stored_in_canonical_form() {
        let allowed = vec!["api.bot.qq.com".to_string()];
        for input in [
            "HTTPS://API.BOT.QQ.COM",
            "https://api.bot.qq.com/",
            "https://api.bot.qq.com:443",
            "https://API.Bot.QQ.Com:443/",
            "  https://api.bot.qq.com  ",
        ] {
            assert_eq!(
                validate_qq_host(input, &allowed).expect("白名单主机应通过"),
                "https://api.bot.qq.com",
                "{input}"
            );
        }
        // 空值回落到默认域名，同样是规范形式。
        assert_eq!(validate_qq_host("  ", &allowed).unwrap(), qq::DEFAULT_HOST);
        // 非默认端口与白名单外的主机仍然拒绝。
        assert!(validate_qq_host("https://api.bot.qq.com:8443", &allowed).is_err());
        assert!(validate_qq_host("https://evil.example.com", &allowed).is_err());
    }
}
