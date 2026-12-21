//! 用户与邀请码管理端点。

use actix_web::{HttpRequest, HttpResponse, web};
use chrono::{Duration as ChronoDuration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::AuthUser;
use crate::crypto::random_token;
use crate::db::models::{InviteCode, User};
use crate::db::queries;
use crate::db::queries::invites::NewInviteCode;
use crate::error::AppError;
use crate::services::users::{self, AdminUserPatch};
use crate::state::AppState;

use super::{
    audit_best_effort, ensure_max_length, isoformat, isoformat_opt, parse_query_int, query_params,
};

/// 用户名上限。
const USER_NAME_MAX: usize = 128;

/// 修改账号。
#[derive(Debug, Deserialize)]
pub(super) struct UserPatch {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// 所有权转让目标。
#[derive(Debug, Deserialize)]
pub(super) struct TransferOwnerIn {
    user_id: i64,
}

/// 新建邀请码。
#[derive(Debug, Deserialize)]
pub(super) struct InviteIn {
    #[serde(default)]
    email: Option<String>,
    #[serde(default = "default_one")]
    max_uses: i64,
    #[serde(default = "default_seven")]
    expires_in_days: i64,
}

fn default_one() -> i64 {
    1
}

fn default_seven() -> i64 {
    7
}

// ------------------------------------------------------------------------- 用户

/// `GET /api/admin/users`
pub(super) async fn list_users(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    if let Some((page, page_size)) = parse_optional_pagination(&req)? {
        let page = users::list_users_page(&state.pool, &actor, page, page_size).await?;
        let items: Vec<Value> = page.items.into_iter().map(user_item).collect();
        return Ok(HttpResponse::Ok().json(json!({
            "total": page.total,
            "page": page.page,
            "page_size": page.page_size,
            "items": items,
        })));
    }
    let rows = users::list_users(&state.pool, &actor).await?;
    let items: Vec<Value> = rows.into_iter().map(user_item).collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `PATCH /api/admin/users/{user_id}`
pub(super) async fn patch_user(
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

/// `DELETE /api/admin/users/{user_id}`
pub(super) async fn delete_user(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let ip = state.client_ip(&req);
    users::admin_delete_user(&state.pool, &actor, path.into_inner(), ip.as_deref()).await?;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

/// `POST /api/admin/owner/transfer`
pub(super) async fn transfer_ownership(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<TransferOwnerIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let ip = state.client_ip(&req);
    let target =
        users::transfer_ownership(&state.pool, &actor, body.user_id, ip.as_deref()).await?;
    Ok(HttpResponse::Ok().json(json!({"ok": true, "id": target.id})))
}

// ----------------------------------------------------------------------- 邀请码

/// `GET /api/admin/invites`
pub(super) async fn list_invites(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    if let Some((page, page_size)) = parse_optional_pagination(&req)? {
        let page = page.clamp(1, queries::MAX_PAGE);
        let (page_size, offset) = queries::normalize_pagination(page, page_size);
        let total = queries::invites::count(&state.pool).await?;
        let rows = if total == 0 {
            Vec::new()
        } else {
            queries::invites::list_desc_page(&state.pool, page_size, offset).await?
        };
        let items: Vec<Value> = rows.into_iter().map(invite_item).collect();
        return Ok(HttpResponse::Ok().json(json!({
            "total": total,
            "page": page,
            "page_size": page_size,
            "items": items,
        })));
    }
    let rows = queries::invites::list_desc(&state.pool).await?;
    let items: Vec<Value> = rows.into_iter().map(invite_item).collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/admin/invites`
pub(super) async fn create_invite(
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
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "invite.create",
        "invite",
        Some(invite_id.to_string()),
        Some(json!({"max_uses": data.max_uses, "email": email.as_deref()})),
        ip.as_deref(),
    )
    .await;

    Ok(HttpResponse::Created().json(json!({
        "id": invite_id,
        "code": code,
        // 旧实现返回的是刚构造的 aware UTC 时间，isoformat() 带 `+00:00`。
        "expires_at": format!("{}+00:00", isoformat(expires_at)),
    })))
}

/// `DELETE /api/admin/invites/{invite_id}`
pub(super) async fn revoke_invite(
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
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "invite.revoke",
        "invite",
        Some(invite_id.to_string()),
        None,
        ip.as_deref(),
    )
    .await;

    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

fn user_item(row: User) -> Value {
    json!({
        "id": row.id,
        "email": row.email,
        "name": row.name,
        "role": row.role,
        "status": row.status,
        "last_login_at": isoformat_opt(row.last_login_at),
    })
}

fn invite_item(row: InviteCode) -> Value {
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
}

/// 仅在显式携带 `page` 或 `page_size` 时启用分页响应，否则保持旧数组契约。
fn parse_optional_pagination(req: &HttpRequest) -> Result<Option<(i64, i64)>, AppError> {
    let params = query_params(req);
    if !params.contains_key("page") && !params.contains_key("page_size") {
        return Ok(None);
    }
    let page = parse_query_int(&params, "page", 1)?;
    let page_size = parse_query_int(&params, "page_size", queries::DEFAULT_PAGE_SIZE)?;
    Ok(Some((page, page_size)))
}
