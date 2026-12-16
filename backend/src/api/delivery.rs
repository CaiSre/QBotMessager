//! 投递中心与 delivery 记录 API。
//!
//! 用户级资源统一按 `owner_user_id` 隔离；超级管理员可查看全站账号与记录，
//! 但敏感凭据始终只返回掩码。所有写操作在业务事务内写审计，读操作不要求
//! step-up。

use std::collections::HashMap;

use actix_web::middleware::from_fn;
use actix_web::{HttpRequest, HttpResponse, web};
use chrono::{Duration as ChronoDuration, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::MySql;

use super::{AuthUser, require_super_admin_mw, require_user_mw};

use crate::crypto::{decrypt_secret, encrypt_secret, hash_token, mask_secret, mask_stored_secret};
use crate::db::models::{
    ACCOUNT_PROVIDER_QQ, ACCOUNT_PROVIDER_WECHAT_ILINK, BIND_STATUS_PENDING, Delivery,
    DeliveryAccount, Recipient, RecipientBinding, User,
};
use crate::db::queries;
use crate::error::{AppError, json_payload_error};
use crate::services::audit::{self, AuditEntry};
use crate::services::delivery::retry_request_id;
use crate::services::users;
use crate::services::wechat::binding::{BIND_CODE_TTL_SECONDS, BindCode, MAX_UNUSED_BIND_CODES};
use crate::services::wechat::client::{
    ApiBase, ChannelVersion, ClientSettings, DEFAULT_API_BASE, LoginQrStatus, WechatClient,
    WechatErrorKind,
};
use crate::services::wechat::login::LOGIN_SESSION_TTL_SECONDS;
use crate::state::AppState;

const ACCOUNT_NAME_MAX: usize = 128;
const APPID_MAX: usize = 128;
const SECRET_MAX: usize = 512;
const RECIPIENT_NAME_MAX: usize = 128;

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
        .limit(1024 * 1024)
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
    let actor = actor.0;
    let owner = if users::is_super_admin(&actor) {
        None
    } else {
        Some(actor.id)
    };
    let rows = queries::delivery_accounts::list_with_owner(&state.pool, owner).await?;
    let mut items = Vec::with_capacity(rows.len());
    for (account, email, name) in rows {
        items.push(account_view(&state, &account, email, name).await?);
    }
    Ok(HttpResponse::Ok().json(items))
}

