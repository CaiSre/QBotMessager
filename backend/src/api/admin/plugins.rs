//! 内置插件与自定义插件管理端点。
//!
//! 插件注册表与自定义插件校验由 `plugins` 模块提供；这里负责 HTTP 映射、
//! 审计与写入后的注册表热加载。

use std::time::Duration;

use actix_web::{HttpRequest, HttpResponse, web};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::AuthUser;
use crate::db::models::{CustomPluginRow, PluginRow};
use crate::db::queries;
use crate::error::AppError;
use crate::plugins::{self, HookPlugin};
use crate::services::users;
use crate::state::AppState;

use super::{
    WEBHOOK_TOKEN_PLACEHOLDER, audit_best_effort, default_true, ensure_max_length,
    ensure_min_length, isoformat, webhook_base,
};

/// 启停插件。
#[derive(Debug, Deserialize)]
pub(super) struct PluginPatch {
    #[serde(default)]
    enabled: Option<bool>,
}

/// 新建自定义插件。
#[derive(Debug, Deserialize)]
pub(super) struct CustomPluginIn {
    slug: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    body_limit: Option<i64>,
    #[serde(default)]
    delivery_headers: Vec<String>,
    #[serde(default)]
    message_rules: Value,
}

/// 修改自定义插件；`None` 表示本次不更新。
#[derive(Debug, Deserialize)]
pub(super) struct CustomPluginPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    /// 缺省不更新；传 0 表示清除覆盖，恢复全局上限。
    #[serde(default)]
    body_limit: Option<i64>,
    #[serde(default)]
    delivery_headers: Option<Vec<String>>,
    #[serde(default)]
    message_rules: Option<Value>,
}

/// 插件列表项。
fn plugin_view(
    plugin: &dyn HookPlugin,
    row: Option<&PluginRow>,
    base: &str,
    channel_count: i64,
) -> Value {
    let meta = plugin.meta();
    json!({
        "id": meta.id,
        "name": meta.name,
        "description": meta.description,
        "version": meta.version,
        "source": row.map(|row| row.source.as_str()).unwrap_or("builtin"),
        "available": true,
        "installed": row.is_some(),
        "enabled": row.is_some_and(|row| row.enabled),
        "channel_count": channel_count,
        "webhook_url": plugin.webhook_url(base, WEBHOOK_TOKEN_PLACEHOLDER),
        "channel_fields": meta.channel_fields,
        "supports_token_only": plugin.supports_token_only(),
        "installed_at": row.map(|row| isoformat(row.installed_at)),
        "updated_at": row.map(|row| isoformat(row.updated_at)),
    })
}

/// 安装记录仍存在、但代码注册表已无对应插件的条目。
fn orphan_plugin_view(row: &PluginRow, base: &str, channel_count: i64) -> Value {
    json!({
        "id": row.id,
        "name": row.id,
        "description": "插件代码缺失，无法启用。",
        "version": "",
        "source": row.source,
        "available": false,
        "installed": true,
        "enabled": row.enabled,
        "channel_count": channel_count,
        "webhook_url": format!("{base}/webhook/{}", row.id),
        "channel_fields": [],
        "supports_token_only": false,
        "installed_at": isoformat(row.installed_at),
        "updated_at": isoformat(row.updated_at),
    })
}

// ------------------------------------------------------------------------- 插件

/// `GET /api/plugins`（用户级）与 `GET /api/admin/plugins`（管理员与所有者）共用。
pub(super) async fn list_plugins(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    let rows = queries::plugins::list(&state.pool).await?;
    // 管理员与所有者看全站统计；普通用户只看自己拥有的通道数，避免泄露全局数据。
    let counts = if users::is_admin_or_owner(&actor.0) {
        queries::plugins::channel_counts(&state.pool).await?
    } else {
        queries::plugins::channel_counts_for_owner(&state.pool, actor.0.id).await?
    };

    let all = plugins::registry().all();
    let mut items = Vec::with_capacity(rows.len().max(all.len()));
    for plugin in &all {
        let id = plugin.meta().id.as_ref();
        let row = rows.iter().find(|row| row.id == id);
        let channel_count = counts.get(id).copied().unwrap_or(0);
        items.push(plugin_view(plugin.as_ref(), row, &base, channel_count));
    }

    // 自定义插件由独立区块管理；停用后注册表不再包含它，安装行不应作为
    // 「代码缺失」的孤儿条目重复出现。
    let mut orphans: Vec<&PluginRow> = rows
        .iter()
        .filter(|row| !row.id.starts_with(plugins::custom::ID_PREFIX))
        .filter(|row| plugins::registry().get(&row.id).is_none())
        .collect();
    orphans.sort_by(|left, right| left.id.cmp(&right.id));
    for row in orphans {
        let channel_count = counts.get(&row.id).copied().unwrap_or(0);
        items.push(orphan_plugin_view(row, &base, channel_count));
    }

    Ok(HttpResponse::Ok().json(items))
}

