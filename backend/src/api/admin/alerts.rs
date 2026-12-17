//! 系统告警查询端点。

use actix_web::{HttpResponse, web};
use serde_json::{Value, json};

use crate::db::queries;
use crate::error::AppError;
use crate::state::AppState;

use super::{isoformat, isoformat_opt};

/// `GET /api/admin/alerts`
pub(super) async fn list_alerts(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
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
