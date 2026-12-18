//! 投递中心与 delivery 记录 API。
//!
//! 账号、接收人、绑定与微信登录的生命周期由 `services::delivery::identity`
//! 统一处理；这里只做请求解析、响应映射与投递记录查询。所有响应中的敏感
//! 凭据只返回掩码。

use std::collections::{HashMap, HashSet};

use actix_web::middleware::from_fn;
use actix_web::{HttpRequest, HttpResponse, web};
use chrono::{NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{AuthUser, require_super_admin_mw, require_user_mw};

use crate::db::models::{
    ACCOUNT_PROVIDER_QQ, ACCOUNT_PROVIDER_WECHAT_ILINK, BIND_STATUS_PENDING, Delivery, User,
};
use crate::db::queries;
use crate::error::{AppError, json_payload_error};
use crate::services::audit::{self, AuditEntry};
use crate::services::delivery::domain::{
    ChannelMode, ChannelSnapshot, DeliveryStatus, LegRole, PlanError, Provider, RetryError,
    TargetResultSnapshot, TargetStatus, plan_retry,
};
use crate::services::delivery::identity::{
    self, AccountDetails, BindingDetails, IdentityActor, RecipientDetails, WechatLoginDetails,
};
use crate::services::delivery::retry_request_id;
use crate::services::users;
use crate::state::AppState;

/// 注册投递中心路由。
pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/api/delivery-accounts")
            .app_data(json_config())
            .wrap(from_fn(require_user_mw))
            .service(
                web::resource("")
                    .route(web::get().to(list_delivery_accounts))
                    .route(web::post().to(create_delivery_account)),
            )
            .service(
                web::resource("/{account_id}")
                    .route(web::patch().to(patch_delivery_account))
                    .route(web::delete().to(delete_delivery_account)),
            )
            .service(
                web::resource("/{account_id}/wechat-login")
                    .route(web::post().to(start_wechat_login)),
            ),
    )
    .service(
        web::scope("/api/wechat-login-sessions")
            .app_data(json_config())
            .wrap(from_fn(require_user_mw))
            .service(web::resource("/{session_id}").route(web::get().to(get_wechat_login)))
            .service(
                web::resource("/{session_id}/verify-code")
                    .route(web::post().to(submit_wechat_verify_code)),
            )
            .service(
                web::resource("/{session_id}/confirm-owner-change")
                    .route(web::post().to(confirm_wechat_owner_change)),
            ),
    )
    .service(
        web::scope("/api/recipients")
            .app_data(json_config())
            .wrap(from_fn(require_user_mw))
            .service(
                web::resource("")
                    .route(web::get().to(list_recipients))
                    .route(web::post().to(create_recipient)),
            )
            .service(
                web::resource("/{recipient_id}")
                    .route(web::patch().to(patch_recipient))
                    .route(web::delete().to(delete_recipient)),
            )
            .service(
                web::resource("/{recipient_id}/bindings/{provider}")
                    .route(web::post().to(create_binding_session)),
            )
            .service(
                web::resource("/{recipient_id}/bindings/{provider}/{account_id}")
                    .route(web::patch().to(patch_binding_keepalive))
                    .route(web::delete().to(delete_binding)),
            )
            .service(
                web::resource("/{recipient_id}/binding-sessions/{session_id}")
                    .route(web::get().to(get_binding_session)),
            ),
    )
    .service(
        web::scope("/api/deliveries")
            .wrap(from_fn(require_user_mw))
            .route("", web::get().to(list_deliveries))
            .route("/{delivery_id}", web::get().to(get_delivery))
            .route("/{delivery_id}/retry", web::post().to(retry_delivery)),
    )
    // 必须在通用 `/api/admin` 作用域之前注册更具体的前缀。
    .service(
        web::scope("/api/admin/alerts")
            .wrap(from_fn(require_super_admin_mw))
            .route("", web::get().to(list_alerts)),
    );
}

fn json_config() -> web::JsonConfig {
    web::JsonConfig::default()
        // 投递中心与管理端统一上限 128 KiB，避免单个 JSON 请求占用过量内存。
        .limit(128 * 1024)
        .error_handler(|err, _| json_payload_error(err).into())
}

// --------------------------------------------------------------------- 请求体