async fn create_delivery_account(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<DeliveryAccountIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();
    let name = normalize_name("账号名称", &data.name, ACCOUNT_NAME_MAX)?;
    let provider = data
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(ACCOUNT_PROVIDER_QQ);
    if !matches!(
        provider,
        ACCOUNT_PROVIDER_QQ | ACCOUNT_PROVIDER_WECHAT_ILINK
    ) {
        return Err(AppError::validation(
            "投递账号类型仅支持 qq 或 wechat_ilink",
        ));
    }

    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);
    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, actor.id).await?;
    if queries::delivery_accounts::name_taken(&mut *tx, actor.id, name, None).await? {
        return Err(AppError::conflict("账号名称已存在"));
    }

    let (qq_appid, qq_secret, qq_host) = if provider == ACCOUNT_PROVIDER_QQ {
        let appid = data
            .qq_appid
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| AppError::validation("QQ AppID 不能为空"))?;
        ensure_max("QQ AppID", appid, APPID_MAX)?;
        let secret = data
            .qq_app_secret
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| AppError::validation("QQ AppSecret 不能为空"))?;
        ensure_max("QQ AppSecret", secret, SECRET_MAX)?;
        if queries::qq_accounts::app_id_taken(&mut *tx, actor.id, appid, None).await? {
            return Err(AppError::conflict("该 AppID 已绑定到您的其他投递账号"));
        }
        let host = validate_qq_host(
            data.qq_host.as_deref().unwrap_or_default(),
            &state.config.qq_allowed_hosts,
        )?;
        (
            Some(appid.to_string()),
            Some(encrypt_secret(
                secret,
                state.config.app_secret_key.as_deref(),
            )),
            Some(host),
        )
    } else {
        if data
            .qq_appid
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            return Err(AppError::validation("微信账号不能设置 QQ AppID"));
        }
        (None, None, None)
    };

    let account_id = queries::delivery_accounts::insert(
        &mut *tx,
        &queries::delivery_accounts::NewDeliveryAccount {
            owner_user_id: actor.id,
            name,
            provider,
            enabled: data.enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await?;
    if let (Some(appid), Some(secret), Some(host)) = (
        qq_appid.as_deref(),
        qq_secret.as_deref(),
        qq_host.as_deref(),
    ) {
        queries::qq_accounts::insert(
            &mut *tx,
            &queries::qq_accounts::NewQqAccount {
                delivery_account_id: account_id,
                qq_appid: appid,
                qq_app_secret: secret,
                qq_host: host,
                created_at: now,
                updated_at: now,
            },
        )
        .await?;
    }
    audit_tx(
        &mut tx,
        &actor,
        "delivery_account.create",
        "delivery_account",
        Some(account_id.to_string()),
        Some(json!({"provider": provider})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    let account = require_account(&state, account_id).await?;
    let (email, owner_name) = owner_labels(&state, account.owner_user_id).await?;
    Ok(HttpResponse::Created().json(account_view(&state, &account, email, owner_name).await?))
}

async fn patch_delivery_account(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<DeliveryAccountPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let account = owned_account(&state, &actor, path.into_inner()).await?;
    let data = body.into_inner();
    let name = match data.name.as_deref() {
        Some(value) => normalize_name("账号名称", value, ACCOUNT_NAME_MAX)?.to_string(),
        None => account.name.clone(),
    };
    let enabled = data.enabled.unwrap_or(account.enabled);
    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);
    let mut credential_changed = false;

    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, account.owner_user_id).await?;
    if name != account.name
        && queries::delivery_accounts::name_taken(
            &mut *tx,
            account.owner_user_id,
            &name,
            Some(account.id),
        )
        .await?
    {
        return Err(AppError::conflict("账号名称已存在"));
    }
    queries::delivery_accounts::update_name_enabled(&mut *tx, account.id, &name, enabled, now)
        .await?;

    let mut old_key = None;
    if account.provider == ACCOUNT_PROVIDER_QQ {
        let existing = queries::qq_accounts::find_by_delivery_account_id(&mut *tx, account.id)
            .await?
            .ok_or_else(|| AppError::not_found("QQ 账号配置不存在"))?;
        let appid = data
            .qq_appid
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&existing.qq_appid);
        ensure_max("QQ AppID", appid, APPID_MAX)?;
        let host = match data.qq_host.as_deref() {
            Some(value) => validate_qq_host(value, &state.config.qq_allowed_hosts)?,
            None => existing.qq_host.clone(),
        };
        let secret = match data
            .qq_app_secret
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(value) => {
                ensure_max("QQ AppSecret", value, SECRET_MAX)?;
                encrypt_secret(value, state.config.app_secret_key.as_deref())
            }
            None => existing.qq_app_secret.clone(),
        };
        if queries::qq_accounts::app_id_taken(
            &mut *tx,
            account.owner_user_id,
            appid,
            Some(account.id),
        )
        .await?
        {
            return Err(AppError::conflict("该 AppID 已绑定到您的其他投递账号"));
        }
        credential_changed = appid != existing.qq_appid
            || host != existing.qq_host
            || secret != existing.qq_app_secret;
        old_key = Some(crate::services::qq::account_key(
            &existing.qq_host,
            &existing.qq_appid,
        ));
        queries::qq_accounts::update(&mut *tx, account.id, appid, &secret, &host, now).await?;
    }
    audit_tx(
        &mut tx,
        &actor,
        "delivery_account.update",
        "delivery_account",
        Some(account.id.to_string()),
        Some(json!({"fields": ["name", "enabled"]})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    if credential_changed && let Some(key) = old_key {
        state.qq.invalidate(&key);
    }
    let account = require_account(&state, account.id).await?;
    let (email, owner_name) = owner_labels(&state, account.owner_user_id).await?;
    Ok(HttpResponse::Ok().json(account_view(&state, &account, email, owner_name).await?))
}

async fn delete_delivery_account(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let account = owned_account(&state, &actor, path.into_inner()).await?;
    let channels =
        queries::channel_destinations::channel_refs_for_account(&state.pool, account.id).await?;
    if !channels.is_empty() {
        let references = channels
            .iter()
            .map(|(id, hook_type, push_source)| {
                if push_source.is_empty() {
                    format!("#{id} {hook_type}")
                } else {
                    format!("#{id} {hook_type}（{push_source}）")
                }
            })
            .collect::<Vec<_>>()
            .join("、");
        return Err(AppError::conflict(format!(
            "账号仍被通道引用：{references}。请先调整通道配置"
        )));
    }
    let ip = state.client_ip(&req);
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "UPDATE wechat_pending_outbox p \
         JOIN recipient_bindings b ON b.id = p.recipient_binding_id \
         SET p.status = 'cancelled', p.cancel_reason = 'account_deleted', \
             p.completed_at = ?, p.updated_at = ? \
         WHERE b.delivery_account_id = ? AND p.status = 'pending'",
    )
    .bind(now)
    .bind(now)
    .bind(account.id)
    .execute(&mut *tx)
    .await?;
    queries::delivery_accounts::delete(&mut *tx, account.id).await?;
    audit_tx(
        &mut tx,
        &actor,
        "delivery_account.delete",
        "delivery_account",
        Some(account.id.to_string()),
        Some(json!({"provider": account.provider})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;
    state.wechat.stop_account(account.id).await;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

async fn account_view(
    state: &AppState,
    account: &DeliveryAccount,
    owner_email: String,
    owner_name: String,
) -> Result<DeliveryAccountView, AppError> {
    let mut view = DeliveryAccountView {
        id: account.id,
        owner_user_id: account.owner_user_id,
        owner_email,
        owner_name,
        name: account.name.clone(),
        provider: account.provider.clone(),
        enabled: account.enabled,
        status: if account.enabled {
            "active"
        } else {
            "disabled"
        }
        .to_string(),
        login_status: None,
        qq_appid: None,
        qq_app_secret_masked: None,
        has_secret: false,
        qq_host: None,
        ilink_bot_id: None,
        ilink_user_id_masked: None,
        base_url: None,
        poller_status: None,
        last_poll_at: None,
        last_success_poll_at: None,
        login_expired_at: None,
        created_at: Some(isoformat(account.created_at)),
        updated_at: Some(isoformat(account.updated_at)),
    };
    if account.provider == ACCOUNT_PROVIDER_QQ {
        if let Some(qq) =
            queries::qq_accounts::find_by_delivery_account_id(&state.pool, account.id).await?
        {
            view.has_secret = !qq.qq_app_secret.is_empty();
            view.qq_app_secret_masked = Some(mask_stored_secret(&qq.qq_app_secret));
            view.qq_appid = Some(qq.qq_appid);
            view.qq_host = Some(qq.qq_host);
        }
        return Ok(view);
    }

    if let Some(wechat) =
        queries::wechat_ilink_accounts::find_by_delivery_account_id(&state.pool, account.id).await?
    {
        let login_state = wechat.login_state.clone();
        view.has_secret = !wechat.bot_token.is_empty();
        view.status = if !account.enabled {
            "disabled".to_string()
        } else if login_state == "login_expired" {
            "login_expired".to_string()
        } else if login_state == "active" {
            "active".to_string()
        } else {
            "pending_login".to_string()
        };
        view.login_status = Some(login_state.clone());
        view.ilink_bot_id = Some(wechat.ilink_bot_id);
        view.ilink_user_id_masked = wechat.ilink_user_id.as_deref().map(|value| {
            decrypt_secret(value, state.config.app_secret_key.as_deref())
                .map(|plain| mask_secret(&plain))
                .unwrap_or_else(|_| "********".to_string())
        });
        view.base_url = Some(wechat.base_url);
        view.poller_status = Some(wechat.poller_state);
        view.last_poll_at = Some(isoformat(wechat.updated_at));
        view.last_success_poll_at = wechat.last_success_poll_at.map(isoformat);
        if login_state == "login_expired" {
            view.login_expired_at = Some(isoformat(wechat.updated_at));
        }
        view.updated_at = Some(isoformat(wechat.updated_at));
    } else {
        view.status = if account.enabled {
            "pending_login".to_string()
        } else {
            "disabled".to_string()
        };
        view.login_status = Some("inactive".to_string());
    }
    Ok(view)
}

// ------------------------------------------------------------------ 微信登录

async fn start_wechat_login(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let account = owned_account(&state, &actor, path.into_inner()).await?;
    if account.provider != ACCOUNT_PROVIDER_WECHAT_ILINK {
        return Err(AppError::bad_request("只有微信 iLink 账号支持扫码登录"));
    }
    if !account.enabled {
        return Err(AppError::conflict("请先启用该投递账号"));
    }
    let client = wechat_client()?;
    let api = ApiBase::parse(DEFAULT_API_BASE)
        .map_err(|err| AppError::configuration(format!("微信 API 地址不可用：{err}")))?;
    let now = Utc::now();
    let qr = client
        .fetch_login_qrcode(&api)
        .await
        .map_err(|_| AppError::ExternalService("获取微信登录二维码失败".to_string()))?;
    let session_id = queries::wechat_login_sessions::insert(
        &state.pool,
        &queries::wechat_login_sessions::NewWechatLoginSession {
            owner_user_id: account.owner_user_id,
            delivery_account_id: account.id,
            qrcode: &qr.qrcode,
            qrcode_url: Some(&qr.image_content),
            status: "wait",
            base_url: api.as_str(),
            created_at: now.naive_utc(),
            updated_at: now.naive_utc(),
            expires_at: (now + ChronoDuration::seconds(LOGIN_SESSION_TTL_SECONDS)).naive_utc(),
        },
    )
    .await?;
    audit::record_audit(
        &state.pool,
        AuditEntry {
            actor_user_id: Some(actor.id),
            action: "delivery_account.wechat_login",
            target_type: Some("delivery_account"),
            target_id: Some(account.id.to_string()),
            detail: Some(json!({"session_id": session_id})),
            ip: state.client_ip(&req).as_deref(),
        },
    )
    .await?;
    let session = require_login_session(&state, session_id).await?;
    Ok(HttpResponse::Created().json(wechat_login_view(&state, &session).await?))
}

async fn get_wechat_login(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let session = owned_login_session(&state, &actor, path.into_inner()).await?;
    let session = poll_login_session(&state, session, None).await?;
    Ok(HttpResponse::Ok().json(wechat_login_view(&state, &session).await?))
}

async fn submit_wechat_verify_code(
    actor: AuthUser,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<VerifyCodeIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let session = owned_login_session(&state, &actor, path.into_inner()).await?;
    if session.status != "need_verifycode" {
        return Err(AppError::conflict("当前登录会话不接受验证码"));
    }
    let code = body.verify_code.trim();
    if !(4..=12).contains(&code.len()) || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AppError::validation("验证码必须是 4 到 12 位数字"));
    }
    let session = poll_login_session(&state, session, Some(code)).await?;
    Ok(HttpResponse::Ok().json(wechat_login_view(&state, &session).await?))
}

fn wechat_client() -> Result<WechatClient, AppError> {
    let long = crate::services::http::wechat_long_poll_client()
        .map_err(|err| AppError::Internal(format!("构造微信长轮询客户端失败：{err}")))?;
    let normal = crate::services::http::client()
        .map_err(|err| AppError::Internal(format!("构造微信客户端失败：{err}")))?;
    Ok(WechatClient::new(
        normal,
        long,
        ClientSettings::new(ChannelVersion::default()),
    ))
}

async fn poll_login_session(
    state: &AppState,
    session: crate::db::models::WechatLoginSession,
    verify_code: Option<&str>,
) -> Result<crate::db::models::WechatLoginSession, AppError> {
    let now = Utc::now();
    if terminal_login_status(&session.status) {
        return Ok(session);
    }
    if now.naive_utc() >= session.expires_at {
        queries::wechat_login_sessions::update_poll_state(
            &state.pool,
            session.id,
            "expired",
            &session.qrcode,
            session.qrcode_url.as_deref(),
            session.base_url.as_deref(),
            None,
            session.refresh_count,
            None,
            None,
            now.naive_utc(),
        )
        .await?;
        return require_login_session(state, session.id).await;
    }

    let api_raw = session.base_url.as_deref().unwrap_or(DEFAULT_API_BASE);
    let api = match ApiBase::parse(api_raw) {
        Ok(api) => api,
        Err(_) => {
            return finish_login_error(
                state,
                session,
                "error",
                "login_endpoint_invalid",
                "微信登录地址不在允许的主机列表中",
                now.naive_utc(),
            )
            .await;
        }
    };
    let client = wechat_client()?;
    let poll = match client
        .poll_login_status(&api, &session.qrcode, verify_code)
        .await
    {
        Ok(poll) => poll,
        Err(error) => {
            let message = if error.message.trim().is_empty() {
                "微信登录状态查询失败，请稍后继续轮询"
            } else {
                error.message.as_str()
            };
            let code = error
                .code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "wechat_login_error".to_string());
            if matches!(
                error.kind,
                WechatErrorKind::Network
                    | WechatErrorKind::Server
                    | WechatErrorKind::Http
                    | WechatErrorKind::InvalidResponse
            ) {
                update_login_status(
                    state,
                    &session,
                    "wait",
                    None,
                    Some((&code, message)),
                    now.naive_utc(),
                )
                .await?;
                return require_login_session(state, session.id).await;
            }
            return finish_login_error(state, session, "error", &code, message, now.naive_utc())
                .await;
        }
    };

    match poll.status {
        LoginQrStatus::Wait => {
            update_login_status(state, &session, "wait", None, None, now.naive_utc()).await?;
        }
        LoginQrStatus::Scanned => {
            update_login_status(state, &session, "scaned", None, None, now.naive_utc()).await?;
        }
        LoginQrStatus::NeedVerifyCode => {
            update_login_status(
                state,
                &session,
                "need_verifycode",
                None,
                None,
                now.naive_utc(),
            )
            .await?;
        }
        LoginQrStatus::ScannedButRedirect => {
            if let Some(redirect) = poll.redirect_base {
                queries::wechat_login_sessions::update_poll_state(
                    &state.pool,
                    session.id,
                    "scaned_but_redirect",
                    &session.qrcode,
                    session.qrcode_url.as_deref(),
                    Some(redirect.as_str()),
                    Some(redirect.as_str()),
                    session.refresh_count,
                    None,
                    None,
                    now.naive_utc(),
                )
                .await?;
            } else {
                return finish_login_error(
                    state,
                    session,
                    "error",
                    "invalid_redirect",
                    "微信登录重定向地址不合法",
                    now.naive_utc(),
                )
                .await;
            }
        }
        LoginQrStatus::Confirmed => {
            return finish_wechat_login(state, session, poll).await;
        }
        LoginQrStatus::BindedRedirect => {
            update_login_status(
                state,
                &session,
                "binded_redirect",
                None,
                None,
                now.naive_utc(),
            )
            .await?;
        }
        LoginQrStatus::Expired | LoginQrStatus::VerifyCodeBlocked => {
            let terminal = if matches!(poll.status, LoginQrStatus::Expired) {
                "expired"
            } else {
                "verify_code_blocked"
            };
            if session.refresh_count >= 3 {
                update_login_status(state, &session, terminal, None, None, now.naive_utc()).await?;
            } else {
                refresh_wechat_qrcode(state, &session, now.naive_utc()).await?;
            }
        }
        LoginQrStatus::Unknown => {
            update_login_status(state, &session, "wait", None, None, now.naive_utc()).await?;
        }
    }
    require_login_session(state, session.id).await
}

