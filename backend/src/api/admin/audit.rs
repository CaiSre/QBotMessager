//! 审计日志查询端点。
//!
//! 仅超级管理员可查询；过滤条件由 `services::audit` 统一解析与分页。

use std::collections::HashMap;

use actix_web::{HttpRequest, HttpResponse, web};
use chrono::NaiveDateTime;
use serde_json::{Value, json};

use crate::db::queries;
use crate::error::AppError;
use crate::services::audit;
use crate::state::AppState;

use super::isoformat;

/// 解析查询参数；同名参数取最后一个（与 Starlette 的 `.get` 一致）。
fn query_params(req: &HttpRequest) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(req.query_string().as_bytes()) {
        params.insert(key.into_owned(), value.into_owned());
    }
    params
}

/// `GET /api/admin/audit`
///
/// 仅超级管理员可查询；所有过滤条件均为精确匹配（keyword 除外）。
pub(super) async fn list_audit_logs(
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