/// `PATCH /api/admin/plugins/{plugin_id}`
pub(super) async fn patch_plugin(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
    body: web::Json<PluginPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;

    let id = path.into_inner();
    if id.starts_with(plugins::custom::ID_PREFIX) {
        return Err(AppError::bad_request("自定义插件请通过自定义插件接口启停"));
    }
    let Some(plugin) = plugins::registry().get(&id) else {
        return Err(AppError::not_found("插件不存在"));
    };
    let enabled = body
        .into_inner()
        .enabled
        .ok_or_else(|| AppError::bad_request("缺少 enabled"))?;
    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    if queries::plugins::set_enabled(&mut *tx, &id, enabled, now).await? == 0 {
        return Err(AppError::not_found("插件未安装"));
    }
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        if enabled {
            "plugin.enable"
        } else {
            "plugin.disable"
        },
        "plugin",
        Some(id.clone()),
        Some(json!({"enabled": enabled})),
        ip.as_deref(),
    )
    .await;

    let row = queries::plugins::find(&state.pool, &id).await?;
    let channel_count = queries::plugins::channel_counts(&state.pool)
        .await?
        .get(&id)
        .copied()
        .unwrap_or(0);
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    Ok(HttpResponse::Ok().json(plugin_view(
        plugin.as_ref(),
        row.as_ref(),
        &base,
        channel_count,
    )))
}

// ------------------------------------------------------------- 自定义插件