async fn refresh_wechat_qrcode(
    state: &AppState,
    session: &crate::db::models::WechatLoginSession,
    now: NaiveDateTime,
) -> Result<(), AppError> {
    let client = wechat_client()?;
    let api = ApiBase::parse(DEFAULT_API_BASE)
        .map_err(|err| AppError::configuration(format!("微信 API 地址不可用：{err}")))?;
    let qr = client
        .fetch_login_qrcode(&api)
        .await
        .map_err(|_| AppError::ExternalService("刷新微信登录二维码失败".to_string()))?;
    queries::wechat_login_sessions::update_poll_state(
        &state.pool,
        session.id,
        "wait",
        &qr.qrcode,
        Some(&qr.image_content),
        Some(api.as_str()),
        None,
        session.refresh_count + 1,
        None,
        None,
        now,
    )
    .await?;
    Ok(())
}

async fn finish_wechat_login(
    state: &AppState,
    session: crate::db::models::WechatLoginSession,
    poll: crate::services::wechat::LoginQrPoll,
) -> Result<crate::db::models::WechatLoginSession, AppError> {
    let (Some(bot_id), Some(api_base), Some(user_id), Some(token)) = (
        poll.ilink_bot_id.as_deref(),
        poll.api_base.as_ref(),
        poll.ilink_user_id.as_ref(),
        poll.bot_token.as_ref(),
    ) else {
        return finish_login_error(
            state,
            session,
            "binded_redirect",
            "missing_credentials",
            "扫码结果缺少可用 token，账号不会标记为正常",
            Utc::now().naive_utc(),
        )
        .await;
    };
    let Some(account_id) = session.delivery_account_id else {
        return finish_login_error(
            state,
            session,
            "error",
            "account_missing",
            "登录会话对应的投递账号已被删除",
            Utc::now().naive_utc(),
        )
        .await;
    };
    if let Some(existing) =
        queries::wechat_ilink_accounts::find_by_bot_id(&state.pool, bot_id).await?
        && existing.delivery_account_id != account_id
    {
        return finish_login_error(
            state,
            session,
            "error",
            "bot_already_linked",
            "该微信机器人已绑定其他投递账号，未覆盖原账号",
            Utc::now().naive_utc(),
        )
        .await;
    }

    let now = Utc::now().naive_utc();
    let encrypted_user = encrypt_secret(user_id.expose(), state.config.app_secret_key.as_deref());
    let encrypted_token = encrypt_secret(token.expose(), state.config.app_secret_key.as_deref());
    let mut tx = state.pool.begin().await?;
    let existing =
        queries::wechat_ilink_accounts::find_by_delivery_account_id(&mut *tx, account_id).await?;
    if existing.is_some() {
        queries::wechat_ilink_accounts::update_login(
            &mut *tx,
            account_id,
            Some(&encrypted_user),
            &encrypted_token,
            api_base.as_str(),
            "active",
            now,
        )
        .await?;
    } else {
        queries::wechat_ilink_accounts::insert(
            &mut *tx,
            &queries::wechat_ilink_accounts::NewWechatIlinkAccount {
                delivery_account_id: account_id,
                ilink_bot_id: bot_id,
                ilink_user_id: Some(&encrypted_user),
                bot_token: &encrypted_token,
                base_url: api_base.as_str(),
                login_state: "active",
                created_at: now,
                updated_at: now,
            },
        )
        .await?;
    }
    queries::recipient_bindings::mark_context_stale_for_account(&mut *tx, account_id, now).await?;
    queries::wechat_login_sessions::mark_confirmed(
        &mut *tx,
        session.id,
        account_id,
        "confirmed",
        bot_id,
        Some(&encrypted_user),
        &encrypted_token,
        api_base.as_str(),
        now,
    )
    .await?;
    tx.commit().await?;
    require_login_session(state, session.id).await
}