#[derive(Debug, Deserialize)]
struct DeliveryAccountIn {
    name: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    qq_appid: Option<String>,
    #[serde(default)]
    qq_app_secret: Option<String>,
    #[serde(default)]
    qq_host: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeliveryAccountPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    qq_appid: Option<String>,
    #[serde(default)]
    qq_app_secret: Option<String>,
    #[serde(default)]
    qq_host: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecipientIn {
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct RecipientPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct BindingSessionIn {
    delivery_account_id: i64,
}

#[derive(Debug, Deserialize)]
struct VerifyCodeIn {
    verify_code: String,
}

#[derive(Debug, Deserialize, Default)]
struct RetryIn {
    #[serde(default)]
    retry_idempotency_key: Option<String>,
}

// --------------------------------------------------------------------- 视图

#[derive(Debug, Serialize)]
struct DeliveryAccountView {
    id: i64,
    owner_user_id: i64,
    owner_email: String,
    owner_name: String,
    name: String,
    provider: String,
    enabled: bool,
    status: String,
    login_status: Option<String>,
    qq_appid: Option<String>,
    qq_app_secret_masked: Option<String>,
    has_secret: bool,
    qq_host: Option<String>,
    ilink_bot_id: Option<String>,
    ilink_user_id_masked: Option<String>,
    base_url: Option<String>,
    poller_status: Option<String>,
    last_poll_at: Option<String>,
    last_success_poll_at: Option<String>,
    login_expired_at: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct RecipientBindingView {
    id: i64,
    provider: String,
    delivery_account_id: i64,
    delivery_account_name: Option<String>,
    platform_user_id_masked: Option<String>,
    user_id_masked: Option<String>,
    openid_masked: Option<String>,
    status: Option<String>,
    token_state: Option<String>,
    context_captured_at: Option<String>,
    context_expires_at: Option<String>,
    keepalive_enabled: Option<bool>,
    bound_at: Option<String>,
    created_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BindingKeepaliveRequest {
    keepalive_enabled: bool,
}

#[derive(Debug, Serialize)]
struct RecipientView {
    id: i64,
    owner_user_id: i64,
    owner_email: String,
    owner_name: String,
    name: String,
    enabled: bool,
    bindings: Vec<RecipientBindingView>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct BindingSessionView {
    id: i64,
    recipient_id: i64,
    provider: String,
    delivery_account_id: i64,
    status: String,
    code: Option<String>,
    url: Option<String>,
    expires_at: Option<String>,
    failure_count: i32,
    binding: Option<RecipientBindingView>,
    platform_user_id_masked: Option<String>,
    message: Option<String>,
}

#[derive(Debug, Serialize)]
struct WechatLoginView {
    id: i64,
    delivery_account_id: Option<i64>,
    status: String,
    qrcode_url: Option<String>,
    qrcode: Option<String>,
    redirect_host: Option<String>,
    message: Option<String>,
    expires_at: Option<String>,
    account: Option<DeliveryAccountView>,
}

#[derive(Debug, Serialize)]
struct DeliverySummaryView {
    id: i64,
    request_id: String,
    owner_user_id: i64,
    owner_email: Option<String>,
    owner_name: Option<String>,
    hook_type: String,
    push_source: String,
    mode: String,
    status: String,
    primary_provider: Option<String>,
    targets_total: i32,
    delivered_count: i32,
    unconfirmed_count: i32,
    failed_count: i32,
    content_preview: Option<String>,
    content_len: i32,
    retry_of_delivery_id: Option<i64>,
    created_at: Option<String>,
    finished_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct DeliveryPageView {
    total: i64,
    page: i64,
    page_size: i64,
    items: Vec<DeliverySummaryView>,
}

// --------------------------------------------------------------------- 账号

async fn list_delivery_accounts(
    actor: AuthUser,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let items: Vec<DeliveryAccountView> = identity::list_accounts(&state, &actor.0)
        .await?
        .iter()
        .map(account_view)
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

async fn create_delivery_account(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<DeliveryAccountIn>,
) -> Result<HttpResponse, AppError> {
    let data = body.into_inner();
    let ip = state.client_ip(&req);
    let details = identity::create_account(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        identity::NewAccount {
            name: &data.name,
            provider: data.provider.as_deref(),
            enabled: data.enabled,
            qq_appid: data.qq_appid.as_deref(),
            qq_app_secret: data.qq_app_secret.as_deref(),
            qq_host: data.qq_host.as_deref(),
        },
    )
    .await?;
    Ok(HttpResponse::Created().json(account_view(&details)))
}

async fn patch_delivery_account(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<DeliveryAccountPatch>,
) -> Result<HttpResponse, AppError> {
    let data = body.into_inner();
    let ip = state.client_ip(&req);
    let details = identity::update_account(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        path.into_inner(),
        identity::AccountPatch {
            name: data.name.as_deref(),
            enabled: data.enabled,
            qq_appid: data.qq_appid.as_deref(),
            qq_app_secret: data.qq_app_secret.as_deref(),
            qq_host: data.qq_host.as_deref(),
        },
    )
    .await?;
    Ok(HttpResponse::Ok().json(account_view(&details)))
}

async fn delete_delivery_account(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let ip = state.client_ip(&req);
    identity::delete_account(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        path.into_inner(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

fn account_view(details: &AccountDetails) -> DeliveryAccountView {
    DeliveryAccountView {
        id: details.account.id,
        owner_user_id: details.account.owner_user_id,
        owner_email: details.owner_email.clone(),
        owner_name: details.owner_name.clone(),
        name: details.account.name.clone(),
        provider: details.account.provider.clone(),
        enabled: details.account.enabled,
        status: details.status.clone(),
        login_status: details.login_status.clone(),
        qq_appid: details.qq_appid.clone(),
        qq_app_secret_masked: details.qq_app_secret_masked.clone(),
        has_secret: details.has_secret,
        qq_host: details.qq_host.clone(),
        ilink_bot_id: details.ilink_bot_id.clone(),
        ilink_user_id_masked: details.ilink_user_id_masked.clone(),
        base_url: details.base_url.clone(),
        poller_status: details.poller_status.clone(),
        last_poll_at: details.last_poll_at.map(isoformat),
        last_success_poll_at: details.last_success_poll_at.map(isoformat),
        login_expired_at: details.login_expired_at.map(isoformat),
        created_at: Some(isoformat(details.account.created_at)),
        updated_at: Some(isoformat(details.updated_at)),
    }
}

// ------------------------------------------------------------------ 微信登录

async fn start_wechat_login(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let ip = state.client_ip(&req);
    let details = identity::start_wechat_login(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        path.into_inner(),
    )
    .await?;
    Ok(HttpResponse::Created().json(wechat_login_view(&details)))
}

async fn get_wechat_login(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let details = identity::get_wechat_login(&state, &actor.0, path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(wechat_login_view(&details)))
}

async fn submit_wechat_verify_code(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<VerifyCodeIn>,
) -> Result<HttpResponse, AppError> {
    let details =
        identity::submit_wechat_verify_code(&state, &actor.0, path.into_inner(), &body.verify_code)
            .await?;
    Ok(HttpResponse::Ok().json(wechat_login_view(&details)))
}

async fn confirm_wechat_owner_change(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let details =
        identity::confirm_wechat_owner_change(&state, &actor.0, path.into_inner()).await?;
    Ok(HttpResponse::Ok().json(wechat_login_view(&details)))
}

fn wechat_login_view(details: &WechatLoginDetails) -> WechatLoginView {
    let session = &details.session;
    let redirect_host = session.base_url.as_deref().and_then(|value| {
        url::Url::parse(value)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
    });
    WechatLoginView {
        id: session.id,
        delivery_account_id: session.delivery_account_id,
        status: session.status.clone(),
        qrcode_url: session.qrcode_url.clone(),
        qrcode: Some(session.qrcode.clone()).filter(|value| !value.is_empty()),
        redirect_host,
        message: session.last_error_message.clone(),
        expires_at: Some(isoformat(session.expires_at)),
        account: details.account.as_ref().map(account_view),
    }
}

// ------------------------------------------------------------------ 接收人

async fn list_recipients(
    actor: AuthUser,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let items: Vec<RecipientView> = identity::list_recipients(&state, &actor.0)
        .await?
        .iter()
        .map(recipient_view)
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

async fn create_recipient(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<RecipientIn>,
) -> Result<HttpResponse, AppError> {
    let data = body.into_inner();
    let ip = state.client_ip(&req);
    let details = identity::create_recipient(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        &data.name,
        data.enabled,
    )
    .await?;
    Ok(HttpResponse::Created().json(recipient_view(&details)))
}

async fn patch_recipient(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<RecipientPatch>,
) -> Result<HttpResponse, AppError> {
    let data = body.into_inner();
    let ip = state.client_ip(&req);
    let details = identity::update_recipient(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        path.into_inner(),
        data.name.as_deref(),
        data.enabled,
    )
    .await?;
    Ok(HttpResponse::Ok().json(recipient_view(&details)))
}

async fn delete_recipient(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let ip = state.client_ip(&req);
    identity::delete_recipient(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        path.into_inner(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

fn recipient_view(details: &RecipientDetails) -> RecipientView {
    RecipientView {
        id: details.recipient.id,
        owner_user_id: details.recipient.owner_user_id,
        owner_email: details.owner_email.clone(),
        owner_name: details.owner_name.clone(),
        name: details.recipient.name.clone(),
        enabled: details.recipient.enabled,
        bindings: details.bindings.iter().map(binding_view).collect(),
        created_at: Some(isoformat(details.recipient.created_at)),
        updated_at: Some(isoformat(details.recipient.updated_at)),
    }
}

fn binding_view(details: &BindingDetails) -> RecipientBindingView {
    let binding = &details.binding;
    let masked = details.platform_user_id_masked.clone();
    RecipientBindingView {
        id: binding.id,
        provider: display_binding_provider(&binding.provider).to_string(),
        delivery_account_id: binding.delivery_account_id,
        delivery_account_name: details.account_name.clone(),
        platform_user_id_masked: Some(masked.clone()),
        user_id_masked: (binding.provider == ACCOUNT_PROVIDER_WECHAT_ILINK)
            .then_some(masked.clone()),
        openid_masked: (binding.provider == ACCOUNT_PROVIDER_QQ).then_some(masked),
        status: details.token_state.map(str::to_string),
        token_state: details.token_state.map(str::to_string),
        context_captured_at: binding.context_token_captured_at.map(isoformat),
        context_expires_at: details.context_expires_at.map(isoformat),
        keepalive_enabled: (binding.provider == ACCOUNT_PROVIDER_WECHAT_ILINK)
            .then_some(binding.keepalive_enabled),
        bound_at: Some(isoformat(binding.created_at)),
        created_at: Some(isoformat(binding.created_at)),
    }
}

// ------------------------------------------------------------------ 绑定

async fn create_binding_session(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<(i64, String)>,
    body: web::Json<BindingSessionIn>,
) -> Result<HttpResponse, AppError> {
    let (recipient_id, provider) = path.into_inner();
    let ip = state.client_ip(&req);
    let issued = identity::create_binding_session(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        recipient_id,
        &provider,
        body.delivery_account_id,
    )
    .await?;
    Ok(HttpResponse::Created().json(BindingSessionView {
        id: issued.session_id,
        recipient_id: issued.recipient_id,
        provider: display_binding_provider(issued.provider).to_string(),
        delivery_account_id: issued.delivery_account_id,
        status: BIND_STATUS_PENDING.to_string(),
        code: Some(issued.code),
        url: issued.url,
        expires_at: Some(isoformat(issued.expires_at)),
        failure_count: 0,
        binding: None,
        platform_user_id_masked: None,
        message: Some(if issued.provider == ACCOUNT_PROVIDER_QQ {
            "请使用 QQ 扫码添加机器人，或在单聊中发送绑定码".to_string()
        } else {
            "请使用目标微信私聊机器人并发送绑定码".to_string()
        }),
    }))
}

async fn get_binding_session(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<(i64, i64)>,
) -> Result<HttpResponse, AppError> {
    let (recipient_id, session_id) = path.into_inner();
    let details = identity::get_binding_session(&state, &actor.0, recipient_id, session_id).await?;
    let binding = details.binding.as_ref().map(binding_view);
    let message = match details.session.status.as_str() {
        "conflict" => Some("该平台账号已绑定其他接收人".to_string()),
        "blocked" => Some("绑定失败次数过多或链接不可用".to_string()),
        "invalidated" => Some("绑定失败次数过多，请重新生成绑定码".to_string()),
        "expired" => Some("绑定会话已过期".to_string()),
        _ => None,
    };
    Ok(HttpResponse::Ok().json(BindingSessionView {
        id: details.session.id,
        recipient_id: details.session.recipient_id,
        provider: display_binding_provider(&details.session.provider).to_string(),
        delivery_account_id: details.session.delivery_account_id,
        status: details.session.status,
        code: None,
        url: None,
        expires_at: Some(isoformat(details.session.expires_at)),
        failure_count: details.session.attempts,
        platform_user_id_masked: details.platform_user_id_masked,
        binding,
        message,
    }))
}

async fn delete_binding(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<(i64, String, i64)>,
) -> Result<HttpResponse, AppError> {
    let (recipient_id, provider, account_id) = path.into_inner();
    let ip = state.client_ip(&req);
    identity::delete_binding(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        recipient_id,
        &provider,
        account_id,
    )
    .await?;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

async fn patch_binding_keepalive(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<(i64, String, i64)>,
    body: web::Json<BindingKeepaliveRequest>,
) -> Result<HttpResponse, AppError> {
    let (recipient_id, provider, account_id) = path.into_inner();
    let ip = state.client_ip(&req);
    let details = identity::update_binding_keepalive(
        &state,
        IdentityActor {
            user: &actor.0,
            ip: ip.as_deref(),
        },
        recipient_id,
        &provider,
        account_id,
        body.keepalive_enabled,
    )
    .await?;
    Ok(HttpResponse::Ok().json(binding_view(&details)))
}

// ------------------------------------------------------------------ delivery

async fn list_deliveries(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let params = query_params(&req);
    let page = query_i64(&params, "page", 1)?;
    let page_size = query_i64(&params, "page_size", 20)?;
    let page = page.clamp(1, queries::MAX_PAGE);
    let (page_size, offset) = queries::normalize_pagination(page, page_size);
    let owner = if users::is_super_admin(&actor) {
        None
    } else {
        Some(actor.id)
    };
    let hook_type = params
        .get("hook_type")
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    let status = params
        .get("status")
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    let keyword = params
        .get("keyword")
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    let filter = queries::deliveries::DeliveryFilter {
        owner_user_id: owner,
        hook_type,
        status,
        keyword,
    };
    let total = queries::deliveries::count(&state.pool, &filter).await?;
    let rows = queries::deliveries::list(&state.pool, &filter, page_size, offset).await?;
    let mut owner_labels: HashMap<i64, (String, String)> = HashMap::new();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let (email, name) = match owner_labels.get(&row.owner_user_id) {
            Some((email, name)) => (Some(email.clone()), Some(name.clone())),
            None => match queries::users::find_by_id(&state.pool, row.owner_user_id).await? {
                Some(user) => {
                    owner_labels.insert(user.id, (user.email.clone(), user.name.clone()));
                    (Some(user.email), Some(user.name))
                }
                None => (None, None),
            },
        };
        items.push(delivery_summary(&row, email, name));
    }
    Ok(HttpResponse::Ok().json(DeliveryPageView {
        total,
        page,
        page_size,
        items,
    }))
}

async fn get_delivery(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let delivery = owned_delivery(&state, &actor, path.into_inner()).await?;
    let (email, owner_name) = owner_labels(&state, delivery.owner_user_id).await?;
    let summary = delivery_summary(&delivery, Some(email), Some(owner_name));
    let legs = queries::delivery_legs::list_detail_for_delivery(&state.pool, delivery.id).await?;
    let targets =
        queries::delivery_leg_targets::list_detail_for_delivery(&state.pool, delivery.id).await?;
    let now = Utc::now().naive_utc();
    let target_items: Vec<Value> = targets
        .into_iter()
        .map(|(target, provider, recipient_name, pending_expires_at)| {
            let pending_expires_at = pending_expires_at.filter(|expires_at| *expires_at > now);
            json!({
                "id": target.id,
                "delivery_leg_id": target.delivery_leg_id,
                "recipient_id": target.recipient_id,
                "recipient_name": recipient_name,
                "target_kind": target.target_kind,
                "target_label": target.target_label,
                "provider": display_channel_provider(&provider),
                "status": target.status,
                "error_code": target.error_code,
                "error_message": target.error_message,
                "cancel_reason": target.cancel_reason,
                "pending_expires_at": isoformat_opt(pending_expires_at),
                "created_at": isoformat(target.created_at),
                "finished_at": isoformat_opt(target.completed_at),
            })
        })
        .collect();
    let leg_items: Vec<Value> = legs
        .into_iter()
        .map(|(leg, account_name)| {
            json!({
                "id": leg.id,
                "provider": leg.provider,
                "role": leg_role(&delivery.mode, &leg.leg_role),
                "delivery_account_id": leg.delivery_account_id,
                "delivery_account_name": account_name,
                "status": leg.status,
                "dispatch_state": leg.dispatch_state,
                "error_code": leg.error_code,
                "error_message": leg.error_message,
                "duration_ms": duration_ms(leg.started_at, leg.completed_at),
                "created_at": isoformat(leg.created_at),
                "finished_at": isoformat_opt(leg.completed_at),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(json!({
        "id": summary.id,
        "request_id": summary.request_id,
        "owner_user_id": summary.owner_user_id,
        "owner_email": summary.owner_email,
        "owner_name": summary.owner_name,
        "hook_type": summary.hook_type,
        "push_source": summary.push_source,
        "mode": summary.mode,
        "status": summary.status,
        "primary_provider": summary.primary_provider,
        "targets_total": summary.targets_total,
        "delivered_count": summary.delivered_count,
        "unconfirmed_count": summary.unconfirmed_count,
        "failed_count": summary.failed_count,
        "content_preview": summary.content_preview,
        "content_len": summary.content_len,
        "retry_of_delivery_id": summary.retry_of_delivery_id,
        "created_at": summary.created_at,
        "finished_at": summary.finished_at,
        "legs": leg_items,
        "targets": target_items,
        "content": delivery.content_text,
        "rendered_content": delivery.content_text,
    })))
}

async fn retry_delivery(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: Option<web::Json<RetryIn>>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let source = owned_delivery(&state, &actor, path.into_inner()).await?;
    if !matches!(source.status.as_str(), "partial" | "failed" | "expired") {
        return Err(AppError::conflict(
            "只有部分送达、失败或过期的 delivery 可以重试",
        ));
    }
    if source.mode == "parallel" {
        return Err(AppError::conflict(
            "历史并行 delivery 不支持重试，请先迁移原通道",
        ));
    }
    let idempotency_key = body
        .and_then(|body| body.into_inner().retry_idempotency_key)
        .or_else(|| header_value(&req, "x-idempotency-key"))
        .or_else(|| header_value(&req, "idempotency-key"))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| format!("source-{}", source.id));
    if idempotency_key.chars().count() > 128 {
        return Err(AppError::validation("重试幂等键最长 128 个字符"));
    }
    let request_id = retry_request_id(source.id, &idempotency_key);
    if let Some(existing) =
        queries::deliveries::find_by_request_id(&state.pool, &request_id).await?
    {
        return Ok(HttpResponse::Ok().json(json!({
            "id": existing.id,
            "request_id": existing.request_id,
            "retry_of_delivery_id": existing.retry_of_delivery_id,
            "idempotent": true,
        })));
    }

    let source_targets =
        queries::delivery_leg_targets::list_detail_for_delivery(&state.pool, source.id).await?;
    let source_legs = queries::delivery_legs::list_for_delivery(&state.pool, source.id).await?;
    let leg_roles: HashMap<i64, (Provider, LegRole)> = source_legs
        .iter()
        .filter_map(|leg| {
            let provider = leg.provider.parse::<Provider>().ok()?;
            let role = if leg.leg_role == LegRole::Fallback.as_str() {
                LegRole::Fallback
            } else {
                LegRole::Primary
            };
            Some((leg.id, (provider, role)))
        })
        .collect();
    let target_results: Vec<TargetResultSnapshot> = source_targets
        .iter()
        .filter_map(|(target, provider, _, _)| {
            let provider = provider.parse::<Provider>().ok()?;
            let (_, leg_role) = leg_roles.get(&target.delivery_leg_id)?;
            let status = match target.status.as_str() {
                "pending" => TargetStatus::Pending,
                "running" => TargetStatus::Running,
                "delivered" => TargetStatus::Delivered,
                "delivered_unconfirmed" => TargetStatus::DeliveredUnconfirmed,
                "cancelled" => TargetStatus::Cancelled,
                "expired" => TargetStatus::Expired,
                _ => TargetStatus::Failed,
            };
            Some(TargetResultSnapshot {
                target_id: target.id,
                logical_target_id: target.channel_target_id.unwrap_or(target.id),
                provider,
                leg_role: *leg_role,
                status,
                context_expired: target.status == "pending"
                    && target.error_code.as_deref() == Some("-2"),
            })
        })
        .collect();
    let source_status = match source.status.as_str() {
        "partial" => DeliveryStatus::Partial,
        "failed" => DeliveryStatus::Failed,
        "expired" => DeliveryStatus::Expired,
        other => {
            return Err(AppError::Internal(format!(
                "重试来源处于未预期状态：{other}"
            )));
        }
    };
    // 重试只依赖源 delivery 的模式标记与 target 结果；不复用当前通道实时配置，
    // 避免通道在 delivery 创建后被修改时改变重试规划。
    let retry_scope = ChannelSnapshot {
        channel_id: source.channel_id.unwrap_or_default(),
        owner_user_id: source.owner_user_id,
        mode: ChannelMode::Single,
        legacy_parallel: source.mode == "parallel",
        primary_provider: None,
        accounts: Vec::new(),
        recipients: Vec::new(),
        targets: Vec::new(),
        bindings: Vec::new(),
    };
    let selection = match plan_retry(&retry_scope, source_status, &target_results) {
        Ok(selection) => selection,
        Err(RetryError::Plan(PlanError::ParallelModeRemoved)) => {
            return Err(AppError::conflict(
                "历史并行 delivery 不支持重试，请先迁移原通道",
            ));
        }
        Err(RetryError::NotRetryable(_)) => {
            return Err(AppError::conflict(
                "只有部分送达、失败或过期的 delivery 可以重试",
            ));
        }
        Err(RetryError::NothingToRetry) => {
            return Err(AppError::conflict(
                "该 delivery 没有失败或过期的 target 可重试",
            ));
        }
        Err(RetryError::Plan(error)) => {
            return Err(AppError::conflict(format!("重试规划失败：{error}")));
        }
    };
    let selected: HashSet<i64> = selection.source_target_ids.into_iter().collect();
    let retryable: Vec<_> = source_targets
        .into_iter()
        .filter(|(target, _, _, _)| selected.contains(&target.id))
        .collect();
    if retryable.is_empty() {
        return Err(AppError::conflict(
            "该 delivery 没有失败或过期的 target 可重试",
        ));
    }
    let retry_logical_count: HashSet<i64> = retryable
        .iter()
        .map(|(target, _, _, _)| target.channel_target_id.unwrap_or(target.id))
        .collect();
    let total_targets = retry_logical_count.len() as i32;
    let source_content = source
        .content_text
        .as_deref()
        .ok_or_else(|| AppError::conflict("来源正文已清理，无法重试"))?;
    let fallback_snapshot =
        queries::deliveries::find_fallback_snapshot(&state.pool, source.id).await?;
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    let new_delivery = queries::deliveries::NewDelivery {
        owner_user_id: source.owner_user_id,
        channel_id: source.channel_id,
        request_id: &request_id,
        provider_delivery_id: None,
        provider_delivery_hash: None,
        retry_of_delivery_id: Some(source.id),
        mode: &source.mode,
        primary_provider: source.primary_provider.as_deref(),
        fallback_snapshot: fallback_snapshot.as_ref(),
        hook_type: &source.hook_type,
        push_source: &source.push_source,
        source_msgtype: &source.source_msgtype,
        payload: source.payload.as_ref(),
        content_text: source_content,
        content_msg_type: source.content_msg_type,
        content_markdown: source.content_markdown.as_deref(),
        content_len: source.content_len,
        total_targets,
        created_at: now,
        updated_at: now,
    };
    let delivery_id = match queries::deliveries::insert(&mut *tx, &new_delivery).await {
        Ok(id) => id,
        Err(error)
            if error
                .as_database_error()
                .is_some_and(|err| err.is_unique_violation()) =>
        {
            tx.rollback().await.ok();
            let existing =
                queries::deliveries::find_by_request_id(&state.pool, &request_id).await?;
            return match existing {
                Some(existing) => Ok(HttpResponse::Ok().json(json!({
                    "id": existing.id,
                    "request_id": existing.request_id,
                    "retry_of_delivery_id": existing.retry_of_delivery_id,
                    "idempotent": true,
                }))),
                None => Err(AppError::conflict("重试请求冲突，请重试")),
            };
        }
        Err(error) => return Err(error.into()),
    };
    let mut legs: HashMap<i64, i64> = HashMap::new();
    for (target, provider, _, _) in &retryable {
        let source_leg = queries::delivery_legs::find_by_id(&mut *tx, target.delivery_leg_id)
            .await?
            .ok_or_else(|| AppError::Internal("重试来源 leg 不存在".to_string()))?;
        let new_leg_id = match legs.get(&source_leg.id) {
            Some(id) => *id,
            None => {
                let leg_id = queries::delivery_legs::insert(
                    &mut *tx,
                    &queries::delivery_legs::NewDeliveryLeg {
                        delivery_id,
                        owner_user_id: source.owner_user_id,
                        provider,
                        delivery_account_id: Some(
                            source_leg
                                .delivery_account_id
                                .ok_or_else(|| AppError::conflict("来源账号已删除，无法重试"))?,
                        ),
                        leg_role: &source_leg.leg_role,
                        target_count: 0,
                        status: "pending",
                        created_at: now,
                    },
                )
                .await?;
                legs.insert(source_leg.id, leg_id);
                leg_id
            }
        };
        queries::delivery_leg_targets::insert(
            &mut *tx,
            &queries::delivery_leg_targets::NewDeliveryLegTarget {
                delivery_id,
                delivery_leg_id: new_leg_id,
                channel_target_id: target.channel_target_id,
                recipient_id: target.recipient_id,
                recipient_binding_id: target.recipient_binding_id,
                target_kind: &target.target_kind,
                platform_target: target.platform_target.as_deref(),
                target_hash: &target.target_hash,
                target_label: &target.target_label,
                created_at: now,
            },
        )
        .await?;
    }
    sqlx::query(
        "UPDATE delivery_legs l SET \
         target_count = (SELECT COUNT(*) FROM delivery_leg_targets t WHERE t.delivery_leg_id = l.id), \
         pending_targets = (SELECT COUNT(*) FROM delivery_leg_targets t \
                            WHERE t.delivery_leg_id = l.id AND t.status = 'pending'), \
         updated_at = ? \
         WHERE l.delivery_id = ?",
    )
    .bind(now)
    .bind(delivery_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "delivery.retry",
        "delivery",
        Some(source.id.to_string()),
        Some(json!({"retry_delivery_id": delivery_id, "target_count": total_targets})),
        state.client_ip(&req).as_deref(),
    )
    .await;
    let rendered = crate::services::delivery::job::RenderedLegContent {
        msg_type: source.content_msg_type,
        content: source_content.to_string(),
        markdown: source.content_markdown.clone(),
    };
    for leg_id in legs.values() {
        if let Err(error) = crate::services::delivery::queue_ops::dispatch_leg(
            &state,
            delivery_id,
            *leg_id,
            rendered.clone(),
        )
        .await
        {
            tracing::warn!(
                error = %error,
                delivery_id,
                leg_id = *leg_id,
                "重试 delivery 首次入队失败，等待维护补派"
            );
        }
    }
    Ok(HttpResponse::Created().json(json!({
        "id": delivery_id,
        "request_id": request_id,
        "retry_of_delivery_id": source.id,
        "idempotent": false,
    })))
}

fn delivery_summary(
    row: &Delivery,
    email: Option<String>,
    name: Option<String>,
) -> DeliverySummaryView {
    let preview = row.content_text.as_deref().map(|text| {
        let mut preview: String = text.chars().take(200).collect();
        if text.chars().count() > 200 {
            preview.push('…');
        }
        preview
    });
    DeliverySummaryView {
        id: row.id,
        request_id: row.request_id.clone(),
        owner_user_id: row.owner_user_id,
        owner_email: email,
        owner_name: name,
        hook_type: row.hook_type.clone(),
        push_source: row.push_source.clone(),
        mode: row.mode.clone(),
        status: row.status.clone(),
        primary_provider: row.primary_provider.clone(),
        targets_total: row.total_targets,
        delivered_count: row.delivered_targets,
        unconfirmed_count: row.unconfirmed_targets,
        failed_count: row.failed_targets,
        content_preview: preview,
        content_len: row.content_len,
        retry_of_delivery_id: row.retry_of_delivery_id,
        created_at: Some(isoformat(row.created_at)),
        finished_at: row.completed_at.map(isoformat),
    }
}

fn leg_role(mode: &str, role: &str) -> String {
    if mode == "single" && role == "primary" {
        "single".to_string()
    } else if mode == "parallel" {
        // 历史并行 delivery 时间线的只读兼容映射。
        "parallel".to_string()
    } else {
        role.to_string()
    }
}

fn duration_ms(started_at: Option<NaiveDateTime>, completed_at: Option<NaiveDateTime>) -> f64 {
    match (started_at, completed_at) {
        (Some(start), Some(end)) => (end - start).num_milliseconds().max(0) as f64,
        _ => 0.0,
    }
}

// -------------------------------------------------------------- 运维告警

async fn list_alerts(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let rows = queries::system_alerts::list_recent(&state.pool, 100).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "level": row.severity,
                "kind": row.alert_type,
                "title": row.title,
                "message": row.body,
                "status": match row.status.as_str() {
                    "firing" => "active",
                    "resolved" => "recovered",
                    other => other,
                },
                "count": 1,
                "created_at": isoformat(row.first_seen_at),
                "updated_at": isoformat(row.updated_at),
                "recovered_at": isoformat_opt(row.resolved_at),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

// ------------------------------------------------------------------ 辅助

fn default_true() -> bool {
    true
}

async fn owned_delivery(
    state: &AppState,
    actor: &User,
    delivery_id: i64,
) -> Result<Delivery, AppError> {
    let Some(delivery) = queries::deliveries::find_by_id(&state.pool, delivery_id).await? else {
        return Err(AppError::not_found("投递记录不存在"));
    };
    if delivery.owner_user_id != actor.id && !users::is_super_admin(actor) {
        return Err(AppError::not_found("投递记录不存在"));
    }
    Ok(delivery)
}

async fn owner_labels(state: &AppState, user_id: i64) -> Result<(String, String), AppError> {
    Ok(queries::users::find_by_id(&state.pool, user_id)
        .await?
        .map(|user| (user.email, user.name))
        .unwrap_or_default())
}

async fn audit_best_effort(
    pool: &sqlx::MySqlPool,
    actor: &User,
    action: &str,
    target_type: &str,
    target_id: Option<String>,
    detail: Option<Value>,
    ip: Option<&str>,
) {
    audit::record_audit_best_effort(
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

fn display_binding_provider(provider: &str) -> &str {
    if provider == ACCOUNT_PROVIDER_WECHAT_ILINK {
        "wechat"
    } else {
        provider
    }
}

fn display_channel_provider(provider: &str) -> &str {
    display_binding_provider(provider)
}

fn query_params(req: &HttpRequest) -> HashMap<String, String> {
    url::form_urlencoded::parse(req.query_string().as_bytes())
        .into_owned()
        .collect()
}

fn query_i64(params: &HashMap<String, String>, key: &str, default: i64) -> Result<i64, AppError> {
    match params.get(key) {
        None => Ok(default),
        Some(value) => value
            .parse::<i64>()
            .map_err(|_| AppError::validation(format!("{key} 必须为整数"))),
    }
}

fn header_value(req: &HttpRequest, name: &str) -> Option<String> {
    req.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn isoformat(value: NaiveDateTime) -> String {
    if value.and_utc().timestamp_subsec_micros() == 0 {
        value.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        value.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

fn isoformat_opt(value: Option<NaiveDateTime>) -> Option<String> {
    value.map(isoformat)
}
