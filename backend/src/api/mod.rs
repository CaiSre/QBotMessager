//! HTTP API。
//!
//! 根路径探针（`/healthz`、`/readyz`）与业务子模块（`auth`、`admin`、`webhook`）
//! 由本模块的 [`configure`] 统一注册，调用方（`main`）无需改动。
//!
//! 鉴权分层：`/api/admin` 下管理员与所有者共用的资源、所有者专属资源，以及仅需登录的
//! 用户级资源（投递账号、接收人、通道、投递记录、统计）都在路由层通过
//! [`require_user_mw`] / [`require_admin_mw`] / [`require_admin_step_up_mw`] /
//! [`require_owner_mw`] / [`require_owner_step_up_mw`] 完成会话解析，处理器只从
//! [`AuthUser`] 读取已认证用户，避免每个 handler 重复查会话。

use std::future::{Ready, ready};

use actix_web::body::{BoxBody, MessageBody};
use actix_web::dev::{Payload, ServiceRequest, ServiceResponse};
use actix_web::middleware::Next;
use actix_web::{FromRequest, HttpMessage, HttpRequest, ResponseError, web};
use chrono::Utc;

use crate::auth::sessions;
use crate::db::models::{STATUS_ACTIVE, User};
use crate::error::AppError;
use crate::state::AppState;

pub mod admin;
pub mod auth;
pub mod delivery;
pub mod health;
pub mod qqbot;
pub mod webhook;

/// 注册全部 API 路由。
pub fn configure(cfg: &mut actix_web::web::ServiceConfig) {
    health::configure(cfg);
    auth::configure(cfg);
    delivery::configure(cfg);
    admin::configure(cfg);
    webhook::configure(cfg);
    qqbot::configure(cfg);
}

/// 路由层已验证的会话用户；由鉴权中间件写入请求扩展。
#[derive(Debug, Clone)]
pub struct AuthUser(pub User);

impl FromRequest for AuthUser {
    type Error = AppError;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _payload: &mut Payload) -> Self::Future {
        ready(
            req.extensions()
                .get::<AuthUser>()
                .cloned()
                .ok_or_else(|| AppError::unauthorized("未登录")),
        )
    }
}

/// 解析会话；未登录 401，停用 403。
async fn authenticate(state: &AppState, req: &HttpRequest) -> Result<User, AppError> {
    let cookie_name = state.settings().cookie_name().to_string();
    let token = sessions::read_session_token(req, &cookie_name, state.cookie_secure(req));
    match sessions::resolve_session(&state.pool, &token).await? {
        None => Err(AppError::unauthorized("未登录")),
        Some(user) if user.status != STATUS_ACTIVE => Err(AppError::forbidden("账号已停用")),
        Some(user) => Ok(user),
    }
}

/// 仅要求登录的中间件。
///
/// 鉴权失败直接构造 `AppError` 响应，而不是向上返回 `Err`：中间件返回的
/// `Err` 不会被 handler 的 `Result` 转换机制处理，测试工具与部分调用方会
/// 把它当成服务故障。
pub async fn require_user_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    let user = match authenticate(&state, req.request()).await {
        Ok(user) => user,
        Err(err) => return Ok(req.into_response(err.error_response().map_into_boxed_body())),
    };
    req.extensions_mut().insert(AuthUser(user));
    Ok(next.call(req).await?.map_into_boxed_body())
}

/// 授权并可选校验 step-up：失败直接构造响应，避免中间件 `Err` 被当成服务故障。
async fn authorize_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
    check: fn(&User) -> Result<(), AppError>,
    require_step_up: bool,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    let user = match authenticate(&state, req.request()).await {
        Ok(user) => user,
        Err(err) => return Ok(req.into_response(err.error_response().map_into_boxed_body())),
    };
    if let Err(err) = check(&user) {
        return Ok(req.into_response(err.error_response().map_into_boxed_body()));
    }
    if require_step_up && !matches!(req.method().as_str(), "GET" | "HEAD") {
        let cookie_name = state.settings().cookie_name().to_string();
        let token = sessions::read_session_token(
            req.request(),
            &cookie_name,
            state.cookie_secure(req.request()),
        );
        let verified = sessions::verified_at(&state.pool, &token)
            .await
            .map_err(actix_web::Error::from)?;
        if !sessions::step_up_valid(verified, Utc::now().naive_utc()) {
            let err = AppError::forbidden("请重新验证身份后再操作");
            return Ok(req.into_response(err.error_response().map_into_boxed_body()));
        }
    }
    req.extensions_mut().insert(AuthUser(user));
    Ok(next.call(req).await?.map_into_boxed_body())
}

/// 管理员或所有者共用的普通中间件（GET/HEAD 不要求 step-up）。
pub async fn require_admin_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    authorize_mw(
        state,
        req,
        next,
        crate::services::users::require_admin,
        false,
    )
    .await
}

/// 管理员或所有者共用的写操作中间件；非 GET/HEAD 要求 10 分钟内 step-up。
pub async fn require_admin_step_up_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    authorize_mw(
        state,
        req,
        next,
        crate::services::users::require_admin,
        true,
    )
    .await
}

/// 所有者专属的普通中间件（GET/HEAD 不要求 step-up）。
pub async fn require_owner_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    authorize_mw(
        state,
        req,
        next,
        crate::services::users::require_owner,
        false,
    )
    .await
}

/// 所有者专属的写操作中间件；非 GET/HEAD 要求 10 分钟内 step-up。
pub async fn require_owner_step_up_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    authorize_mw(
        state,
        req,
        next,
        crate::services::users::require_owner,
        true,
    )
    .await
}