async fn finish_login_error(
    state: &AppState,
    session: crate::db::models::WechatLoginSession,
    status: &str,
    code: &str,
    message: &str,
    now: NaiveDateTime,
) -> Result<crate::db::models::WechatLoginSession, AppError> {
    queries::wechat_login_sessions::update_poll_state(
        &state.pool,
        session.id,
        status,
        &session.qrcode,
        session.qrcode_url.as_deref(),
        session.base_url.as_deref(),
        session.pending_base_url.as_deref(),
        session.refresh_count,
        Some(code),
        Some(message),
        now,
    )
    .await?;
    require_login_session(state, session.id).await
}

async fn update_login_status(
    state: &AppState,
    session: &crate::db::models::WechatLoginSession,
    status: &str,
    pending_base_url: Option<&str>,
    error: Option<(&str, &str)>,
    now: NaiveDateTime,
) -> Result<(), AppError> {
    queries::wechat_login_sessions::update_poll_state(
        &state.pool,
        session.id,
        status,
        &session.qrcode,
        session.qrcode_url.as_deref(),
        session.base_url.as_deref(),
        pending_base_url,
        session.refresh_count,
        error.map(|(code, _)| code),
        error.map(|(_, message)| message),
        now,
    )
    .await?;
    Ok(())
}

