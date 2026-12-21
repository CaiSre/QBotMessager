//! 运行期系统设置管理端点。

use actix_web::{HttpRequest, HttpResponse, web};
use serde_json::{Value, json};

use crate::api::AuthUser;
use crate::config::{AppMode, Config};
use crate::error::AppError;
use crate::services::audit::{self, AuditEntry};
use crate::services::qq;
use crate::services::runtime_settings::{
    self, RuntimeSettings, SettingKind, SettingSource, SettingValue,
};
use crate::state::AppState;

/// 校验并规范化 QQ 接口地址。
///
/// 返回小写主机、无尾斜杠、无默认端口的规范形式：写库的是规范值，
/// `account_key`（token 缓存与频控键）与 `shard_of`（分片键）才不会因为
/// 大小写或 `:443` 把同一个机器人拆成两份。
fn validate_qq_host(value: &str, allowed_hosts: &[String]) -> Result<String, AppError> {
    let canonical = qq::canonical_host(value).map_err(AppError::validation)?;
    if !qq::host_allowed(&canonical, allowed_hosts) {
        return Err(AppError::validation("QQ 接口地址不在允许的主机列表中"));
    }
    Ok(canonical)
}

// --------------------------------------------------------------------- 系统设置

/// 系统设置 PATCH 的串行化闸门：persist 与 apply 合并为同一临界区，
/// 避免并发 PATCH 交叉写入后数据库与内存缓存不一致。
static SETTINGS_PATCH_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `GET /api/admin/settings`
pub(super) async fn get_settings(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let runtime = state.settings();
    Ok(HttpResponse::Ok().json(settings_payload(&state.config, &runtime)))
}

/// `PATCH /api/admin/settings`
pub(super) async fn patch_settings(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<Value>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let Value::Object(mut changes) = body.into_inner() else {
        return Err(AppError::bad_request("请求体必须是 JSON 对象"));
    };
    if let Some(Value::String(value)) = changes.get("qq_host") {
        if value.trim().is_empty() {
            return Err(AppError::bad_request("QQ API 域名不能为空"));
        }
        let canonical = validate_qq_host(value, &state.config.qq_allowed_hosts)
            .map_err(|err| AppError::bad_request(err.detail().to_string()))?;
        changes.insert("qq_host".to_string(), Value::String(canonical));
    }

    // 校验、落库和内存应用必须处于同一临界区：并发 PATCH 若基于同一份旧快照
    // 分别通过校验，合并后的跨字段组合（如额度与提醒时机）可能非法。
    let _gate = SETTINGS_PATCH_GATE.lock().await;
    let values = {
        let runtime = state.settings();
        runtime.validate(&changes)?
    };
    if values.is_empty() {
        let runtime = state.settings();
        return Ok(HttpResponse::Ok().json(settings_payload(&state.config, &runtime)));
    }

    // persist 成功即数据库已正确；随后无论审计成败都要更新缓存，
    // 保证库与缓存一致优先，审计属旁路（失败只记日志）。
    {
        let runtime = state.settings().clone();
        runtime.persist(&state.pool, &values).await?;
    }

    {
        let mut runtime = state
            .runtime
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runtime.apply(&values);
        runtime.apply_side_effects(&state.limiters, &state.login_limiter, &state.issue_limiter);
    }

    let mut detail = serde_json::Map::new();
    for (key, value) in &values {
        let rendered = if runtime_settings::spec(key).is_some_and(|item| item.secret) {
            "******".to_string()
        } else {
            setting_display(value)
        };
        detail.insert(key.clone(), Value::String(rendered));
    }
    let ip = state.client_ip(&req);
    if let Err(err) = audit::record_audit(
        &state.pool,
        AuditEntry {
            actor_user_id: Some(actor.id),
            action: "settings.update",
            target_type: Some("system_setting"),
            target_id: None,
            detail: Some(json!({"values": Value::Object(detail)})),
            ip: ip.as_deref(),
        },
    )
    .await
    {
        tracing::warn!(error = %err, "写入系统设置审计日志失败");
    }

    let runtime = state.settings();
    Ok(HttpResponse::Ok().json(settings_payload(&state.config, &runtime)))
}

