//! 控制台端点。
//!
//! 入口 [`configure`] 注册路由与鉴权 middleware；各领域实现位于同目录子模块：
//! `channels`（通道与 Webhook 凭据）、`plugins`（内置与自定义插件）、
//! `audit`（审计查询）、`users`（用户与邀请码）、`alerts`（系统告警）、
//! `oauth`（OAuth 提供方）、`settings`（运行期设置）、`stats`（概览统计）。
//!
//! 仅需登录、按 owner 隔离的用户级资源：
//! - `GET/POST   /api/channels`；`PATCH/DELETE /api/channels/{id}`；
//!   `POST /api/channels/{id}/rotate`
//! - `GET  /api/stats`
//!
//! 管理员与所有者共用资源（`/api/admin`）：
//! - `GET  /api/admin/audit?page=&page_size=&action=&actor_user_id=&keyword=&since=&until=`
//! - `GET  /api/admin/users`；`PATCH /api/admin/users/{id}`
//! - `GET/POST   /api/admin/invites`；`DELETE /api/admin/invites/{id}`
//! - `GET  /api/plugins`（登录即可查看元数据，供创建通道使用）；
//!   `GET/PATCH /api/admin/plugins/{plugin_id}`
//! - `GET/POST   /api/admin/custom-plugins`；
//!   `PATCH/DELETE /api/admin/custom-plugins/{slug}`
//! - `GET  /api/admin/alerts`
//!
//! 所有者专属资源（`/api/admin`）：
//! - `GET/POST   /api/admin/oauth-providers`；
//!   `PATCH/DELETE /api/admin/oauth-providers/{id}`
//! - `GET/PATCH  /api/admin/settings`
//! - `POST /api/admin/owner/transfer`
//!
//! 鉴权在路由层完成：用户级作用域挂 [`require_user_mw`]，管理员与所有者共用资源挂
//! [`require_admin_step_up_mw`]，所有者专属资源挂 [`require_owner_step_up_mw`]；
//! GET/HEAD 只校验角色，写操作还要求 step-up。处理器从 [`crate::api::AuthUser`] 读取已认证用户。

use std::collections::HashMap;

use actix_web::HttpRequest;
use actix_web::middleware::from_fn;
use actix_web::web;
use chrono::NaiveDateTime;
use serde_json::Value;

use super::{require_admin_step_up_mw, require_owner_step_up_mw, require_user_mw};

use crate::db::models::User;
use crate::error::AppError;
use crate::services::audit::{self as audit_service, AuditEntry};
use crate::services::runtime_settings::RuntimeSettings;

mod alerts;
mod audit;
mod channels;
mod oauth;
mod plugins;
mod settings;
mod stats;
mod users;

/// 注册控制台路由。
pub fn configure(cfg: &mut web::ServiceConfig) {
    // 用户级资源：仅要求登录，按 owner 在处理器内隔离。
    cfg.service(
        web::scope("/api/channels")
            .app_data(json_config())
            .wrap(from_fn(require_user_mw))
            .service(
                web::resource("")
                    .route(web::get().to(channels::list_channels))
                    .route(web::post().to(channels::create_channel)),
            )
            .service(
                web::resource("/{channel_id}")
                    .route(web::patch().to(channels::patch_channel))
                    .route(web::delete().to(channels::delete_channel)),
            )
            .route(
                "/{channel_id}/rotate",
                web::post().to(channels::rotate_channel),
            ),
    )
    .service(
        web::scope("/api/stats")
            .wrap(from_fn(require_user_mw))
            .route("", web::get().to(stats::get_stats)),
    )
    // 插件元数据登录用户即可读取（新增通道时选择插件）；管理写操作在下方
    // /api/admin 下单独按管理员/所有者或所有者权限校验。
    .service(
        web::scope("/api/plugins")
            .wrap(from_fn(require_user_mw))
            .route("", web::get().to(plugins::list_plugins)),
    );

    // 管理员与所有者共用资源：读取仅要求角色；写操作要求 step-up。
    cfg.service(
        web::scope("/api/admin")
            .app_data(json_config())
            .service(
                web::resource("/plugins")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::get().to(plugins::list_plugins)),
            )
            .service(
                web::resource("/plugins/{plugin_id}")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::patch().to(plugins::patch_plugin)),
            )
            .service(
                web::resource("/custom-plugins")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::get().to(plugins::list_custom_plugins))
                    .route(web::post().to(plugins::create_custom_plugin)),
            )
            .service(
                web::resource("/custom-plugins/{slug}")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::patch().to(plugins::patch_custom_plugin))
                    .route(web::delete().to(plugins::delete_custom_plugin)),
            )
            .service(
                web::resource("/audit")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::get().to(audit::list_audit_logs)),
            )
            .service(
                web::resource("/users")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::get().to(users::list_users)),
            )
            .service(
                web::resource("/users/{user_id}")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::patch().to(users::patch_user))
                    .route(web::delete().to(users::delete_user)),
            )
            .service(
                web::resource("/invites")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::get().to(users::list_invites))
                    .route(web::post().to(users::create_invite)),
            )
            .service(
                web::resource("/invites/{invite_id}")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::delete().to(users::revoke_invite)),
            )
            .service(
                web::resource("/alerts")
                    .wrap(from_fn(require_admin_step_up_mw))
                    .route(web::get().to(alerts::list_alerts)),
            )
            // 所有者专属：系统设置、OAuth2 提供方与所有权转让。
            .service(
                web::resource("/oauth-providers")
                    .wrap(from_fn(require_owner_step_up_mw))
                    .route(web::get().to(oauth::list_oauth_providers))
                    .route(web::post().to(oauth::create_oauth_provider)),
            )
            .service(
                web::resource("/oauth-providers/{provider_id}")
                    .wrap(from_fn(require_owner_step_up_mw))
                    .route(web::patch().to(oauth::patch_oauth_provider))
                    .route(web::delete().to(oauth::delete_oauth_provider)),
            )
            .service(
                web::resource("/settings")
                    .app_data(settings_json_config())
                    .wrap(from_fn(require_owner_step_up_mw))
                    .route(web::get().to(settings::get_settings))
                    .route(web::patch().to(settings::patch_settings)),
            )
            .service(
                web::resource("/owner/transfer")
                    .wrap(from_fn(require_owner_step_up_mw))
                    .route(web::post().to(users::transfer_ownership)),
            ),
    );
}

