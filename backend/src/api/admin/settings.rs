//! 运行期系统设置管理端点。

use actix_web::{HttpRequest, HttpResponse, web};
use serde_json::{Value, json};

use crate::api::AuthUser;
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
    let value = value.trim().trim_end_matches('/');
    if value.is_empty() {
        return Ok(qq::DEFAULT_HOST.to_string());
    }
    qq::validate_host(value).map_err(AppError::validation)?;
    let parsed = url::Url::parse(value)
        .map_err(|_| AppError::validation("QQ 接口地址必须是以 https:// 开头的完整地址"))?;
    let Some(hostname) = parsed.host_str() else {
        return Err(AppError::validation(
            "QQ 接口地址必须是以 https:// 开头的完整地址",
        ));
    };
    let allowed = allowed_hosts
        .iter()
        .any(|item| item.trim().eq_ignore_ascii_case(hostname));
    if !allowed {
        return Err(AppError::validation("QQ 接口地址不在允许的主机列表中"));
    }
    // 上面的校验已限定 https、默认端口与根路径，规范形式只剩 scheme + 主机。
    Ok(format!("https://{}", hostname.to_ascii_lowercase()))
}

// --------------------------------------------------------------------- 系统设置

/// 系统设置 PATCH 的串行化闸门：persist 与 apply 合并为同一临界区，
/// 避免并发 PATCH 交叉写入后数据库与内存缓存不一致。
static SETTINGS_PATCH_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `GET /api/admin/settings`
pub(super) async fn get_settings(state: web::Data<AppState>) -> Result<HttpResponse, AppError> {
    let runtime = state.settings();
    Ok(HttpResponse::Ok().json(settings_payload(&runtime)))
}

/// `PATCH /api/admin/settings`
pub(super) async fn patch_settings(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<Value>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let Value::Object(changes) = body.into_inner() else {
        return Err(AppError::validation("请求体必须是 JSON 对象"));
    };
    if let Some(Value::String(value)) = changes.get("qq_host") {
        if value.trim().is_empty() {
            return Err(AppError::bad_request("QQ API 域名不能为空"));
        }
        validate_qq_host(value, &state.config.qq_allowed_hosts)
            .map_err(|err| AppError::bad_request(err.detail().to_string()))?;
    }

    let values = {
        let runtime = state.settings();
        runtime.validate(&changes)?
    };
    if values.is_empty() {
        let runtime = state.settings();
        return Ok(HttpResponse::Ok().json(settings_payload(&runtime)));
    }

    // persist 成功即数据库已正确；随后无论审计成败都要更新缓存，
    // 保证库与缓存一致优先，审计属旁路（失败只记日志）。
    let _gate = SETTINGS_PATCH_GATE.lock().await;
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
    Ok(HttpResponse::Ok().json(settings_payload(&runtime)))
}

/// 管理端设置视图（`kind` 沿用前端契约的 `"string"` 拼写）。
fn settings_payload(runtime: &RuntimeSettings) -> Value {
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
    })
}

/// 未显式设置时关闭注册，与系统设置目录的默认值一致。
fn register_env_default() -> bool {
    std::env::var("REGISTER_ENABLED")
        .map(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on" | "y" | "t"
            )
        })
        .unwrap_or(false)
}

fn kind_name(kind: SettingKind) -> &'static str {
    match kind {
        SettingKind::Bool => "bool",
        SettingKind::Int => "int",
        SettingKind::Float => "float",
        SettingKind::Str => "string",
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
