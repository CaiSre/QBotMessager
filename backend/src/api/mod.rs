//! HTTP API。
//!
//! 根路径探针（`/healthz`、`/readyz`）与业务子模块（`auth`、`admin`、`webhook`）
//! 由本模块的 [`configure`] 统一注册，调用方（`main`）无需改动。
//!
//! 鉴权分层：`/api/admin` 下的超管资源与仅需登录的用户级资源（机器人、通道、
//! 日志、统计）都在路由层通过 [`require_user_mw`] / [`require_super_admin_mw`]
//! 完成会话解析，处理器只从 [`AuthUser`] 读取已认证用户，避免每个 handler
//! 重复查会话。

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

/// 升级窗口的维护模式闸门。
///
/// 仅保留健康检查与只读诊断；Webhook 与 `/api` 写请求一律返回 503，避免迁移、
/// 回滚或队列排空期间产生新版数据。
pub async fn maintenance_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    if state.config.maintenance_mode {
        let path = req.path();
        let method = req.method().as_str();
        let blocked = path.starts_with("/webhook/")
            || (path.starts_with("/api/") && !matches!(method, "GET" | "HEAD"));
        if blocked {
            let err = AppError::database_busy("系统维护中，请稍后重试");
            return Ok(req.into_response(err.error_response().map_into_boxed_body()));
        }
    }
    Ok(next.call(req).await?.map_into_boxed_body())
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
    let token = sessions::read_session_token(req, &state.config, state.cookie_secure(req));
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

/// 仅要求超级管理员的中间件。
pub async fn require_super_admin_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    let user = match authenticate(&state, req.request()).await {
        Ok(user) => user,
        Err(err) => return Ok(req.into_response(err.error_response().map_into_boxed_body())),
    };
    if let Err(err) = crate::services::users::require_super_admin(&user) {
        return Ok(req.into_response(err.error_response().map_into_boxed_body()));
    }
    req.extensions_mut().insert(AuthUser(user));
    Ok(next.call(req).await?.map_into_boxed_body())
}

/// 超管高影响写操作要求最近完成身份验证。
///
/// 读取操作仍只要求超管角色；非 GET/HEAD 请求统一复用账号安全模块的
/// step-up 窗口，避免被窃取的长期会话直接修改系统配置或用户权限。
pub async fn require_super_admin_step_up_mw(
    state: web::Data<AppState>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    let user = match authenticate(&state, req.request()).await {
        Ok(user) => user,
        Err(err) => return Ok(req.into_response(err.error_response().map_into_boxed_body())),
    };
    if let Err(err) = crate::services::users::require_super_admin(&user) {
        return Ok(req.into_response(err.error_response().map_into_boxed_body()));
    }
    if !matches!(req.method().as_str(), "GET" | "HEAD") {
        let token = sessions::read_session_token(
            req.request(),
            &state.config,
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
