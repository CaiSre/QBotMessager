//! 认证相关端点（`/api/auth`）。
//!
//! 约定：
//! - 响应体字段、状态码与中文错误信息；
//! - 会话 / OAuth / Passkey 的 Cookie 全部通过 [`crate::auth`] 下的子模块构造；
//! - 登录失败限速复用 [`crate::services::throttle::AttemptLimiter`]；
//! - 请求体解析失败统一返回 422（400 用于请求体过大，Passkey finish 的 flow 缺失/非法返回 400 过期提示），`detail` 为中文。
//!
//! 端点清单：
//! - `GET  /api/auth/providers`
//! - `GET  /api/auth/me`
//! - `PATCH /api/auth/me/name`、`PATCH /api/auth/me/email`、
//!   `PATCH /api/auth/me/password`、`POST /api/auth/me/password-code`
//! - `POST /api/auth/email-code`
//! - `POST /api/auth/password/reset`
//! - `POST /api/auth/login`、`POST /api/auth/logout`、`POST /api/auth/register`
//! - `POST /api/auth/oauth/{key}/prepare`、`GET /api/auth/oauth/{key}/start`、
//!   `GET  /api/auth/oauth/{key}/callback`
//! - `GET  /api/auth/oauth/identities`、`DELETE /api/auth/oauth/identities/{id}`
//! - `GET  /api/auth/passkey`、`DELETE /api/auth/passkey/{id}`
//! - `POST /api/auth/passkey/register/begin`、`POST /api/auth/passkey/register/finish`
//! - `POST /api/auth/passkey/login/begin`、`POST /api/auth/passkey/login/finish`

use actix_web::http::header::{LOCATION, USER_AGENT};
use actix_web::web;
use actix_web::{HttpRequest, HttpResponse};
use chrono::{NaiveDateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::MySqlPool;
use webauthn_rs_core::proto::{PublicKeyCredential, RegisterPublicKeyCredential};

use crate::auth::{oauth, passkey, sessions};
use crate::db::models::{ROLE_USER, STATUS_ACTIVE, User, WebauthnCredential};
use crate::db::queries;
use crate::error::AppError;
use crate::services::runtime_settings::RuntimeSettings;
use crate::services::{audit, email_codes, mail, users};
use crate::state::AppState;

/// 注册认证路由。
pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/api/auth")
            .app_data(json_config())
            .route("/providers", web::get().to(list_providers))
            .route("/me", web::get().to(me))
            .route("/me/verify", web::post().to(verify_identity))
            .route("/me/name", web::patch().to(update_name))
            .route("/me/email", web::patch().to(update_email))
            .route("/me/email-code", web::post().to(request_email_change_code))
            .route("/me/password", web::patch().to(update_password))
            .route("/me/password-code", web::post().to(request_password_code))
            .route("/email-code", web::post().to(request_email_code))
            .route("/password/reset", web::post().to(reset_password))
            .route("/login", web::post().to(login))
            .route("/logout", web::post().to(logout))
            .route("/register", web::post().to(register))
            .route(
                "/oauth/{provider_key}/prepare",
                web::post().to(oauth_prepare),
            )
            .route("/oauth/{provider_key}/start", web::get().to(oauth_start))
            .route(
                "/oauth/{provider_key}/callback",
                web::get().to(oauth_callback),
            )
            .route("/oauth/identities", web::get().to(list_oauth_identities))
            .route("/oauth/identities/{id}", web::delete().to(unlink_oauth))
            .route("/passkey", web::get().to(list_passkeys))
            .route("/passkey/{credential_id}", web::delete().to(delete_passkey))
            .route(
                "/passkey/register/begin",
                web::post().to(passkey_register_begin),
            )
            .route(
                "/passkey/register/finish",
                web::post().to(passkey_register_finish),
            )
            .route("/passkey/login/begin", web::post().to(passkey_login_begin))
            .route(
                "/passkey/login/finish",
                web::post().to(passkey_login_finish),
            ),
    );
}

// --------------------------------------------------------------------------- 请求体
//
// 请求体只负责反序列化；业务校验在各自的辅助函数或 services 中完成
// （失败返回 422，信息为中文）。

/// 登录：账号（用户名或邮箱）与密码。
#[derive(Debug, Deserialize)]
struct LoginIn {
    account: String,
    password: String,
}

/// 注册：邀请码、邮箱、密码，可选用户名与邮箱验证码。
#[derive(Debug, Deserialize)]
struct RegisterIn {
    invite_code: String,
    email: String,
    password: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    email_code: String,
}

/// 发送邮箱验证码。
#[derive(Debug, Deserialize)]
struct EmailCodeIn {
    email: String,
    purpose: String,
    #[serde(default)]
    invite_code: String,
}

/// 通过邮箱验证码重置密码。
#[derive(Debug, Deserialize)]
struct PasswordResetIn {
    email: String,
    code: String,
    new_password: String,
}

/// 修改用户名。
#[derive(Debug, Deserialize)]
struct NameIn {
    name: String,
}

/// 修改邮箱；已有密码的账号必须提供当前密码与新地址验证码。
#[derive(Debug, Deserialize)]
struct EmailChangeIn {
    email: String,
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    email_code: String,
}

/// 发送新邮箱验证码；必须验证当前密码。
#[derive(Debug, Deserialize)]
struct EmailChangeCodeIn {
    email: String,
    #[serde(default)]
    current_password: String,
}

/// 修改密码；无密码账号可改用邮箱验证码。
#[derive(Debug, Deserialize)]
struct PasswordChangeIn {
    #[serde(default)]
    current_password: String,
    new_password: String,
    #[serde(default)]
    email_code: String,
}

/// step-up 身份验证：只接受当前密码。
#[derive(Debug, Deserialize)]
struct VerifyIn {
    password: String,
}

/// Passkey 注册 / 登录完成：浏览器返回的凭据对象与本次流程的 flow。
///
/// `flow` 值来自 begin 响应外层的 `flow` 键，用于定位 `webauthn_*_{flow}`
/// 临时 Cookie，隔离同浏览器并行的流程；缺失、非字符串或格式非法由各
/// finish 处理器按会话过期 400 处理，而不是落成通用反序列化 422。
#[derive(Debug, Deserialize)]
struct PasskeyFinishIn {
    credential: Value,
    #[serde(default)]
    flow: Option<Value>,
}

/// OAuth prepare 请求体：短时保存邀请码，避免拼进跳转 URL。
#[derive(Debug, Default, Deserialize)]
struct OAuthPrepareIn {
    #[serde(default)]
    invite_code: String,
}

/// OAuth 回调查询参数；缺失时按空串处理。
#[derive(Debug, Deserialize)]
struct OAuthCallbackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

/// 请求体解析配置：错误映射复用 [`crate::error::json_payload_error`]。
fn json_config() -> web::JsonConfig {
    web::JsonConfig::default()
        // 认证请求体不含大文件；与管理员端不同，这里限制为 64 KiB。
        .limit(64 * 1024)
        .error_handler(|err, _req| crate::error::json_payload_error(err).into())
}

// --------------------------------------------------------------------- 元信息 / 会话

/// `GET /api/auth/providers`
async fn list_providers(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let settings = (*state.settings()).clone();
    let providers = queries::oauth::list_enabled(&state.pool).await?;
    let oauth_providers: Vec<Value> = providers
        .iter()
        .map(|provider| {
            json!({
                "key": &provider.key,
                "display_name": &provider.display_name,
            })
        })
        .collect();
    // Passkey 需要站点地址与 RP ID 同时可用；任一缺失时 begin/login 都会 503，
    // 因此这里不能只凭 rp_id 上报已启用。
    let rp_id = passkey::resolve_rp_id(settings.rp_id(), settings.public_base_url());
    let passkey_enabled =
        rp_id.is_some() && passkey::resolve_origin(settings.public_base_url()).is_some();

    Ok(HttpResponse::Ok().json(json!({
        "app_name": settings.app_name(),
        "registration_enabled": settings.register_enabled(),
        "password_enabled": true,
        "passkey_enabled": passkey_enabled,
        "email_code_enabled": mail::is_configured(&settings),
        "rp_id": rp_id.unwrap_or_default(),
        "oauth_providers": oauth_providers,
    })))
}

/// `GET /api/auth/me`
async fn me(req: HttpRequest, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    let passkey_count = passkey_store::count_for_user(&state.pool, user.id).await?;
    let verified = sessions::verified_at(&state.pool, &session_token(&state, &req)).await?;

    let mut payload = user_payload(&user);
    if let Value::Object(map) = &mut payload {
        map.insert("passkey_count".to_string(), json!(passkey_count));
        map.insert(
            "step_up_valid".to_string(),
            json!(sessions::step_up_valid(verified, Utc::now().naive_utc())),
        );
    }
    Ok(HttpResponse::Ok().json(payload))
}