/// 管理端设置视图（`kind` 与规格一致，文本类型序列化为 `"str"`）。
fn settings_payload(config: &Config, runtime: &RuntimeSettings) -> Value {
    let groups: Vec<Value> = runtime
        .describe_groups()
        .into_iter()
        .map(|group| {
            let items: Vec<Value> = group
                .items
                .into_iter()
                .map(|item| {
                    json!({
                        "key": item.key,
                        "label": item.label,
                        "description": item.description,
                        "section": item.section,
                        "kind": kind_name(item.kind),
                        "value": item.value,
                        "default": item.default,
                        "minimum": item.minimum,
                        "maximum": item.maximum,
                        "options": item.options,
                        "source": item.source,
                        "secret": item.secret,
                        "has_value": item.has_value,
                    })
                })
                .collect();
            json!({"name": group.name, "items": items})
        })
        .collect();
    json!({
        "register_enabled": runtime.register_enabled(),
        "register_enabled_source": match runtime.source_of("register_enabled") {
            SettingSource::Database => "database",
            _ => "env",
        },
        "env_default": register_env_default(),
        "groups": groups,
        "deployment": deployment_payload(config),
    })
}

/// 只读启动与部署信息：仅返回非敏感运行值与布尔配置状态，
/// 绝不包含数据库连接串、主密钥、引导邮箱或密码原文。
fn deployment_payload(config: &Config) -> Value {
    let app_mode = match config.app_mode {
        AppMode::All => "all",
        AppMode::Web => "web",
        AppMode::Worker => "worker",
    };
    json!({
        "app_mode": app_mode,
        "worker_shards": config.worker_shards,
        "worker_shard_indices": config.worker_shard_indices,
        "http_port": config.http_port,
        "worker_health_bind": config.worker_health_addr.map(|addr| addr.to_string()),
        "actix_workers": config.actix_workers,
        "static_dir": config.static_dir.to_string_lossy().to_string(),
        "db_pool_size": config.db_pool_size,
        "db_max_overflow": config.db_max_overflow,
        "db_pool_timeout": config.db_pool_timeout,
        "qq_allowed_hosts": config.qq_allowed_hosts,
        "mysql_configured": !config.mysql_url.trim().is_empty(),
        "app_secret_key_configured": config.app_secret_key.is_some(),
        "plaintext_secrets": config.app_secret_key.is_none(),
        "bootstrap_owner_configured": !config.bootstrap_owner_email.trim().is_empty()
            && !config.bootstrap_owner_password.is_empty(),
    })
}

/// 未显式设置时关闭注册，与系统设置目录的默认值一致。
fn register_env_default() -> bool {
    std::env::var("REGISTER_ENABLED")
        .ok()
        .and_then(|raw| runtime_settings::parse_bool_text(&raw))
        .unwrap_or(false)
}

fn kind_name(kind: SettingKind) -> &'static str {
    match kind {
        SettingKind::Bool => "bool",
        SettingKind::Int => "int",
        SettingKind::Float => "float",
        SettingKind::Str => "str",
        SettingKind::Select => "select",
    }
}

fn setting_display(value: &SettingValue) -> String {
    match value {
        SettingValue::Bool(value) => {
            if *value {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        SettingValue::Int(value) => value.to_string(),
        SettingValue::Float(value) => value.to_string(),
        SettingValue::Str(value) => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qq_host_is_stored_in_canonical_form() {
        let allowed = vec!["api.bot.qq.com".to_string()];
        for input in [
            "HTTPS://API.BOT.QQ.COM",
            "https://api.bot.qq.com/",
            "https://api.bot.qq.com:443",
            "https://API.Bot.QQ.Com:443/",
            "  https://api.bot.qq.com  ",
        ] {
            assert_eq!(
                validate_qq_host(input, &allowed).expect("白名单主机应通过"),
                "https://api.bot.qq.com",
                "{input}"
            );
        }
        // 空值回落到默认域名，同样是规范形式。
        assert_eq!(validate_qq_host("  ", &allowed).unwrap(), qq::DEFAULT_HOST);
        // 非默认端口与白名单外的主机仍然拒绝。
        assert!(validate_qq_host("https://api.bot.qq.com:8443", &allowed).is_err());
        assert!(validate_qq_host("https://evil.example.com", &allowed).is_err());
    }
}
