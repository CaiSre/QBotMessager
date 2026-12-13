//! 存活与就绪探针（根路径，无 `/api` 前缀）。
//!
//! - `GET /healthz` → 200 `{"status":"ok","version":"<ver>"}`；
//! - `GET /readyz` → `SELECT 1` 检查数据库连接，再检查推送 worker 的注册
//!   心跳是否在新鲜窗口内（无心跳则无人消费队列，推送会无限积压）；
//!   任一失败返回 503，由 Docker HEALTHCHECK 把容器判为 unhealthy。

use actix_web::{HttpResponse, web};
use serde_json::json;

use crate::services::queue::{all_worker_names, worker_name};
use crate::state::AppState;

/// worker 心跳新鲜窗口（秒）＝ 2 × apalis 默认心跳间隔 30s。
const WORKER_HEARTBEAT_FRESH_SECONDS: i64 = 60;

/// 注册探针路由。
pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.route("/healthz", web::get().to(healthz))
        .route("/readyz", web::get().to(readyz));
}

/// 存活探针。
pub async fn healthz(state: web::Data<AppState>) -> HttpResponse {
    HttpResponse::Ok().json(json!({
        "status": "ok",
        "version": state.version.as_str(),
    }))
}

/// 就绪探针；数据库或推送 worker 不可用时返回 503。
pub async fn readyz(state: web::Data<AppState>) -> HttpResponse {
    let names = all_worker_names(state.config.worker_shards.max(1));
    readyz_for_names(&state, &names).await
}

/// worker-only 进程的就绪探针：只检查本进程负责的分片心跳。
pub async fn worker_readyz(state: web::Data<AppState>) -> HttpResponse {
    let names = state
        .config
        .worker_shard_indices
        .iter()
        .map(|shard| worker_name(state.config.worker_shards.max(1), *shard))
        .collect::<Vec<_>>();
    readyz_for_names(&state, &names).await
}

/// 按指定 worker 名检查数据库与心跳新鲜度。
async fn readyz_for_names(state: &AppState, names: &[String]) -> HttpResponse {
    match sqlx::query("SELECT 1").execute(&state.pool).await {
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(error = %err, "就绪探针：数据库不可用");
            return HttpResponse::ServiceUnavailable().json(json!({
                "status": "error",
                "detail": "database unavailable",
            }));
        }
    }

    // worker 注册行心跳过期即视为不可用：半死状态下 HTTP 依然应答，
    // 但队列无人消费，必须让编排层看到 unhealthy 才能触发重建。
    // 多分片时每个分片各有一个 worker 名，必须全部在新鲜窗口内才算就绪。
    let mut query = sqlx::QueryBuilder::<sqlx::MySql>::new(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM workers WHERE id IN (",
    );
    {
        let mut separated = query.separated(", ");
        for name in names {
            separated.push_bind(name.as_str());
        }
    }
    query
        .push(") AND last_seen >= NOW() - INTERVAL ")
        .push_bind(WORKER_HEARTBEAT_FRESH_SECONDS)
        .push(" SECOND");
    // 查询失败与心跳过期是两类问题：前者是数据库故障，后者才是 worker 故障，
    // 不能把查询错误当成 worker_alive = 0 混为一谈。
    let worker_alive: i64 = match query.build_query_scalar().fetch_one(&state.pool).await {
        Ok(count) => count,
        Err(err) => {
            tracing::error!(error = %err, "就绪探针：worker 心跳查询失败");
            return HttpResponse::ServiceUnavailable().json(json!({
                "status": "error",
                "detail": "worker 心跳查询失败",
            }));
        }
    };

    if worker_alive < names.len() as i64 {
        tracing::error!(
            alive = worker_alive,
            expected = names.len(),
            "就绪探针：推送 worker 心跳过期"
        );
        return HttpResponse::ServiceUnavailable().json(json!({
            "status": "error",
            "detail": "推送 worker 不可用或心跳已过期",
        }));
    }

    HttpResponse::Ok().json(json!({
        "status": "ok",
        "version": state.version.as_str(),
    }))
}