/// `GET /api/admin/custom-plugins`
pub(super) async fn list_custom_plugins(
    req: HttpRequest,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    let rows = queries::custom_plugins::list(&state.pool).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| custom_plugin_view(row, &base))
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/admin/custom-plugins`
pub(super) async fn create_custom_plugin(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<CustomPluginIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();

    let slug = data.slug.trim();
    if !plugins::custom::valid_slug(slug) {
        return Err(AppError::bad_request(
            "slug 只能包含小写字母、数字与连字符，且长度不超过 64",
        ));
    }
    let name = data.name.trim();
    ensure_min_length("插件名称", name, 1).map_err(custom_bad_request)?;
    ensure_max_length("插件名称", name, plugins::custom::NAME_MAX_LEN)
        .map_err(custom_bad_request)?;
    let description = data.description.trim();
    ensure_max_length(
        "插件说明",
        description,
        plugins::custom::DESCRIPTION_MAX_LEN,
    )
    .map_err(custom_bad_request)?;
    let delivery_headers = plugins::custom::normalize_delivery_headers(&data.delivery_headers)
        .map_err(AppError::bad_request)?;
    let message_rules = if data.message_rules.is_null() {
        json!({})
    } else {
        data.message_rules
    };
    plugins::custom::validate_message_rules(&message_rules).map_err(AppError::bad_request)?;
    let body_limit = validate_custom_body_limit(data.body_limit)?;

    if queries::custom_plugins::find_by_slug(&state.pool, slug)
        .await?
        .is_some()
    {
        return Err(AppError::conflict("slug 已存在"));
    }

    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);
    let headers_json = Value::Array(
        delivery_headers
            .iter()
            .map(|header| Value::String(header.clone()))
            .collect(),
    );
    let mut tx = state.pool.begin().await?;
    let id = match queries::custom_plugins::insert(
        &mut *tx,
        &queries::custom_plugins::NewCustomPlugin {
            slug,
            name,
            description,
            enabled: data.enabled,
            body_limit,
            delivery_headers: &headers_json,
            message_rules: &message_rules,
            created_by: actor.id,
            created_at: now,
        },
    )
    .await
    {
        Ok(id) => id,
        // 并发创建同 slug 时预检查可能同时通过，最终以唯一索引为准。
        Err(err) if is_unique_violation(&err) => {
            return Err(AppError::conflict("slug 已存在"));
        }
        Err(err) => return Err(AppError::from(err)),
    };
    let plugin_id = plugins::custom_plugin_id(slug);
    queries::plugins::insert_custom_if_missing(&mut *tx, &plugin_id, data.enabled, now).await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "custom_plugin.create",
        "custom_plugin",
        Some(slug.to_string()),
        Some(json!({"name": name})),
        ip.as_deref(),
    )
    .await;

    reload_custom_after_update(&state.pool, slug).await;
    let row = queries::custom_plugins::find_by_slug(&state.pool, slug)
        .await?
        .ok_or_else(|| AppError::internal("自定义插件创建后查询失败"))?;
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    let view = custom_plugin_view(&row, &base);
    tracing::info!(custom_plugin_id = id, slug, "已创建自定义插件");
    Ok(HttpResponse::Created().json(view))
}

/// `PATCH /api/admin/custom-plugins/{slug}`
pub(super) async fn patch_custom_plugin(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
    body: web::Json<CustomPluginPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let slug = path.into_inner();
    if queries::custom_plugins::find_by_slug(&state.pool, &slug)
        .await?
        .is_none()
    {
        return Err(AppError::not_found("自定义插件不存在"));
    }
    let data = body.into_inner();

    let name = data.name.as_deref().map(str::trim);
    if let Some(name) = name {
        ensure_min_length("插件名称", name, 1).map_err(custom_bad_request)?;
        ensure_max_length("插件名称", name, plugins::custom::NAME_MAX_LEN)
            .map_err(custom_bad_request)?;
    }
    let description = data.description.as_deref().map(str::trim);
    if let Some(description) = description {
        ensure_max_length(
            "插件说明",
            description,
            plugins::custom::DESCRIPTION_MAX_LEN,
        )
        .map_err(custom_bad_request)?;
    }
    let delivery_headers = data
        .delivery_headers
        .as_deref()
        .map(plugins::custom::normalize_delivery_headers)
        .transpose()
        .map_err(AppError::bad_request)?;
    let headers_json = delivery_headers.as_ref().map(|headers| {
        Value::Array(
            headers
                .iter()
                .map(|header| Value::String(header.clone()))
                .collect(),
        )
    });
    if let Some(rules) = data.message_rules.as_ref() {
        plugins::custom::validate_message_rules(rules).map_err(AppError::bad_request)?;
    }
    let body_limit = match data.body_limit {
        None => None,
        // 0 表示清除覆盖，恢复运行设置中的全局上限。
        Some(0) => Some(None),
        Some(value) => Some(validate_custom_body_limit(Some(value))?),
    };

    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);
    let mut tx = state.pool.begin().await?;
    queries::custom_plugins::update(
        &mut *tx,
        &slug,
        &queries::custom_plugins::CustomPluginPatch {
            name,
            description,
            enabled: data.enabled,
            body_limit,
            delivery_headers: headers_json.as_ref(),
            message_rules: data.message_rules.as_ref(),
            updated_at: now,
        },
    )
    .await?;
    let plugin_id = plugins::custom_plugin_id(&slug);
    if let Some(enabled) = data.enabled {
        queries::plugins::insert_custom_if_missing(&mut *tx, &plugin_id, enabled, now).await?;
        queries::plugins::set_enabled(&mut *tx, &plugin_id, enabled, now).await?;
    }
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "custom_plugin.update",
        "custom_plugin",
        Some(slug.clone()),
        None,
        ip.as_deref(),
    )
    .await;

    reload_custom_after_update(&state.pool, &slug).await;
    let row = queries::custom_plugins::find_by_slug(&state.pool, &slug)
        .await?
        .ok_or_else(|| AppError::not_found("自定义插件不存在"))?;
    let settings = state.settings().clone();
    let base = webhook_base(&req, &settings);
    Ok(HttpResponse::Ok().json(custom_plugin_view(&row, &base)))
}

/// `DELETE /api/admin/custom-plugins/{slug}`
pub(super) async fn delete_custom_plugin(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<String>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let slug = path.into_inner();
    if queries::custom_plugins::find_by_slug(&state.pool, &slug)
        .await?
        .is_none()
    {
        return Err(AppError::not_found("自定义插件不存在"));
    }
    let plugin_id = plugins::custom_plugin_id(&slug);
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    queries::custom_plugins::delete(&mut *tx, &slug).await?;
    queries::plugins::delete(&mut *tx, &plugin_id).await?;
    // 保留通道数据但停用，避免重建同 slug 后旧通道与旧 token 自动复活。
    queries::channels::disable_for_hook_type(&mut *tx, &plugin_id).await?;
    tx.commit().await?;
    audit_best_effort(
        &state.pool,
        &actor,
        "custom_plugin.delete",
        "custom_plugin",
        Some(slug.clone()),
        None,
        ip.as_deref(),
    )
    .await;

    reload_custom_after_update(&state.pool, &slug).await;
    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

/// 写入已经提交，热加载失败时保留原响应并在后台重新拉取最新注册表。
async fn reload_custom_after_update(pool: &sqlx::MySqlPool, slug: &str) {
    static RETRY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    if let Err(err) = plugins::reload_custom(pool).await {
        tracing::error!(
            error = %err,
            slug,
            "自定义插件已保存，注册表热加载失败，将自动重试"
        );
        let pool = pool.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = pool.close_event() => {}
                _ = retry_custom_reload(&RETRY, Duration::from_secs(1), || plugins::reload_custom(&pool)) => {}
            }
        });
    }
}

/// 只合并等待中的重试。查询前释放等待锁，确保查询快照之后提交的改动也能安排重试。
async fn retry_custom_reload<F: Future<Output = Result<(), AppError>>>(
    gate: &tokio::sync::Mutex<()>,
    mut delay: Duration,
    mut reload: impl FnMut() -> F,
) {
    while let Ok(waiting) = gate.try_lock() {
        tokio::time::sleep(delay).await;
        drop(waiting);
        match reload().await {
            Ok(()) => {
                tracing::info!("自定义插件注册表已重新加载");
                return;
            }
            Err(err) => {
                delay = (delay * 2).min(Duration::from_secs(60));
                tracing::warn!(error = %err, retry_seconds = delay.as_secs(), "自定义插件热加载重试失败");
            }
        }
    }
}

/// 是否命中唯一索引冲突（SQLSTATE 23000）。
fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db_err) if db_err.is_unique_violation())
}

/// 自定义插件视图；不含任何密钥。
fn custom_plugin_view(row: &CustomPluginRow, base: &str) -> Value {
    let hook_type = plugins::custom_plugin_id(&row.slug);
    json!({
        "id": row.id,
        "slug": row.slug,
        "name": row.name,
        "description": row.description,
        "enabled": row.enabled,
        "body_limit": row.body_limit,
        "delivery_headers": row.delivery_headers,
        "message_rules": row.message_rules,
        "hook_type": hook_type,
        // 新地址不含凭据；令牌与签名密钥只在创建/轮换通道时展示一次。
        "webhook_url": format!("{base}/webhook/{hook_type}"),
        "created_at": isoformat(row.created_at),
        "updated_at": isoformat(row.updated_at),
    })
}

/// 自定义插件字段校验错误统一映射为 400。
fn custom_bad_request(err: AppError) -> AppError {
    AppError::bad_request(err.detail().to_string())
}

/// 校验自定义请求体上限；`None` 表示使用全局值，`0` 表示清除覆盖。
fn validate_custom_body_limit(value: Option<i64>) -> Result<Option<i32>, AppError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value == 0 {
        return Ok(None);
    }
    if !(plugins::custom::BODY_LIMIT_MIN..=plugins::custom::BODY_LIMIT_MAX).contains(&value) {
        return Err(AppError::bad_request(format!(
            "请求体上限需在 {} 到 {} 字节之间；0 表示清除覆盖",
            plugins::custom::BODY_LIMIT_MIN,
            plugins::custom::BODY_LIMIT_MAX
        )));
    }
    Ok(Some(value as i32))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::mysql::MySqlPoolOptions;

    #[tokio::test]
    async fn reload_retries_merge_waiters_and_stop_on_success() {
        let gate = tokio::sync::Mutex::new(());
        let mut attempts = 0;
        let retry = retry_custom_reload(&gate, Duration::from_millis(1), || {
            attempts += 1;
            std::future::ready(if attempts == 1 {
                Err(AppError::database_busy("模拟临时故障"))
            } else {
                Ok(())
            })
        });
        let duplicate = retry_custom_reload(&gate, Duration::from_millis(1), || async {
            panic!("重复等待的热加载应被合并");
        });
        tokio::join!(biased; retry, duplicate);
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn reload_does_not_merge_an_update_after_the_query_started() {
        let gate = tokio::sync::Mutex::new(());
        let started = tokio::sync::Notify::new();
        let mut refreshed = false;
        let first = retry_custom_reload(&gate, Duration::ZERO, || async {
            started.notify_one();
            tokio::task::yield_now().await;
            Ok(())
        });
        let later = async {
            started.notified().await;
            retry_custom_reload(&gate, Duration::ZERO, || {
                refreshed = true;
                std::future::ready(Ok(()))
            })
            .await;
        };
        tokio::join!(biased; first, later);
        assert!(refreshed, "已开始的查询可能读不到后来提交的更新");
    }

    #[tokio::test]
    async fn reload_custom_failure_is_logged_without_panicking_or_changing_builtins() {
        let pool = MySqlPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("mysql://root@127.0.0.1:1/never")
            .expect("构造惰性测试连接池失败");
        // 数据库不可达时热加载失败只记录日志，不向管理端调用方传播错误。
        reload_custom_after_update(&pool, "broken").await;
        assert!(plugins::registry().get("dingtalk").is_some());
    }
}