/// `POST /api/auth/me/verify`
///
/// 敏感操作前的 step-up：验证当前密码并把本会话的 `verified_at` 刷新到现在。
async fn verify_identity(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<VerifyIn>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    if body.password.is_empty() {
        return Err(AppError::validation("请填写密码"));
    }
    validate_optional_password(&body.password)?;
    let ip = state.client_ip(&req);
    users::verify_current_password(&state.login_limiter, ip.as_deref(), &user, &body.password)
        .await?;
    sessions::mark_verified(
        &state.pool,
        &session_token(&state, &req),
        Utc::now().naive_utc(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

// ---------------------------------------------------------------------- 个人资料

/// `PATCH /api/auth/me/name`
async fn update_name(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<NameIn>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    let updated = users::update_profile_name(&state.pool, &user, &body.name).await?;
    Ok(HttpResponse::Ok().json(user_payload(&updated)))
}

/// `PATCH /api/auth/me/email`
async fn update_email(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<EmailChangeIn>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    validate_optional_password(&body.current_password)?;
    if !body.email_code.is_empty() {
        validate_code_field(&body.email_code)?;
    }
    let email = validate_email_input(&body.email)?;
    let token = session_token(&state, &req);
    let ip = state.client_ip(&req);
    let updated = users::update_profile_email(
        &state.pool,
        &state.login_limiter,
        &user,
        &email,
        &body.current_password,
        &body.email_code,
        &token,
        ip.as_deref(),
    )
    .await?;
    sessions::mark_verified(&state.pool, &token, Utc::now().naive_utc()).await?;
    audit_auth(
        &state,
        Some(updated.id),
        "auth.email.change",
        Some("user"),
        Some(updated.id.to_string()),
        json!({"email": &updated.email}),
        ip.as_deref(),
    )
    .await;
    Ok(HttpResponse::Ok().json(user_payload(&updated)))
}

/// `POST /api/auth/me/email-code`
///
/// 向新邮箱发送验证码；必须先验证当前密码，避免仅凭会话触发邮件。
async fn request_email_change_code(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<EmailChangeCodeIn>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    validate_optional_password(&body.current_password)?;
    let settings = (*state.settings()).clone();
    if !mail::is_configured(&settings) {
        return Err(AppError::configuration(
            "邮件服务未配置，请先在系统设置中配置 SMTP",
        ));
    }
    let email = validate_email_input(&body.email)?;
    if email == user.email {
        return Err(AppError::validation("新邮箱不能与当前邮箱相同"));
    }
    let ip = state.client_ip(&req);
    users::verify_current_password(
        &state.login_limiter,
        ip.as_deref(),
        &user,
        &body.current_password,
    )
    .await?;
    if queries::users::email_taken(&state.pool, &email, Some(user.id)).await? {
        return Err(AppError::conflict("该邮箱已被使用"));
    }
    // 与公开发码接口一致按来源限速：持有效账号的人不应能把改绑邮件发往任意地址。
    state
        .issue_limiter
        .try_acquire(ip.as_deref())
        .map_err(issue_limiter_error)?;
    let response = send_code(
        &state,
        &settings,
        &email,
        email_codes::PURPOSE_CHANGE_EMAIL,
        ip.as_deref(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(response))
}

/// `PATCH /api/auth/me/password`
async fn update_password(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<PasswordChangeIn>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    let settings = (*state.settings()).clone();
    // 无密码账号设置首个密码等同新增登录凭据，要求近期验证（重新登录）。
    if user.password_hash.is_none() {
        require_step_up(&state, &req).await?;
    }
    validate_optional_password(&body.current_password)?;
    validate_email_code_field(&body.email_code)?;
    let token = session_token(&state, &req);
    let ip = state.client_ip(&req);

    users::change_password(
        &state.pool,
        &state.login_limiter,
        &settings,
        &user,
        &body.current_password,
        &body.new_password,
        &body.email_code,
        &token,
        ip.as_deref(),
    )
    .await?;
    sessions::mark_verified(&state.pool, &token, Utc::now().naive_utc()).await?;
    audit_auth(
        &state,
        Some(user.id),
        "auth.password.change",
        Some("user"),
        Some(user.id.to_string()),
        json!({}),
        ip.as_deref(),
    )
    .await;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

/// `POST /api/auth/me/password-code`
async fn request_password_code(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    let settings = (*state.settings()).clone();
    if !mail::is_configured(&settings) {
        return Err(AppError::configuration(
            "邮件服务未配置，请先在系统设置中配置 SMTP",
        ));
    }
    if user.password_hash.is_some() {
        return Err(AppError::bad_request("账号已有密码，请直接修改密码"));
    }
    let ip = state.client_ip(&req);
    // 与其它发码入口一致按来源限速，避免单账号会话被用来高频触发邮件。
    state
        .issue_limiter
        .try_acquire(ip.as_deref())
        .map_err(issue_limiter_error)?;
    let response = send_code(
        &state,
        &settings,
        &user.email,
        email_codes::PURPOSE_SET_PASSWORD,
        ip.as_deref(),
    )
    .await?;
    Ok(HttpResponse::Ok().json(response))
}

/// `POST /api/auth/email-code`
async fn request_email_code(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<EmailCodeIn>,
) -> Result<HttpResponse, AppError> {
    // 请求体校验先于业务开关与邮件配置检查。
    let email = validate_email_input(&body.email)?;
    validate_email_code_purpose(&body.purpose)?;

    let settings = (*state.settings()).clone();
    if !mail::is_configured(&settings) {
        return Err(AppError::configuration(
            "邮件服务未配置，请先在系统设置中配置 SMTP",
        ));
    }
    if body.purpose == email_codes::PURPOSE_REGISTER && !settings.register_enabled() {
        return Err(AppError::forbidden("注册入口已关闭"));
    }

    // 按来源地址限速：未登录调用者不得对大量邮箱触发邮件发送。
    // 检查放在账号查询之前，限额内外响应一致，避免被用来枚举已注册邮箱。
    let ip = state.client_ip(&req);
    state
        .issue_limiter
        .try_acquire(ip.as_deref())
        .map_err(issue_limiter_error)?;

    if body.purpose == email_codes::PURPOSE_REGISTER {
        // 邀请码校验先于邮箱查询：无邀请码时，无论邮箱是否已注册都返回同一错误，
        // 避免把发码接口变成注册状态探测器。
        users::validate_invite(&state.pool, &body.invite_code, &email).await?;
        if queries::users::find_by_email(&state.pool, &email)
            .await?
            .is_some()
        {
            // 邮箱已注册时不发信；冷却与配额命中时必须与真实路径返回相同的 429，
            // 否则 200/429 的差异本身就是枚举信道。
            email_codes::check_issue_allowed(
                &state.pool,
                &email,
                &body.purpose,
                settings.email_code_resend_seconds(),
                settings.email_code_hourly_limit(),
            )
            .await?;
            return Ok(HttpResponse::Ok().json(code_response(&settings)));
        }
    } else {
        let existing = queries::users::find_by_email(&state.pool, &email).await?;
        if !existing.is_some_and(|user| user.status == STATUS_ACTIVE) {
            // 用户不存在或已停用时同样静默返回；冷却与配额判定与真实路径一致，
            // 避免用 200/429 的差异枚举账号。
            email_codes::check_issue_allowed(
                &state.pool,
                &email,
                &body.purpose,
                settings.email_code_resend_seconds(),
                settings.email_code_hourly_limit(),
            )
            .await?;
            return Ok(HttpResponse::Ok().json(code_response(&settings)));
        }
    }

    let response = send_code(&state, &settings, &email, &body.purpose, ip.as_deref()).await?;
    Ok(HttpResponse::Ok().json(response))
}

/// `POST /api/auth/password/reset`
async fn reset_password(
    state: web::Data<AppState>,
    body: web::Json<PasswordResetIn>,
) -> Result<HttpResponse, AppError> {
    let settings = (*state.settings()).clone();
    let email = validate_email_input(&body.email)?;
    // 验证码格式非法与码值错误走同一出口，不泄露验证码长度规则。
    users::reset_password(
        &state.pool,
        &settings,
        &email,
        &body.code,
        &body.new_password,
    )
    .await?;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

/// `POST /api/auth/login`
async fn login(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<LoginIn>,
) -> Result<HttpResponse, AppError> {
    let settings = (*state.settings()).clone();
    let ip = state.client_ip(&req);
    let user_agent = user_agent(&req);

    let session = match users::login(
        &state.pool,
        &state.login_limiter,
        &settings,
        &body.account,
        &body.password,
        ip.as_deref(),
        user_agent,
    )
    .await
    {
        Ok(session) => session,
        Err(err) => {
            let account: String = body.account.chars().take(128).collect();
            audit_auth(
                &state,
                None,
                "auth.login_failed",
                Some("user"),
                None,
                json!({"account": account, "reason": err.detail()}),
                ip.as_deref(),
            )
            .await;
            return Err(err);
        }
    };
    audit_auth(
        &state,
        Some(session.user.id),
        "auth.login",
        Some("user"),
        Some(session.user.id.to_string()),
        json!({"method": "password"}),
        ip.as_deref(),
    )
    .await;

    let cookie = sessions::session_cookie(
        settings.cookie_name(),
        &session.token,
        settings.session_ttl_hours(),
        state.cookie_secure(&req),
    );
    Ok(HttpResponse::Ok()
        .cookie(cookie)
        .json(user_payload(&session.user)))
}

/// `POST /api/auth/logout`
async fn logout(req: HttpRequest, state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let token = session_token(&state, &req);
    let actor = sessions::resolve_session(&state.pool, &token).await?;
    if actor
        .as_ref()
        .is_some_and(|user| user.status != STATUS_ACTIVE)
    {
        return Err(AppError::forbidden("账号已停用"));
    }
    sessions::revoke_session(&state.pool, &token).await?;
    let ip = state.client_ip(&req);
    audit_auth(
        &state,
        actor.as_ref().map(|user| user.id),
        "auth.logout",
        Some("user"),
        actor.as_ref().map(|user| user.id.to_string()),
        json!({}),
        ip.as_deref(),
    )
    .await;
    let cookie_name = state.settings().cookie_name().to_string();
    let secure = state.cookie_secure(&req);
    let mut response = HttpResponse::Ok();
    for cookie in sessions::clear_session_cookies(&cookie_name, secure) {
        response.cookie(cookie);
    }
    Ok(response.json(json!({ "ok": true })))
}

/// `POST /api/auth/register`
async fn register(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<RegisterIn>,
) -> Result<HttpResponse, AppError> {
    let settings = (*state.settings()).clone();
    validate_email_code_field(&body.email_code)?;
    let email = validate_email_input(&body.email)?;
    let ip = state.client_ip(&req);
    let user_agent = user_agent(&req);

    // 注册单独占一个来源桶：与发码共用额度时，任一端点的流量都能把另一个
    // 锁死一小时。邀请码校验在 users::register 内完成，不限速则这里会成为
    // 邀请码的在线爆破入口；注册入口关闭时直接跳过，避免关闭的入口白耗额度。
    if settings.register_enabled() {
        let source = format!("register:{}", ip.as_deref().unwrap_or("-"));
        if let Err(wait) = state.issue_limiter.try_acquire(Some(&source)) {
            let seconds = wait.as_secs().max(1);
            return Err(AppError::rate_limited(
                format!("注册请求过于频繁，请 {seconds} 秒后再试"),
                seconds,
            ));
        }
    }

    let session = users::register(
        &state.pool,
        &settings,
        users::RegisterInput {
            email: &email,
            password: &body.password,
            name: &body.name,
            invite_code: &body.invite_code,
            email_code: Some(body.email_code.as_str()),
        },
        ip.as_deref(),
        user_agent,
    )
    .await?;
    audit_auth(
        &state,
        Some(session.user.id),
        "auth.register",
        Some("user"),
        Some(session.user.id.to_string()),
        json!({"method": "password"}),
        ip.as_deref(),
    )
    .await;

    let cookie = sessions::session_cookie(
        settings.cookie_name(),
        &session.token,
        settings.session_ttl_hours(),
        state.cookie_secure(&req),
    );
    Ok(HttpResponse::Ok()
        .cookie(cookie)
        .json(user_payload(&session.user)))
}

// ----------------------------------------------------------------------- OAuth2

/// `POST /api/auth/oauth/{key}/prepare`
///
/// 把首次注册邀请码写入短时 HttpOnly Cookie，随后前端再跳转 `start`，
/// 避免邀请码出现在可被历史/日志记录的 URL 中。
async fn oauth_prepare(
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
    body: web::Json<OAuthPrepareIn>,
) -> Result<HttpResponse, AppError> {
    let provider_key = path.into_inner();
    // 提前校验提供方存在且启用，避免用户填完邀请码才在 start 收到 404。
    queries::oauth::find_enabled_by_key(&state.pool, &provider_key)
        .await?
        .ok_or_else(|| AppError::not_found("提供方不存在或未启用"))?;

    let invite_code = body.invite_code.trim();
    if invite_code.chars().count() > users::INVITE_CODE_MAX {
        return Err(AppError::validation(format!(
            "邀请码最长 {} 个字符",
            users::INVITE_CODE_MAX
        )));
    }
    if !invite_code.is_empty() && !oauth::is_valid_invite_code(invite_code) {
        return Err(AppError::validation(
            "邀请码只能包含字母、数字、下划线和连字符",
        ));
    }

    let secure = state.cookie_secure(&req);
    let mut response = HttpResponse::Ok();
    if invite_code.is_empty() {
        response.cookie(oauth::clear_pending_invite(secure));
    } else {
        response.cookie(oauth::pending_invite_cookie(
            secure,
            &provider_key,
            invite_code,
        ));
    }
    Ok(response.json(json!({"ok": true})))
}

/// `GET /api/auth/oauth/{key}/start`
async fn oauth_start(
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
) -> Result<HttpResponse, AppError> {
    let provider_key = path.into_inner();
    let provider = queries::oauth::find_enabled_by_key(&state.pool, &provider_key)
        .await?
        .ok_or_else(|| AppError::not_found("提供方不存在或未启用"))?;

    // 只做一次可解密性校验：结果不写回实体。
    let _client_secret = oauth::client_secret(&provider, state.config.app_secret_key.as_deref())?;
    let settings = (*state.settings()).clone();
    // 只认 prepare 写入、且与当前 provider 绑定的短时 Cookie；邀请码绝不从 URL 读取。
    let secure = state.cookie_secure(&req);
    let invite_code = oauth::read_pending_invite(&req, &provider_key, secure);

    let origin = request_origin(&settings)?;
    let redirect_uri = oauth::redirect_uri(&origin, &provider.key);
    // flow 编码进 state 参数与 Cookie 名后缀，同一浏览器的并行流程互不覆盖。
    let flow = oauth::new_flow();
    let state_value = oauth::new_state();
    let url =
        oauth::build_authorize_url(&provider, &redirect_uri, &format!("{flow}.{state_value}"));

    // 已登录用户发起的流程按「绑定」处理：回调据此把第三方账号挂到当前用户，
    // 而不是走登录/自动注册分支。
    let session_user = sessions::resolve_session(&state.pool, &session_token(&state, &req)).await?;
    if session_user
        .as_ref()
        .is_some_and(|user| user.status != STATUS_ACTIVE)
    {
        return Err(AppError::forbidden("账号已停用"));
    }
    if session_user.is_some() && require_step_up(&state, &req).await.is_err() {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("oauth", "fail")
            .append_pair("message", "请重新验证身份后再绑定第三方账号")
            .finish();
        return Ok(HttpResponse::Found()
            .append_header((LOCATION, format!("/security?{query}")))
            .finish());
    }
    let mut response = HttpResponse::Found()
        .append_header((LOCATION, url))
        .finish();
    let cookie_result = response
        .add_cookie(&oauth::state_cookie(secure, &flow, &state_value))
        .and_then(|()| response.add_cookie(&oauth::provider_cookie(secure, &flow, &provider.key)))
        .and_then(|()| {
            if session_user.is_some() {
                response.add_cookie(&oauth::link_cookie(secure, &flow))
            } else {
                Ok(())
            }
        })
        .and_then(|()| {
            if invite_code.is_empty() {
                Ok(())
            } else {
                response.add_cookie(&oauth::invite_cookie(secure, &flow, &invite_code))
            }
        })
        // 邀请码已转移到本次 flow 的 Cookie，pending 是一次性凭据，立即失效。
        .and_then(|()| response.add_cookie(&oauth::clear_pending_invite(secure)));
    cookie_result.map_err(|_| AppError::internal("响应构造失败"))?;
    Ok(response)
}

/// `GET /api/auth/oauth/{key}/callback`
///
/// 浏览器直达端点：失败时返回真实状态码与 `{"detail": ...}`，并清理当前 flow
/// 的临时 Cookie；成功登录或绑定仍 302 跳转。
async fn oauth_callback(
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
    query: web::Query<OAuthCallbackQuery>,
) -> HttpResponse {
    let provider_key_path = path.into_inner();
    // 失败路径的 Cookie 清理以 query.state 解析出的 flow 为准；
    // 能解析则清对应流程的临时 Cookie，解析不出则不清。
    let (failure_flow, _) = oauth::split_state_param(&query.state);
    let result = oauth_callback_inner(&req, &state, &provider_key_path, &query).await;
    match result {
        Ok(response) => response,
        Err(err) => oauth_failure_response(state.cookie_secure(&req), &failure_flow, &err),
    }
}

/// 回调主逻辑；错误统一交给外层按状态码返回。
async fn oauth_callback_inner(
    req: &HttpRequest,
    state: &web::Data<AppState>,
    path: &str,
    query: &OAuthCallbackQuery,
) -> Result<HttpResponse, AppError> {
    let provider_key = path.to_string();
    // state 参数格式为 "{flow16}.{state32}"：flow 决定读哪组 Cookie；
    // 缺 '.' 时 flow 为空，回退到不带后缀的名，校验自然失败而非 panic。
    let (flow, state_body) = oauth::split_state_param(&query.state);
    let settings = (*state.settings()).clone();
    let secure = state.cookie_secure(req);
    let cookie_state = oauth::read_cookie(req, oauth::STATE_COOKIE, &flow, secure);
    let cookie_provider = oauth::read_cookie(req, oauth::PROVIDER_COOKIE, &flow, secure);
    oauth::validate_state(state_body, &cookie_state, &cookie_provider, &provider_key)?;
    if query.code.is_empty() {
        return Err(AppError::bad_request("缺少授权码"));
    }

    let provider = queries::oauth::find_enabled_by_key(&state.pool, &provider_key)
        .await?
        .ok_or_else(|| AppError::not_found("提供方不存在或未启用"))?;
    let client_secret = oauth::client_secret(&provider, state.config.app_secret_key.as_deref())?;

    let origin = request_origin(&settings)?;
    let redirect_uri = oauth::redirect_uri(&origin, &provider.key);

    let token_data = oauth::exchange_code(
        &state.http,
        &provider,
        &query.code,
        &redirect_uri,
        &client_secret,
    )
    .await?;
    let access_token = token_data
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let profile = oauth::fetch_profile(&state.http, &provider, &access_token).await?;

    let now = Utc::now().naive_utc();
    let identity =
        queries::oauth::find_identity(&state.pool, &provider.key, &profile.provider_user_id)
            .await?;
    // 邮箱信任必须同时满足：管理端确认该提供方会验证邮箱，且本次响应明确标记已验证。
    let email_verified = provider.email_verified && profile.email_verified;

    // 绑定分支：start 时带会话；回调时 link Cookie 仍在但会话失效必须失败，
    // 不能降级登录或注册，否则会绕过 step-up 绑定语义。
    let link_requested = !oauth::read_cookie(req, oauth::LINK_COOKIE, &flow, secure).is_empty();
    let link_user = if link_requested {
        match sessions::resolve_session(&state.pool, &session_token(state, req)).await? {
            Some(user) => Some(user),
            None => {
                return Err(AppError::unauthorized(
                    "登录状态已失效，请重新登录后再绑定第三方账号",
                ));
            }
        }
    } else {
        None
    };
    if let Some(current) = link_user {
        if current.status != STATUS_ACTIVE {
            return Err(AppError::forbidden("账号不可用"));
        }
        return match identity {
            // 已绑定在当前用户名下：视为成功，直接回用户中心。
            Some(found) if found.user_id == current.id => Ok(oauth_done_redirect(
                secure,
                &flow,
                false,
                "该账号已绑定，无需重复操作",
            )),
            // 被其他用户绑定：不允许接管。
            Some(_) => Err(AppError::conflict(
                "该第三方账号已绑定到其他用户，无法重复绑定",
            )),
            None => {
                queries::oauth::insert_identity(
                    &state.pool,
                    &queries::oauth::NewAuthIdentity {
                        user_id: current.id,
                        provider: &provider.key,
                        provider_user_id: &profile.provider_user_id,
                        provider_login: Some(&profile.login),
                        created_at: now,
                    },
                )
                .await?;
                audit_auth(
                    state,
                    Some(current.id),
                    "auth.oauth.bind",
                    Some("oauth_identity"),
                    Some(profile.provider_user_id.clone()),
                    json!({"provider": &provider.key}),
                    state.client_ip(req).as_deref(),
                )
                .await;
                Ok(oauth_done_redirect(secure, &flow, true, "绑定成功"))
            }
        };
    }

    let identity_exists = identity.is_some();
    // 自动注册分支会在建号事务内一并绑定身份；外层兜底插入须跳过该路径，
    // 否则同一身份会被插入两次并撞唯一索引。
    let mut identity_created_in_tx = false;

    let user = if let Some(identity) = identity {
        queries::users::find_by_id(&state.pool, identity.user_id).await?
    } else {
        let existing = match profile.email.as_deref() {
            Some(email) => {
                queries::users::find_by_email(&state.pool, &email.to_lowercase()).await?
            }
            None => None,
        };
        match existing {
            Some(found) => {
                // 自动关联要求管理端信任该提供方的邮箱、且本次响应确认邮箱已验证。
                if !email_verified {
                    return Err(AppError::conflict(
                        "该邮箱已存在本地账号，但提供方邮箱未通过可信验证，无法自动关联；请改用密码登录",
                    ));
                }
                Some(found)
            }
            None => {
                if !settings.register_enabled() {
                    return Err(AppError::forbidden(
                        "未找到关联账号，且注册入口已关闭，请联系管理员邀请",
                    ));
                }
                if !email_verified {
                    return Err(AppError::forbidden(
                        "提供方邮箱未通过可信验证，无法创建账号；请联系管理员",
                    ));
                }
                let Some(email) = profile.email.as_deref() else {
                    return Err(AppError::bad_request("提供方未返回邮箱，无法创建账号"));
                };
                let invite_code = oauth::read_cookie(req, oauth::INVITE_COOKIE, &flow, secure);
                if invite_code.is_empty() {
                    return Err(AppError::forbidden(
                        "首次通过 OAuth 登录需要邀请码，请返回登录页填写",
                    ));
                }
                let email_lower = email.to_lowercase();
                let invite =
                    users::validate_invite(&state.pool, &invite_code, &email_lower).await?;
                let preferred = profile
                    .name
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .unwrap_or(profile.login.as_str());
                let name = users::unique_name(&state.pool, preferred).await?;
                let new_user = queries::users::NewUser {
                    email: &email_lower,
                    name: &name,
                    password_hash: None,
                    role: ROLE_USER,
                    status: STATUS_ACTIVE,
                    created_at: now,
                };
                // 建号与身份绑定同一事务提交，任一步失败整体回滚，避免产生
                // 没有任何登录凭据的孤儿账号。
                let mut tx = state.pool.begin().await?;
                users::consume_invite(&mut tx, invite.id, now).await?;
                let user_id = queries::users::insert(&mut *tx, &new_user).await?;
                queries::oauth::insert_identity(
                    &mut *tx,
                    &queries::oauth::NewAuthIdentity {
                        user_id,
                        provider: &provider.key,
                        provider_user_id: &profile.provider_user_id,
                        provider_login: Some(&profile.login),
                        created_at: now,
                    },
                )
                .await?;
                tx.commit().await?;
                identity_created_in_tx = true;
                Some(User {
                    id: user_id,
                    email: email_lower,
                    name,
                    password_hash: None,
                    role: ROLE_USER.to_string(),
                    status: STATUS_ACTIVE.to_string(),
                    last_login_at: None,
                    created_at: now,
                })
            }
        }
    };

    let Some(user) = user else {
        return Err(AppError::forbidden("账号不可用"));
    };
    if user.status != STATUS_ACTIVE {
        return Err(AppError::forbidden("账号不可用"));
    }

    // 已有账号但尚未绑定身份：绑定动作在账号确认可用之后单独提交。
    // 注册事务里已绑定的不算，避免重复插入撞唯一索引。
    if !identity_exists && !identity_created_in_tx {
        queries::oauth::insert_identity(
            &state.pool,
            &queries::oauth::NewAuthIdentity {
                user_id: user.id,
                provider: &provider.key,
                provider_user_id: &profile.provider_user_id,
                provider_login: Some(&profile.login),
                created_at: now,
            },
        )
        .await?;
        audit_auth(
            state,
            Some(user.id),
            "auth.oauth.bind",
            Some("oauth_identity"),
            Some(profile.provider_user_id.clone()),
            json!({"provider": &provider.key}),
            state.client_ip(req).as_deref(),
        )
        .await;
    }

    let ip = state.client_ip(req);
    if identity_created_in_tx {
        audit_auth(
            state,
            Some(user.id),
            "auth.register_oauth",
            Some("user"),
            Some(user.id.to_string()),
            json!({"provider": &provider.key}),
            ip.as_deref(),
        )
        .await;
    }
    audit_auth(
        state,
        Some(user.id),
        "auth.login_oauth",
        Some("user"),
        Some(user.id.to_string()),
        json!({"provider": &provider.key}),
        ip.as_deref(),
    )
    .await;
    let token = sessions::create_session(
        &state.pool,
        &user,
        settings.session_ttl_hours(),
        ip.as_deref(),
        user_agent(req),
    )
    .await?;
    let cookie = sessions::session_cookie(
        settings.cookie_name(),
        &token,
        settings.session_ttl_hours(),
        state.cookie_secure(req),
    );

    let mut response = HttpResponse::Found()
        .append_header((LOCATION, "/"))
        .cookie(cookie)
        .finish();
    for cookie in oauth::clear_flow_cookies(secure, &flow) {
        response
            .add_cookie(&cookie)
            .map_err(|_| AppError::internal("响应构造失败"))?;
    }
    Ok(response)
}

/// 绑定流程结束后的跳转：带结果参数跳回安全设置页。
///
/// 只清除当前 flow 对应的临时 Cookie；其它并行流程的残留按 Max-Age 自然过期。
fn oauth_done_redirect(secure: bool, flow: &str, ok: bool, message: &str) -> HttpResponse {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("oauth", if ok { "ok" } else { "fail" })
        .append_pair("message", message)
        .finish();
    let mut response = HttpResponse::Found()
        .append_header((LOCATION, format!("/security?{query}")))
        .finish();
    for cookie in oauth::clear_flow_cookies(secure, flow) {
        // 清除指令不合法只影响本次跳转的 Cookie 清理，不改变登录结果。
        let _ = response.add_cookie(&cookie);
    }
    response
}

/// 回调失败响应：保留真实错误状态码与 `{"detail": ...}` 响应体，并清理当前 flow 的临时 Cookie。
///
/// flow 为空（state 无法解析出 flow）时不下发任何清除指令，
/// 避免误清其它并行流程仍在使用的 Cookie。
fn oauth_failure_response(secure: bool, flow: &str, err: &AppError) -> HttpResponse {
    tracing::warn!(
        status = %actix_web::ResponseError::status_code(err),
        error = %err,
        "OAuth 回调失败"
    );
    let mut response = actix_web::ResponseError::error_response(err);
    if !flow.is_empty() {
        for cookie in oauth::clear_flow_cookies(secure, flow) {
            let _ = response.add_cookie(&cookie);
        }
    }
    response
}

/// `GET /api/auth/oauth/identities`
async fn list_oauth_identities(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    let rows = queries::oauth::list_identities_for_user(&state.pool, user.id).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "provider": &row.provider,
                "provider_login": &row.provider_login,
                "created_at": &row.created_at,
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `DELETE /api/auth/oauth/identities/{id}`
///
/// 解绑前确保账号仍保有至少一种登录方式：密码、通行密钥或其他第三方绑定；
/// 否则仅剩这一条绑定会被删光，账号将无法登录。
async fn unlink_oauth(
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    require_step_up(&state, &req).await?;
    let identity_id = path
        .into_inner()
        .parse::<i64>()
        .map_err(|_| AppError::validation("绑定 ID 非法"))?;

    let record = queries::oauth::find_identity_by_id(&state.pool, identity_id).await?;
    if record.as_ref().map(|row| row.user_id) != Some(user.id) {
        return Err(AppError::not_found("绑定不存在"));
    }

    // 检查与删除必须在同一事务里并锁住用户行：否则并发解绑唯一的 OAuth 身份与
    // 删除唯一的通行密钥会各自通过检查，最终账号一条登录方式都不剩。
    let mut tx = state.pool.begin().await?;
    let has_password: Option<String> =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ? FOR UPDATE")
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
    let passkey_count = passkey_store::count_for_user(&mut *tx, user.id).await?;
    let identity_count = queries::oauth::count_identities_for_user(&mut *tx, user.id).await?;
    if has_password.is_none() && passkey_count == 0 && identity_count <= 1 {
        return Err(AppError::conflict(
            "解绑后账号将没有任何登录方式，请先设置密码或通行密钥",
        ));
    }

    queries::oauth::delete_identity(&mut *tx, identity_id).await?;
    tx.commit().await?;
    let ip = state.client_ip(&req);
    audit_auth(
        &state,
        Some(user.id),
        "auth.oauth.unbind",
        Some("oauth_identity"),
        Some(identity_id.to_string()),
        record
            .as_ref()
            .map(|row| json!({"provider": &row.provider, "provider_login": &row.provider_login}))
            .unwrap_or_else(|| json!({})),
        ip.as_deref(),
    )
    .await;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

// ---------------------------------------------------------------------- Passkey

/// `GET /api/auth/passkey`
async fn list_passkeys(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    let rows = passkey_store::list_for_user(&state.pool, user.id).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "label": &row.label,
                "device_type": row.device_type.as_deref(),
                "backed_up": row.backed_up,
                "created_at": &row.created_at,
                "last_used_at": row.last_used_at.as_ref(),
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/auth/passkey/register/begin`
async fn passkey_register_begin(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    require_step_up(&state, &req).await?;
    let settings = (*state.settings()).clone();
    let secure = state.cookie_secure(&req);
    let rp_id = request_rp_id(&settings)?;
    let origin = request_origin(&settings)?;
    let begin = passkey::registration_options(
        &rp_id,
        settings.rp_name(),
        &origin,
        user.id,
        &user.email,
        settings.passkey_require_uv(),
    )?;
    let flow = passkey::new_flow();
    let mut body = begin.options;
    // flow 并入 options JSON 外层（前端 unwrap 只取 publicKey，外层多键安全）。
    if let Some(obj) = body.as_object_mut() {
        obj.insert("flow".into(), json!(flow));
    }

    Ok(HttpResponse::Ok()
        .cookie(passkey::challenge_cookie(secure, &flow, &begin.challenge))
        .cookie(passkey::user_cookie(secure, &flow, user.id))
        .cookie(passkey::state_cookie(secure, &flow, &begin.state))
        .json(body))
}

/// `POST /api/auth/passkey/register/finish`
///
/// 统一出口：无论校验成败都清掉 ceremony Cookie，challenge 只允许提交一次。
async fn passkey_register_finish(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<PasskeyFinishIn>,
) -> Result<HttpResponse, AppError> {
    let secure = state.cookie_secure(&req);
    let flow = finish_flow(&body.flow).map(str::to_string);
    match passkey_register_finish_inner(&req, &state, &body).await {
        Ok(response) => Ok(response),
        Err(err) => Ok(passkey_finish_error(secure, flow.as_deref(), err)),
    }
}

async fn passkey_register_finish_inner(
    req: &HttpRequest,
    state: &web::Data<AppState>,
    body: &PasskeyFinishIn,
) -> Result<HttpResponse, AppError> {
    let user = require_user(state, req).await?;
    require_step_up(state, req).await?;
    let settings = (*state.settings()).clone();
    let secure = state.cookie_secure(req);
    let flow =
        finish_flow(&body.flow).ok_or_else(|| AppError::bad_request("注册会话已过期，请重试"))?;
    let raw_challenge = passkey::read_cookie(req, passkey::CHALLENGE_COOKIE, flow, secure);
    let cookie_user = passkey::read_cookie(req, passkey::USER_COOKIE, flow, secure);
    if raw_challenge.is_empty() || cookie_user != user.id.to_string() {
        return Err(AppError::bad_request("注册会话已过期，请重试"));
    }
    let state_cookie = passkey::read_cookie(req, passkey::STATE_COOKIE, flow, secure);
    if state_cookie.is_empty() {
        return Err(AppError::bad_request("注册会话已过期，请重试"));
    }
    if !body.credential.is_object() {
        return Err(AppError::validation("credential 必须是 JSON 对象"));
    }

    let challenge = passkey::b64url_decode(&raw_challenge)
        .map_err(|_| AppError::bad_request("注册会话已过期，请重试"))?;
    let credential: RegisterPublicKeyCredential =
        serde_json::from_value(body.credential.clone())
            .map_err(|err| AppError::bad_request(format!("Passkey 校验失败：{err}")))?;

    let rp_id = request_rp_id(&settings)?;
    let origin = request_origin(&settings)?;
    let result = passkey::verify_registration(
        &credential,
        &challenge,
        &rp_id,
        settings.rp_name(),
        &origin,
        &state_cookie,
    )?;

    if passkey_store::find_by_credential_id(&state.pool, &result.credential_id)
        .await?
        .is_some()
    {
        return Err(AppError::conflict("该 Passkey 已绑定"));
    }

    let transports = passkey_transports(&body.credential);
    let label = passkey_label(&body.credential);
    passkey_store::insert(
        &state.pool,
        passkey_store::NewPasskey {
            user_id: user.id,
            credential_id: &result.credential_id,
            public_key: &result.public_key,
            sign_count: result.sign_count,
            aaguid: &result.aaguid,
            transports: transports.as_ref(),
            device_type: &result.device_type,
            backed_up: result.backed_up,
            user_verified: result.user_verified,
            registration_policy: &result.registration_policy,
            label: &label,
            created_at: Utc::now().naive_utc(),
        },
    )
    .await?;
    let ip = state.client_ip(req);
    audit_auth(
        state,
        Some(user.id),
        "auth.passkey.add",
        Some("passkey"),
        Some(passkey::b64url_encode(&result.credential_id)),
        json!({"device_type": &result.device_type, "user_verified": result.user_verified}),
        ip.as_deref(),
    )
    .await;

    let mut response = HttpResponse::Ok();
    for cookie in passkey::clear_passkey_cookies(secure, flow) {
        response.cookie(cookie);
    }
    Ok(response.json(json!({ "ok": true })))
}

/// `DELETE /api/auth/passkey/{id}`
async fn delete_passkey(
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
) -> Result<HttpResponse, AppError> {
    let user = require_user(&state, &req).await?;
    require_step_up(&state, &req).await?;
    let credential_id = path
        .into_inner()
        .parse::<i64>()
        .map_err(|_| AppError::validation("凭证 ID 非法"))?;

    let record = passkey_store::find_by_id(&state.pool, credential_id).await?;
    if record.as_ref().map(|row| row.user_id) != Some(user.id) {
        return Err(AppError::not_found("凭证不存在"));
    }

    // 与 OAuth 解绑一致：检查与删除同一事务并锁住用户行，避免并发删掉最后两种凭据。
    let mut tx = state.pool.begin().await?;
    let has_password: Option<String> =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ? FOR UPDATE")
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
    let passkey_count = passkey_store::count_for_user(&mut *tx, user.id).await?;
    let identity_count = queries::oauth::count_identities_for_user(&mut *tx, user.id).await?;
    if has_password.is_none() && passkey_count <= 1 && identity_count == 0 {
        return Err(AppError::conflict(
            "删除后账号将没有任何登录方式，请先设置密码或绑定第三方账号",
        ));
    }

    passkey_store::delete(&mut *tx, credential_id).await?;
    tx.commit().await?;
    let ip = state.client_ip(&req);
    audit_auth(
        &state,
        Some(user.id),
        "auth.passkey.delete",
        Some("passkey"),
        Some(credential_id.to_string()),
        record
            .as_ref()
            .map(|row| json!({"label": &row.label}))
            .unwrap_or_else(|| json!({})),
        ip.as_deref(),
    )
    .await;
    Ok(HttpResponse::Ok().json(json!({ "ok": true })))
}

/// `POST /api/auth/passkey/login/begin`
async fn passkey_login_begin(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let settings = (*state.settings()).clone();
    let secure = state.cookie_secure(&req);
    let rp_id = request_rp_id(&settings)?;
    let origin = request_origin(&settings)?;
    let begin = passkey::authentication_options(
        &rp_id,
        settings.rp_name(),
        &origin,
        settings.passkey_require_uv(),
    )?;
    let flow = passkey::new_flow();
    let mut body = begin.options;
    // flow 并入 options JSON 外层（前端 unwrap 只取 publicKey，外层多键安全）。
    if let Some(obj) = body.as_object_mut() {
        obj.insert("flow".into(), json!(flow));
    }

    Ok(HttpResponse::Ok()
        .cookie(passkey::challenge_cookie(secure, &flow, &begin.challenge))
        .cookie(passkey::state_cookie(secure, &flow, &begin.state))
        .json(body))
}

/// `POST /api/auth/passkey/login/finish`
///
/// 统一出口：无论校验成败都清掉 ceremony Cookie，challenge 只允许提交一次。
async fn passkey_login_finish(
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<PasskeyFinishIn>,
) -> Result<HttpResponse, AppError> {
    let secure = state.cookie_secure(&req);
    let flow = finish_flow(&body.flow).map(str::to_string);
    match passkey_login_finish_inner(&req, &state, &body).await {
        Ok(response) => Ok(response),
        Err(err) => Ok(passkey_finish_error(secure, flow.as_deref(), err)),
    }
}

async fn passkey_login_finish_inner(
    req: &HttpRequest,
    state: &web::Data<AppState>,
    body: &PasskeyFinishIn,
) -> Result<HttpResponse, AppError> {
    let settings = (*state.settings()).clone();
    let secure = state.cookie_secure(req);
    let flow =
        finish_flow(&body.flow).ok_or_else(|| AppError::bad_request("登录会话已过期，请重试"))?;
    let raw_challenge = passkey::read_cookie(req, passkey::CHALLENGE_COOKIE, flow, secure);
    if raw_challenge.is_empty() {
        return Err(AppError::bad_request("登录会话已过期，请重试"));
    }
    let state_cookie = passkey::read_cookie(req, passkey::STATE_COOKIE, flow, secure);
    if state_cookie.is_empty() {
        return Err(AppError::bad_request("登录会话已过期，请重试"));
    }
    if !body.credential.is_object() {
        return Err(AppError::validation("credential 必须是 JSON 对象"));
    }

    let raw_id = body
        .credential
        .get("id")
        .or_else(|| body.credential.get("rawId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let credential_id =
        passkey::b64url_decode(raw_id).map_err(|_| AppError::bad_request("凭证格式非法"))?;
    let record = passkey_store::find_by_credential_id(&state.pool, &credential_id)
        .await?
        .ok_or_else(|| AppError::unauthorized("该 Passkey 未绑定"))?;

    let challenge = passkey::b64url_decode(&raw_challenge)
        .map_err(|_| AppError::bad_request("登录会话已过期，请重试"))?;
    let credential: PublicKeyCredential = serde_json::from_value(body.credential.clone())
        .map_err(|err| AppError::unauthorized(format!("Passkey 校验失败：{err}")))?;

    let rp_id = request_rp_id(&settings)?;
    let origin = request_origin(&settings)?;
    let result = passkey::verify_authentication(
        &credential,
        &challenge,
        &rp_id,
        settings.rp_name(),
        &origin,
        &state_cookie,
        passkey::StoredCredential {
            credential_id: &record.credential_id,
            public_key: &record.public_key,
            sign_count: record.sign_count,
            device_type: record.device_type.as_deref(),
            backed_up: record.backed_up,
            user_verified: record.user_verified,
            // 当前设置要求 UV 时覆盖为 Required；否则沿用注册策略，避免历史
            // Required 凭据因关闭设置被悄悄降级。
            registration_policy: if settings.passkey_require_uv() {
                "required"
            } else {
                &record.registration_policy
            },
        },
    )?;

    let Some(user) = queries::users::find_by_id(&state.pool, record.user_id).await? else {
        return Err(AppError::forbidden("账号不可用"));
    };
    if user.status != STATUS_ACTIVE {
        return Err(AppError::forbidden("账号不可用"));
    }

    passkey_store::update_usage(
        &state.pool,
        record.id,
        i64::from(result.new_sign_count),
        Utc::now().naive_utc(),
        &result.device_type,
        result.backed_up,
    )
    .await?;

    let ip = state.client_ip(req);
    audit_auth(
        state,
        Some(user.id),
        "auth.login_passkey",
        Some("passkey"),
        Some(record.id.to_string()),
        json!({"user_verified": result.user_verified}),
        ip.as_deref(),
    )
    .await;
    let token = sessions::create_session(
        &state.pool,
        &user,
        settings.session_ttl_hours(),
        ip.as_deref(),
        user_agent(req),
    )
    .await?;
    let cookie = sessions::session_cookie(
        settings.cookie_name(),
        &token,
        settings.session_ttl_hours(),
        state.cookie_secure(req),
    );

    let mut response = HttpResponse::Ok();
    response.cookie(cookie);
    for cookie in passkey::clear_passkey_cookies(secure, flow) {
        response.cookie(cookie);
    }
    Ok(response.json(json!({ "ok": true })))
}

/// finish 的失败出口：保持错误状态码与响应体，并按 flow 清掉 ceremony Cookie。
///
/// 失败后前端会重新走 begin；旧 Cookie 留着只会让同一个 challenge 在有效期内被
/// 反复提交，把「单次使用」降级成「每 5 分钟一次」。
fn passkey_finish_error(secure: bool, flow: Option<&str>, err: AppError) -> HttpResponse {
    use actix_web::ResponseError;

    let mut response = err.error_response();
    if let Some(flow) = flow {
        for cookie in passkey::clear_passkey_cookies(secure, flow) {
            response.add_cookie(&cookie).ok();
        }
    }
    response
}

/// 校验 finish 请求体里的 flow，通过则原样返回。
///
/// flow 会被拼进 Cookie 名，必须先收紧为 `new_flow` 的输出格式，
/// 防止任意字符串进入 Set-Cookie 头。缺失、非字符串与格式非法统一视为无效。
fn finish_flow(flow: &Option<Value>) -> Option<&str> {
    flow.as_ref()
        .and_then(Value::as_str)
        .filter(|value| passkey::is_valid_flow(value))
}

// ----------------------------------------------------------------------- 辅助

/// 读取当前请求的会话用户；未登录 401，停用 403。
async fn require_user(state: &AppState, req: &HttpRequest) -> Result<User, AppError> {
    let token = session_token(state, req);
    match sessions::resolve_session(&state.pool, &token).await? {
        None => Err(AppError::unauthorized("未登录")),
        Some(user) if user.status != STATUS_ACTIVE => Err(AppError::forbidden("账号已停用")),
        Some(user) => Ok(user),
    }
}

/// 敏感操作要求会话在最近 [`sessions::STEP_UP_WINDOW_MINUTES`] 分钟内验证过身份。
async fn require_step_up(state: &AppState, req: &HttpRequest) -> Result<(), AppError> {
    let verified = sessions::verified_at(&state.pool, &session_token(state, req)).await?;
    if sessions::step_up_valid(verified, Utc::now().naive_utc()) {
        Ok(())
    } else {
        Err(AppError::forbidden("请重新验证身份后再操作"))
    }
}

/// 记录认证事件；审计失败只告警，不影响认证结果。
async fn audit_auth(
    state: &AppState,
    actor_user_id: Option<i64>,
    action: &str,
    target_type: Option<&str>,
    target_id: Option<String>,
    detail: Value,
    ip: Option<&str>,
) {
    let entry = audit::AuditEntry {
        actor_user_id,
        action,
        target_type,
        target_id,
        detail: Some(detail),
        ip,
    };
    if let Err(err) = audit::record_audit(&state.pool, entry).await {
        tracing::warn!(error = %err, action, "认证审计写入失败");
    }
}

/// 从请求中读取会话 token（Cookie 名来自系统设置）。
fn session_token(state: &AppState, req: &HttpRequest) -> String {
    let cookie_name = state.settings().cookie_name().to_string();
    sessions::read_session_token(req, &cookie_name, state.cookie_secure(req))
}

/// 请求头中的 User-Agent。
fn user_agent(req: &HttpRequest) -> Option<&str> {
    req.headers()
        .get(USER_AGENT)
        .and_then(|value| value.to_str().ok())
}

/// 用户公开字段（`_user_payload`）。
fn user_payload(user: &User) -> Value {
    json!({
        "id": user.id,
        "email": &user.email,
        "name": &user.name,
        "role": &user.role,
        "status": &user.status,
        "has_password": user.password_hash.is_some(),
    })
}

/// 验证码响应体（`_code_response`）。
fn code_response(settings: &RuntimeSettings) -> Value {
    json!({
        "ok": true,
        "expires_in": settings.email_code_ttl_minutes().saturating_mul(60),
        "resend_after": settings.email_code_resend_seconds(),
    })
}

/// 发码来源限速未通过时统一的 429 形状；`Retry-After` 由 `rate_limited` 写入。
fn issue_limiter_error(wait: std::time::Duration) -> AppError {
    let seconds = wait.as_secs().max(1);
    AppError::rate_limited(format!("发码请求过于频繁，请 {seconds} 秒后再试"), seconds)
}

/// 签发并发送验证码；邮件失败时删除刚签发的验证码，允许立即重试。
async fn send_code(
    state: &AppState,
    settings: &RuntimeSettings,
    email: &str,
    purpose: &str,
    ip: Option<&str>,
) -> Result<Value, AppError> {
    let code = email_codes::issue_code(
        &state.pool,
        email,
        purpose,
        settings.email_code_ttl_minutes(),
        settings.email_code_resend_seconds(),
        settings.email_code_hourly_limit(),
        ip,
    )
    .await?;

    let (subject, text, html) = mail::render_code_email(
        &code,
        email_codes::purpose_label(purpose),
        settings.email_code_ttl_minutes(),
    );
    if let Err(err) = mail::send_mail(settings, email, &subject, &text, Some(&html)).await {
        tracing::warn!(error = %err, purpose, "验证码邮件发送失败");
        if let Err(discard_err) = email_codes::discard_latest(&state.pool, email, purpose).await {
            // 删除失败不阻断报错返回；残留记录由冷却期抑制下次签发。
            tracing::warn!(error = %discard_err, "作废验证码失败");
        }
        return Err(match err {
            mail::MailError::NotConfigured => {
                AppError::configuration("邮件服务未配置，请先在系统设置中配置 SMTP")
            }
            mail::MailError::SendFailed => {
                AppError::external_service("验证码邮件发送失败，请稍后重试")
            }
        });
    }
    Ok(code_response(settings))
}

/// 邮箱格式与长度校验，返回规范化后的邮箱。
fn validate_email_input(raw: &str) -> Result<String, AppError> {
    let length = raw.chars().count();
    if length < 3 {
        return Err(AppError::validation("邮箱最短 3 个字符"));
    }
    if length > users::EMAIL_MAX {
        return Err(AppError::validation(format!(
            "邮箱最长 {} 个字符",
            users::EMAIL_MAX
        )));
    }
    let email = users::normalize_email(raw);
    users::validate_email(&email)?;
    Ok(email)
}

/// 公开发码接口用途（`register` 或 `reset_password`）。
fn validate_email_code_purpose(purpose: &str) -> Result<(), AppError> {
    match purpose {
        email_codes::PURPOSE_REGISTER | email_codes::PURPOSE_RESET_PASSWORD => Ok(()),
        _ => Err(AppError::validation(
            "用途必须是 register 或 reset_password",
        )),
    }
}

/// 重置密码验证码长度（4 到 12 字符）。
fn validate_code_field(code: &str) -> Result<(), AppError> {
    let length = code.chars().count();
    if !(4..=12).contains(&length) {
        return Err(AppError::validation("验证码长度需在 4 到 12 位之间"));
    }
    Ok(())
}

/// 邮箱验证码字段长度（最长 12 字符）。
fn validate_email_code_field(code: &str) -> Result<(), AppError> {
    if code.chars().count() > 12 {
        return Err(AppError::validation("邮箱验证码最长 12 个字符"));
    }
    Ok(())
}

/// 可选当前密码字段长度（最长 256 字符）。
fn validate_optional_password(password: &str) -> Result<(), AppError> {
    if password.chars().count() > users::PASSWORD_MAX {
        return Err(AppError::validation(format!(
            "密码最长 {} 个字符",
            users::PASSWORD_MAX
        )));
    }
    Ok(())
}

/// Passkey 标签：凭据里的 `label`，缺省「通行密钥」，按字符截断 64。
fn passkey_label(credential: &Value) -> String {
    credential
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
        .unwrap_or("通行密钥")
        .chars()
        .take(64)
        .collect()
}

/// Passkey 传输方式：`credential.response.transports`，空值按未提供处理。
fn passkey_transports(credential: &Value) -> Option<Value> {
    let value = credential
        .get("response")
        .and_then(|response| response.get("transports"))?;
    let empty = match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => false,
    };
    if empty { None } else { Some(value.clone()) }
}

/// 站点 origin：只接受配置的 `public_base_url`。
///
/// 不再从请求 Host / 转发头推导：两者都可伪造，会让 WebAuthn 的 origin
/// 校验失去意义。未配置时按 503 拒绝，部署需显式设置站点地址。
fn request_origin(settings: &RuntimeSettings) -> Result<String, AppError> {
    passkey::resolve_origin(settings.public_base_url())
        .ok_or_else(|| AppError::configuration("未配置对外访问地址（PUBLIC_BASE_URL）"))
}

/// WebAuthn RP ID：`settings.rp_id` → `public_base_url` 的 hostname。
///
/// 与 origin 相同，配置缺失时拒绝，不做请求 Host 回退。
fn request_rp_id(settings: &RuntimeSettings) -> Result<String, AppError> {
    passkey::resolve_rp_id(settings.rp_id(), settings.public_base_url())
        .ok_or_else(|| AppError::configuration("未配置对外访问地址（PUBLIC_BASE_URL）"))
}

// --------------------------------------------------------------- Passkey 持久化

/// `webauthn_credentials` 的读写。
mod passkey_store {
    use super::*;

    /// 新凭据的插入参数。
    pub struct NewPasskey<'a> {
        pub user_id: i64,
        pub credential_id: &'a [u8],
        pub public_key: &'a [u8],
        pub sign_count: i64,
        pub aaguid: &'a str,
        pub transports: Option<&'a Value>,
        pub device_type: &'a str,
        pub backed_up: bool,
        pub user_verified: bool,
        pub registration_policy: &'a str,
        pub label: &'a str,
        pub created_at: NaiveDateTime,
    }

    /// 该用户的全部凭据（按 id 升序）。
    pub async fn list_for_user(
        pool: &MySqlPool,
        user_id: i64,
    ) -> Result<Vec<WebauthnCredential>, sqlx::Error> {
        sqlx::query_as::<_, WebauthnCredential>(
            "SELECT id, user_id, credential_id, public_key, sign_count, aaguid, transports, \
             device_type, backed_up, user_verified, registration_policy, label, last_used_at, \
             created_at FROM webauthn_credentials WHERE user_id = ? ORDER BY id",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    /// 凭据数量。
    pub async fn count_for_user<'e, E>(executor: E, user_id: i64) -> Result<i64, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::MySql>,
    {
        sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM webauthn_credentials WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_one(executor)
        .await
    }

    /// 按主键查询。
    pub async fn find_by_id(
        pool: &MySqlPool,
        id: i64,
    ) -> Result<Option<WebauthnCredential>, sqlx::Error> {
        sqlx::query_as::<_, WebauthnCredential>(
            "SELECT id, user_id, credential_id, public_key, sign_count, aaguid, transports, \
             device_type, backed_up, user_verified, registration_policy, label, last_used_at, \
             created_at FROM webauthn_credentials WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
    }

    /// 按凭据 ID 查询。
    pub async fn find_by_credential_id(
        pool: &MySqlPool,
        credential_id: &[u8],
    ) -> Result<Option<WebauthnCredential>, sqlx::Error> {
        sqlx::query_as::<_, WebauthnCredential>(
            "SELECT id, user_id, credential_id, public_key, sign_count, aaguid, transports, \
             device_type, backed_up, user_verified, registration_policy, label, last_used_at, \
             created_at FROM webauthn_credentials WHERE credential_id = ? LIMIT 1",
        )
        .bind(credential_id)
        .fetch_optional(pool)
        .await
    }

    /// 插入凭据。
    pub async fn insert(pool: &MySqlPool, new: NewPasskey<'_>) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO webauthn_credentials \
             (user_id, credential_id, public_key, sign_count, aaguid, transports, \
              device_type, backed_up, user_verified, registration_policy, label, last_used_at, \
              created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?)",
        )
        .bind(new.user_id)
        .bind(new.credential_id)
        .bind(new.public_key)
        .bind(new.sign_count)
        .bind(new.aaguid)
        .bind(new.transports)
        .bind(new.device_type)
        .bind(new.backed_up)
        .bind(new.user_verified)
        .bind(new.registration_policy)
        .bind(new.label)
        .bind(new.created_at)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 认证成功后回写签名计数、使用时间与设备信息。
    ///
    /// 并发断言取较大计数回写，避免双写时互相回退。
    pub async fn update_usage(
        pool: &MySqlPool,
        id: i64,
        sign_count: i64,
        last_used_at: NaiveDateTime,
        device_type: &str,
        backed_up: bool,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE webauthn_credentials \
             SET sign_count = GREATEST(sign_count, ?), last_used_at = ?, device_type = ?, \
             backed_up = ? WHERE id = ?",
        )
        .bind(sign_count)
        .bind(last_used_at)
        .bind(device_type)
        .bind(backed_up)
        .bind(id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 删除凭据。
    pub async fn delete<'e, E>(executor: E, id: i64) -> Result<(), sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::MySql>,
    {
        sqlx::query("DELETE FROM webauthn_credentials WHERE id = ?")
            .bind(id)
            .execute(executor)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use actix_web::ResponseError;

    use super::*;

    #[test]
    fn email_code_purpose_accepts_only_known_purposes() {
        assert!(validate_email_code_purpose("register").is_ok());
        assert!(validate_email_code_purpose("reset_password").is_ok());
        // set_password 只能通过 `/me/password-code` 触发。
        assert_eq!(
            validate_email_code_purpose("set_password")
                .unwrap_err()
                .status_code(),
            actix_web::http::StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(validate_email_code_purpose("login").is_err());
    }

    #[test]
    fn reset_code_length_bounds() {
        assert!(validate_code_field("1234").is_ok());
        assert!(validate_code_field("123456789012").is_ok());
        assert!(validate_code_field("123").is_err());
        assert!(validate_code_field("1234567890123").is_err());
        // 按字符计数：3 个汉字不足 4 位，4 个汉字刚好合法。
        assert!(validate_code_field("验证码").is_err());
        assert!(validate_code_field("验证码四").is_ok());
    }

    #[test]
    fn email_code_field_caps_at_twelve() {
        assert!(validate_email_code_field("").is_ok());
        assert!(validate_email_code_field("123456789012").is_ok());
        assert!(validate_email_code_field("1234567890123").is_err());
    }

    #[test]
    fn optional_password_caps_at_256() {
        assert!(validate_optional_password("").is_ok());
        assert!(validate_optional_password(&"x".repeat(users::PASSWORD_MAX)).is_ok());
        assert!(validate_optional_password(&"x".repeat(users::PASSWORD_MAX + 1)).is_err());
    }

    #[test]
    fn email_input_is_trimmed_lowercased_and_validated() {
        assert_eq!(
            validate_email_input("  Alice@Example.COM ").unwrap(),
            "alice@example.com"
        );
        assert_eq!(
            validate_email_input("ab").unwrap_err().detail(),
            "邮箱最短 3 个字符"
        );
        assert_eq!(
            validate_email_input("not-an-email").unwrap_err().detail(),
            "邮箱格式非法"
        );
    }

    #[test]
    fn passkey_label_defaults_and_truncates() {
        assert_eq!(passkey_label(&json!({})), "通行密钥");
        assert_eq!(passkey_label(&json!({"label": ""})), "通行密钥");
        assert_eq!(passkey_label(&json!({"label": "我的手机"})), "我的手机");
        let long = "长".repeat(80);
        let label = passkey_label(&json!({ "label": long }));
        assert_eq!(label.chars().count(), 64);
    }

    #[test]
    fn passkey_transports_drop_empty_values() {
        assert_eq!(passkey_transports(&json!({})), None);
        assert_eq!(
            passkey_transports(&json!({"response": {"transports": []}})),
            None
        );
        assert_eq!(
            passkey_transports(&json!({"response": {"transports": ["internal", "hybrid"]}})),
            Some(json!(["internal", "hybrid"]))
        );
    }

    #[test]
    fn code_response_matches_api_contract() {
        let settings = RuntimeSettings::new(None);
        let payload = code_response(&settings);
        assert_eq!(payload["ok"], json!(true));
        assert_eq!(
            payload["expires_in"],
            json!(settings.email_code_ttl_minutes() * 60)
        );
        assert_eq!(
            payload["resend_after"],
            json!(settings.email_code_resend_seconds())
        );
    }

    #[test]
    fn user_payload_reports_password_presence() {
        let user = User {
            id: 7,
            email: "alice@example.com".to_string(),
            name: "alice".to_string(),
            password_hash: Some("hash".to_string()),
            role: ROLE_USER.to_string(),
            status: STATUS_ACTIVE.to_string(),
            last_login_at: None,
            created_at: Utc::now().naive_utc(),
        };
        let payload = user_payload(&user);
        assert_eq!(payload["id"], json!(7));
        assert_eq!(payload["email"], json!("alice@example.com"));
        assert_eq!(payload["role"], json!("user"));
        assert_eq!(payload["status"], json!("active"));
        assert_eq!(payload["has_password"], json!(true));
    }
}