async fn wechat_login_view(
    state: &AppState,
    session: &crate::db::models::WechatLoginSession,
) -> Result<WechatLoginView, AppError> {
    let account = match session.delivery_account_id {
        Some(id) => match queries::delivery_accounts::find_by_id(&state.pool, id).await? {
            Some(account) => {
                let (email, name) = owner_labels(state, account.owner_user_id).await?;
                Some(account_view(state, &account, email, name).await?)
            }
            None => None,
        },
        None => None,
    };
    let redirect_host = session.base_url.as_deref().and_then(|value| {
        url::Url::parse(value)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
    });
    Ok(WechatLoginView {
        id: session.id,
        delivery_account_id: session.delivery_account_id,
        status: session.status.clone(),
        qrcode_url: session.qrcode_url.clone(),
        qrcode: Some(session.qrcode.clone()).filter(|value| !value.is_empty()),
        redirect_host,
        message: session.last_error_message.clone(),
        expires_at: Some(isoformat(session.expires_at)),
        account,
    })
}

fn terminal_login_status(status: &str) -> bool {
    matches!(
        status,
        "confirmed"
            | "expired"
            | "verify_code_blocked"
            | "binded_redirect"
            | "login_expired"
            | "error"
    )
}

// ------------------------------------------------------------------ 接收人

async fn list_recipients(
    actor: AuthUser,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let owner = if users::is_super_admin(&actor) {
        None
    } else {
        Some(actor.id)
    };
    let rows = queries::recipients::list_with_owner(&state.pool, owner).await?;
    let mut items = Vec::with_capacity(rows.len());
    for (recipient, email, name) in rows {
        items.push(recipient_view(&state, &recipient, email, name).await?);
    }
    Ok(HttpResponse::Ok().json(items))
}

async fn create_recipient(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<RecipientIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();
    let name = normalize_name("接收人名称", &data.name, RECIPIENT_NAME_MAX)?;
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, actor.id).await?;
    if queries::recipients::name_taken(&mut *tx, actor.id, name, None).await? {
        return Err(AppError::conflict("接收人名称已存在"));
    }
    let id = queries::recipients::insert(
        &mut *tx,
        &queries::recipients::NewRecipient {
            owner_user_id: actor.id,
            name,
            enabled: data.enabled,
            created_at: now,
            updated_at: now,
        },
    )
    .await?;
    audit_tx(
        &mut tx,
        &actor,
        "recipient.create",
        "recipient",
        Some(id.to_string()),
        None,
        state.client_ip(&req).as_deref(),
    )
    .await?;
    tx.commit().await?;
    let recipient = require_recipient(&state, id).await?;
    let (email, owner_name) = owner_labels(&state, recipient.owner_user_id).await?;
    Ok(HttpResponse::Created().json(recipient_view(&state, &recipient, email, owner_name).await?))
}

async fn patch_recipient(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<RecipientPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let recipient = owned_recipient(&state, &actor, path.into_inner()).await?;
    let data = body.into_inner();
    let name = match data.name.as_deref() {
        Some(value) => normalize_name("接收人名称", value, RECIPIENT_NAME_MAX)?.to_string(),
        None => recipient.name.clone(),
    };
    let enabled = data.enabled.unwrap_or(recipient.enabled);
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    queries::delivery_accounts::lock_owner(&mut *tx, recipient.owner_user_id).await?;
    if name != recipient.name
        && queries::recipients::name_taken(
            &mut *tx,
            recipient.owner_user_id,
            &name,
            Some(recipient.id),
        )
        .await?
    {
        return Err(AppError::conflict("接收人名称已存在"));
    }
    queries::recipients::update_name_enabled(&mut *tx, recipient.id, &name, enabled, now).await?;
    audit_tx(
        &mut tx,
        &actor,
        "recipient.update",
        "recipient",
        Some(recipient.id.to_string()),
        Some(json!({"fields": ["name", "enabled"]})),
        state.client_ip(&req).as_deref(),
    )
    .await?;
    tx.commit().await?;
    let updated = require_recipient(&state, recipient.id).await?;
    let (email, owner_name) = owner_labels(&state, updated.owner_user_id).await?;
    Ok(HttpResponse::Ok().json(recipient_view(&state, &updated, email, owner_name).await?))
}