fn default_true() -> bool {
    true
}

/// JSON 解析配置：错误映射复用 [`crate::error::json_payload_error`]。
fn json_config() -> web::JsonConfig {
    web::JsonConfig::default()
        // 管理端配置有明确字段上限，128 KiB 足够覆盖批量填写（与认证端 64 KiB 不同）。
        .limit(128 * 1024)
        .error_handler(|err, _req| crate::error::json_payload_error(err).into())
}

/// 系统设置 PATCH 的解析错误统一为 400：设置接口把请求体格式问题视为业务校验失败。
fn settings_json_config() -> web::JsonConfig {
    web::JsonConfig::default()
        .limit(128 * 1024)
        .error_handler(|_err, _req| AppError::bad_request("请求体必须是 JSON 对象").into())
}

// ----------------------------------------------------------------------- 通用

/// 解析查询参数；同名参数取最后一个（与 Starlette 的 `.get` 一致）。
pub(super) fn query_params(req: &HttpRequest) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(req.query_string().as_bytes()) {
        params.insert(key.into_owned(), value.into_owned());
    }
    params
}

/// 读取查询参数中的整数；缺失时使用默认值。
pub(super) fn parse_query_int(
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

/// 按字符数校验长度上限。
pub(crate) fn ensure_max_length(label: &str, value: &str, max: usize) -> Result<(), AppError> {
    if value.chars().count() > max {
        return Err(AppError::validation(format!("{label}最长 {max} 个字符")));
    }
    Ok(())
}

/// 必填字段的最小长度。
pub(crate) fn ensure_min_length(label: &str, value: &str, min: usize) -> Result<(), AppError> {
    if value.chars().count() < min {
        return Err(AppError::validation(format!("{label}至少 {min} 个字符")));
    }
    Ok(())
}

/// 可选字段的字符数区间；`None` 表示本次不更新。
pub(crate) fn ensure_optional_length(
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

/// 业务事务提交后 best-effort 写入审计记录。
pub(crate) async fn audit_best_effort(
    pool: &sqlx::MySqlPool,
    actor: &User,
    action: &str,
    target_type: &str,
    target_id: Option<String>,
    detail: Option<Value>,
    ip: Option<&str>,
) {
    audit_service::record_audit_best_effort(
        pool,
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
pub(crate) fn isoformat(value: NaiveDateTime) -> String {
    if value.and_utc().timestamp_subsec_micros() == 0 {
        value.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        value.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

pub(crate) fn isoformat_opt(value: Option<NaiveDateTime>) -> Value {
    value.map_or(Value::Null, |value| Value::String(isoformat(value)))
}

/// 生成 Webhook 地址前缀：只使用运行期 `public_base_url`。
///
/// 未配置时返回空前缀（前端展示的是 `/webhook/...` 相对路径），不回退信任请求
/// 的 Host 头：反向代理场景下 Host 可由客户端伪造，拼出的地址可能指向攻击者的
/// 主机，导致凭据被投递到错误位置。
pub(crate) fn webhook_base(_req: &HttpRequest, settings: &RuntimeSettings) -> String {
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
pub(crate) const WEBHOOK_TOKEN_PLACEHOLDER: &str = "{token}";