async fn delete_recipient(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let recipient = owned_recipient(&state, &actor, path.into_inner()).await?;
    let references =
        queries::channel_targets::recipient_reference_count(&state.pool, recipient.id).await?;
    if references > 0 {
        return Err(AppError::conflict(format!(
            "接收人仍被 {references} 个通道目标引用，请先调整通道配置"
        )));
    }
    let mut tx = state.pool.begin().await?;
    queries::recipients::delete(&mut *tx, recipient.id).await?;
    audit_tx(
        &mut tx,
        &actor,
        "recipient.delete",
        "recipient",
        Some(recipient.id.to_string()),
        None,
        state.client_ip(&req).as_deref(),
    )
    .await?;
    tx.commit().await?;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

async fn recipient_view(
    state: &AppState,
    recipient: &Recipient,
    owner_email: String,
    owner_name: String,
) -> Result<RecipientView, AppError> {
    let bindings =
        queries::recipient_bindings::list_for_recipient(&state.pool, recipient.id).await?;
    let mut views = Vec::with_capacity(bindings.len());
    for binding in bindings {
        views.push(binding_view(state, &binding).await?);
    }
    Ok(RecipientView {
        id: recipient.id,
        owner_user_id: recipient.owner_user_id,
        owner_email,
        owner_name,
        name: recipient.name.clone(),
        enabled: recipient.enabled,
        bindings: views,
        created_at: Some(isoformat(recipient.created_at)),
        updated_at: Some(isoformat(recipient.updated_at)),
    })
}

async fn binding_view(
    state: &AppState,
    binding: &RecipientBinding,
) -> Result<RecipientBindingView, AppError> {
    let account =
        queries::delivery_accounts::find_by_id(&state.pool, binding.delivery_account_id).await?;
    let account_name = account.as_ref().map(|account| account.name.clone());
    let masked = decrypt_secret(
        &binding.platform_user_id,
        state.config.app_secret_key.as_deref(),
    )
    .map(|value| mask_secret(&value))
    .unwrap_or_else(|_| "********".to_string());
    let mut token_state = None;
    let mut context_expires_at = None;
    let mut status = None;
    if binding.provider == ACCOUNT_PROVIDER_WECHAT_ILINK {
        let ttl = match queries::wechat_ilink_accounts::find_by_delivery_account_id(
            &state.pool,
            binding.delivery_account_id,
        )
        .await?
        {
            Some(account) => account.context_token_ttl_seconds,
            None => 86_400,
        };
        if binding.context_token_stale_at.is_some() {
            token_state = Some("stale".to_string());
        } else if binding.context_token.is_none() {
            token_state = Some("missing".to_string());
        } else {
            token_state = Some("active".to_string());
        }
        status = token_state.clone();
        context_expires_at = binding
            .context_token_captured_at
            .map(|captured| isoformat(captured + ChronoDuration::seconds(i64::from(ttl))));
    }
    Ok(RecipientBindingView {
        id: binding.id,
        provider: if binding.provider == ACCOUNT_PROVIDER_WECHAT_ILINK {
            "wechat".to_string()
        } else {
            binding.provider.clone()
        },
        delivery_account_id: binding.delivery_account_id,
        delivery_account_name: account_name,
        platform_user_id_masked: Some(masked.clone()),
        user_id_masked: (binding.provider == ACCOUNT_PROVIDER_WECHAT_ILINK)
            .then_some(masked.clone()),
        openid_masked: (binding.provider == ACCOUNT_PROVIDER_QQ).then_some(masked),
        status,
        token_state,
        context_captured_at: binding.context_token_captured_at.map(isoformat),
        context_expires_at,
        keepalive_enabled: (binding.provider == ACCOUNT_PROVIDER_WECHAT_ILINK)
            .then_some(binding.keepalive_enabled),
        bound_at: Some(isoformat(binding.created_at)),
        created_at: Some(isoformat(binding.created_at)),
    })
}

// ------------------------------------------------------------------ 绑定

async fn create_binding_session(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<(i64, String)>,
    body: web::Json<BindingSessionIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let (recipient_id, provider) = path.into_inner();
    let recipient = owned_recipient(&state, &actor, recipient_id).await?;
    let provider = binding_provider(&provider)?;
    let account = owned_account(&state, &actor, body.delivery_account_id).await?;
    if account.provider != provider {
        return Err(AppError::validation("投递账号类型与绑定平台不一致"));
    }
    if !account.enabled {
        return Err(AppError::conflict("投递账号已停用"));
    }
    if provider == ACCOUNT_PROVIDER_WECHAT_ILINK
        && queries::wechat_ilink_accounts::find_by_delivery_account_id(&state.pool, account.id)
            .await?
            .is_none_or(|wechat| wechat.login_state != "active")
    {
        return Err(AppError::conflict("微信投递账号尚未完成扫码登录"));
    }
    if queries::recipient_bindings::find_for_recipient_account_provider(
        &state.pool,
        recipient.id,
        account.id,
        provider,
    )
    .await?
    .is_some()
    {
        return Err(AppError::conflict("该接收人在此投递账号下已有绑定"));
    }
    let now = Utc::now();
    if queries::recipient_bind_sessions::unused_count(
        &state.pool,
        account.id,
        provider,
        now.naive_utc(),
    )
    .await?
        >= MAX_UNUSED_BIND_CODES as i64
    {
        return Err(AppError::conflict(format!(
            "未使用的绑定码已达到 {MAX_UNUSED_BIND_CODES} 个上限"
        )));
    }

    let code = BindCode::generate();
    let expires_at = (now + ChronoDuration::seconds(BIND_CODE_TTL_SECONDS)).naive_utc();
    let session_id = queries::recipient_bind_sessions::insert(
        &state.pool,
        &queries::recipient_bind_sessions::NewRecipientBindSession {
            code_hash: &code.hash(),
            created_by: actor.id,
            recipient_id: recipient.id,
            delivery_account_id: account.id,
            provider,
            created_at: now.naive_utc(),
            updated_at: now.naive_utc(),
            expires_at,
        },
    )
    .await?;

    let mut url = None;
    if provider == ACCOUNT_PROVIDER_QQ {
        let qq = queries::qq_accounts::find_by_delivery_account_id(&state.pool, account.id)
            .await?
            .ok_or_else(|| AppError::not_found("QQ 账号配置不存在"))?;
        let secret = decrypt_secret(&qq.qq_app_secret, state.config.app_secret_key.as_deref())
            .map_err(|_| AppError::Internal("QQ AppSecret 解密失败".to_string()))?;
        let key = crate::services::qq::account_key(&qq.qq_host, &qq.qq_appid);
        match state
            .qq
            .generate_url_link(&key, &qq.qq_host, &qq.qq_appid, &secret, code.expose())
            .await
        {
            Ok(link) => url = Some(link),
            Err(err) => {
                let _ = queries::recipient_bind_sessions::set_status(
                    &state.pool,
                    session_id,
                    "blocked",
                    None,
                    Utc::now().naive_utc(),
                )
                .await;
                return Err(AppError::ExternalService(err.message));
            }
        }
    }
    audit::record_audit(
        &state.pool,
        AuditEntry {
            actor_user_id: Some(actor.id),
            action: "recipient.binding_session",
            target_type: Some("recipient"),
            target_id: Some(recipient.id.to_string()),
            detail: Some(json!({
                "provider": provider,
                "delivery_account_id": account.id,
                "session_id": session_id,
            })),
            ip: state.client_ip(&req).as_deref(),
        },
    )
    .await?;

    Ok(HttpResponse::Created().json(BindingSessionView {
        id: session_id,
        recipient_id: recipient.id,
        provider: display_binding_provider(provider).to_string(),
        delivery_account_id: account.id,
        status: BIND_STATUS_PENDING.to_string(),
        code: Some(code.expose().to_string()),
        url,
        expires_at: Some(isoformat(expires_at)),
        failure_count: 0,
        binding: None,
        platform_user_id_masked: None,
        message: Some(if provider == ACCOUNT_PROVIDER_QQ {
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
    let actor = actor.0;
    let (recipient_id, session_id) = path.into_inner();
    let recipient = owned_recipient(&state, &actor, recipient_id).await?;
    let Some(mut session) =
        queries::recipient_bind_sessions::find_by_id(&state.pool, session_id).await?
    else {
        return Err(AppError::not_found("绑定会话不存在"));
    };
    if session.recipient_id != recipient.id {
        return Err(AppError::not_found("绑定会话不存在"));
    }
    let now = Utc::now().naive_utc();
    if session.status == BIND_STATUS_PENDING && session.expires_at <= now {
        queries::recipient_bind_sessions::set_status(&state.pool, session.id, "expired", None, now)
            .await?;
        session = queries::recipient_bind_sessions::find_by_id(&state.pool, session.id)
            .await?
            .ok_or_else(|| AppError::not_found("绑定会话不存在"))?;
    }
    let binding = match session.binding_id {
        Some(id) => match queries::recipient_bindings::find_by_id(&state.pool, id).await? {
            Some(binding) => Some(binding_view(&state, &binding).await?),
            None => None,
        },
        None => None,
    };
    let message = match session.status.as_str() {
        "conflict" => Some("该平台账号已绑定其他接收人".to_string()),
        "blocked" => Some("绑定失败次数过多或链接不可用".to_string()),
        "expired" => Some("绑定会话已过期".to_string()),
        _ => None,
    };
    Ok(HttpResponse::Ok().json(BindingSessionView {
        id: session.id,
        recipient_id: session.recipient_id,
        provider: display_binding_provider(&session.provider).to_string(),
        delivery_account_id: session.delivery_account_id,
        status: session.status,
        code: None,
        url: None,
        expires_at: Some(isoformat(session.expires_at)),
        failure_count: session.attempts,
        platform_user_id_masked: binding
            .as_ref()
            .and_then(|binding| binding.platform_user_id_masked.clone()),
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
    let actor = actor.0;
    let (recipient_id, provider, account_id) = path.into_inner();
    let recipient = owned_recipient(&state, &actor, recipient_id).await?;
    let provider = binding_provider(&provider)?;
    let account = owned_account(&state, &actor, account_id).await?;
    if account.provider != provider {
        return Err(AppError::bad_request("账号与绑定平台不一致"));
    }
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    let deleted = queries::recipient_bindings::delete_for_recipient_account_provider(
        &mut *tx,
        recipient.id,
        account.id,
        provider,
    )
    .await?;
    if deleted == 0 {
        return Err(AppError::not_found("绑定不存在"));
    }
    queries::recipient_bind_sessions::cancel_for_recipient_account_provider(
        &mut *tx,
        recipient.id,
        account.id,
        provider,
        now,
    )
    .await?;
    sqlx::query(
        "UPDATE wechat_pending_outbox SET status = 'cancelled', cancel_reason = 'binding_removed', \
         completed_at = ?, updated_at = ? WHERE recipient_binding_id IS NULL \
         AND recipient_id = ? AND status = 'pending'",
    )
    .bind(now)
    .bind(now)
    .bind(recipient.id)
    .execute(&mut *tx)
    .await?;
    audit_tx(
        &mut tx,
        &actor,
        "recipient.binding_delete",
        "recipient",
        Some(recipient.id.to_string()),
        Some(json!({"provider": provider, "delivery_account_id": account.id})),
        state.client_ip(&req).as_deref(),
    )
    .await?;
    tx.commit().await?;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

async fn patch_binding_keepalive(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<(i64, String, i64)>,
    body: web::Json<BindingKeepaliveRequest>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let (recipient_id, provider, account_id) = path.into_inner();
    let recipient = owned_recipient(&state, &actor, recipient_id).await?;
    let provider = binding_provider(&provider)?;
    if provider != ACCOUNT_PROVIDER_WECHAT_ILINK {
        return Err(AppError::bad_request("只有微信绑定支持保活提醒设置"));
    }
    let account = owned_account(&state, &actor, account_id).await?;
    if account.provider != provider {
        return Err(AppError::bad_request("账号与绑定平台不一致"));
    }
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    let updated = queries::recipient_bindings::set_keepalive_enabled(
        &mut *tx,
        recipient.id,
        account.id,
        body.keepalive_enabled,
        now,
    )
    .await?;
    if updated == 0 {
        return Err(AppError::not_found("绑定不存在"));
    }
    audit_tx(
        &mut tx,
        &actor,
        "recipient.binding_keepalive",
        "recipient",
        Some(recipient.id.to_string()),
        Some(json!({
            "provider": provider,
            "delivery_account_id": account.id,
            "keepalive_enabled": body.keepalive_enabled
        })),
        state.client_ip(&req).as_deref(),
    )
    .await?;
    let binding = queries::recipient_bindings::find_for_recipient_account_provider(
        &mut *tx,
        recipient.id,
        account.id,
        provider,
    )
    .await?
    .ok_or_else(|| AppError::not_found("绑定不存在"))?;
    tx.commit().await?;
    Ok(HttpResponse::Ok().json(binding_view(&state, &binding).await?))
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
    if !(1..=queries::MAX_PAGE).contains(&page) {
        return Err(AppError::validation(format!(
            "page 需在 1 到 {} 之间",
            queries::MAX_PAGE
        )));
    }
    if !(1..=queries::MAX_PAGE_SIZE).contains(&page_size) {
        return Err(AppError::validation("page_size 需在 1 到 200 之间"));
    }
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
    let target_items: Vec<Value> = targets
        .into_iter()
        .map(|(target, provider, recipient_name, pending_expires_at)| {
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
    let retryable: Vec<_> = source_targets
        .into_iter()
        .filter(|(target, _, _, _)| matches!(target.status.as_str(), "failed" | "expired"))
        .collect();
    if retryable.is_empty() {
        return Err(AppError::conflict(
            "该 delivery 没有失败或过期的 target 可重试",
        ));
    }
    let source_content = source
        .content_text
        .as_deref()
        .ok_or_else(|| AppError::conflict("来源正文已清理，无法重试"))?;
    let now = Utc::now().naive_utc();
    let mut tx = state.pool.begin().await?;
    let delivery_id = queries::deliveries::insert(
        &mut *tx,
        &queries::deliveries::NewDelivery {
            owner_user_id: source.owner_user_id,
            channel_id: source.channel_id,
            request_id: &request_id,
            provider_delivery_id: None,
            provider_delivery_hash: None,
            retry_of_delivery_id: Some(source.id),
            mode: &source.mode,
            primary_provider: source.primary_provider.as_deref(),
            hook_type: &source.hook_type,
            push_source: &source.push_source,
            source_msgtype: &source.source_msgtype,
            payload: source.payload.as_ref(),
            content_text: source_content,
            content_msg_type: source.content_msg_type,
            content_markdown: source.content_markdown.as_deref(),
            content_len: source.content_len,
            total_targets: retryable.len() as i32,
            created_at: now,
            updated_at: now,
        },
    )
    .await?;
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
                target_hash: &hash_token(&format!(
                    "retry:{}:{}:{}",
                    source.id, target.id, target.target_hash
                )),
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
    audit_tx(
        &mut tx,
        &actor,
        "delivery.retry",
        "delivery",
        Some(source.id.to_string()),
        Some(json!({"retry_delivery_id": delivery_id, "target_count": retryable.len()})),
        state.client_ip(&req).as_deref(),
    )
    .await?;
    tx.commit().await?;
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

async fn owned_account(
    state: &AppState,
    actor: &User,
    account_id: i64,
) -> Result<DeliveryAccount, AppError> {
    let Some(account) = queries::delivery_accounts::find_by_id(&state.pool, account_id).await?
    else {
        return Err(AppError::not_found("投递账号不存在"));
    };
    if account.owner_user_id != actor.id && !users::is_super_admin(actor) {
        return Err(AppError::not_found("投递账号不存在"));
    }
    Ok(account)
}

async fn require_account(state: &AppState, id: i64) -> Result<DeliveryAccount, AppError> {
    queries::delivery_accounts::find_by_id(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("投递账号不存在"))
}

async fn owned_recipient(
    state: &AppState,
    actor: &User,
    recipient_id: i64,
) -> Result<Recipient, AppError> {
    let Some(recipient) = queries::recipients::find_by_id(&state.pool, recipient_id).await? else {
        return Err(AppError::not_found("接收人不存在"));
    };
    if recipient.owner_user_id != actor.id && !users::is_super_admin(actor) {
        return Err(AppError::not_found("接收人不存在"));
    }
    Ok(recipient)
}

async fn require_recipient(state: &AppState, id: i64) -> Result<Recipient, AppError> {
    queries::recipients::find_by_id(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("接收人不存在"))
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

async fn owned_login_session(
    state: &AppState,
    actor: &User,
    session_id: i64,
) -> Result<crate::db::models::WechatLoginSession, AppError> {
    let Some(session) = queries::wechat_login_sessions::find_by_id(&state.pool, session_id).await?
    else {
        return Err(AppError::not_found("微信登录会话不存在"));
    };
    if session.owner_user_id != actor.id && !users::is_super_admin(actor) {
        return Err(AppError::not_found("微信登录会话不存在"));
    }
    Ok(session)
}

async fn require_login_session(
    state: &AppState,
    id: i64,
) -> Result<crate::db::models::WechatLoginSession, AppError> {
    queries::wechat_login_sessions::find_by_id(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::not_found("微信登录会话不存在"))
}

async fn owner_labels(state: &AppState, user_id: i64) -> Result<(String, String), AppError> {
    Ok(queries::users::find_by_id(&state.pool, user_id)
        .await?
        .map(|user| (user.email, user.name))
        .unwrap_or_default())
}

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

fn binding_provider(value: &str) -> Result<&'static str, AppError> {
    match value.trim() {
        "qq" => Ok(ACCOUNT_PROVIDER_QQ),
        "wechat" | "wechat_ilink" => Ok(ACCOUNT_PROVIDER_WECHAT_ILINK),
        _ => Err(AppError::validation("绑定平台仅支持 qq 或 wechat")),
    }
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

fn normalize_name<'a>(label: &str, value: &'a str, max: usize) -> Result<&'a str, AppError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(AppError::validation(format!("{label}不能为空")));
    }
    ensure_max(label, value, max)?;
    Ok(value)
}

fn ensure_max(label: &str, value: &str, max: usize) -> Result<(), AppError> {
    if value.chars().count() > max {
        return Err(AppError::validation(format!("{label}最长为 {max} 个字符")));
    }
    Ok(())
}

fn validate_qq_host(value: &str, allowed_hosts: &[String]) -> Result<String, AppError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(crate::services::qq::DEFAULT_HOST.to_string());
    }
    crate::services::qq::validate_host(value).map_err(AppError::validation)?;
    let host = url::Url::parse(value)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .ok_or_else(|| AppError::validation("QQ 接口地址格式非法"))?;
    let allowed = allowed_hosts
        .iter()
        .map(|item| item.trim().trim_end_matches('.').to_ascii_lowercase())
        .any(|item| item == host);
    if !allowed {
        return Err(AppError::validation("QQ 接口地址不在允许的主机列表中"));
    }
    Ok(value.trim_end_matches('/').to_string())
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
