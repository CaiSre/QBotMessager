//! OAuth 提供方管理端点。

use actix_web::{HttpRequest, HttpResponse, web};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{MySql, QueryBuilder};

use crate::api::AuthUser;
use crate::crypto::{encrypt_secret, mask_stored_secret};
use crate::db::queries;
use crate::error::AppError;
use crate::state::AppState;

use super::{audit_tx, default_true, ensure_max_length, ensure_min_length, ensure_optional_length};

/// GitHub OAuth 预设值。
const GITHUB_PRESET_AUTHORIZATION_URL: &str = "https://github.com/login/oauth/authorize";
const GITHUB_PRESET_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const GITHUB_PRESET_USERINFO_URL: &str = "https://api.github.com/user";
const GITHUB_PRESET_SCOPES: &str = "read:user user:email";
const GITHUB_PRESET_EMAIL_FIELD: &str = "email";
const GITHUB_PRESET_ID_FIELD: &str = "id";
const GITHUB_PRESET_NAME_FIELD: &str = "login";

/// 新建 OAuth 提供方。
#[derive(Debug, Deserialize)]
pub(super) struct OAuthIn {
    key: String,
    display_name: String,
    client_id: String,
    client_secret: String,
    #[serde(default)]
    authorization_url: String,
    #[serde(default)]
    token_url: String,
    #[serde(default)]
    userinfo_url: String,
    #[serde(default)]
    scopes: String,
    #[serde(default = "default_email_field")]
    email_field: String,
    #[serde(default = "default_id_field")]
    id_field: String,
    #[serde(default = "default_name_field")]
    name_field: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    email_verified: Option<bool>,
    #[serde(default)]
    use_github_preset: bool,
}

/// 修改 OAuth 提供方；缺失字段保持不变。
#[derive(Debug, Deserialize)]
pub(super) struct OAuthPatch {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    authorization_url: Option<String>,
    #[serde(default)]
    token_url: Option<String>,
    #[serde(default)]
    userinfo_url: Option<String>,
    #[serde(default)]
    scopes: Option<String>,
    #[serde(default)]
    email_field: Option<String>,
    #[serde(default)]
    id_field: Option<String>,
    #[serde(default)]
    name_field: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    email_verified: Option<bool>,
}

fn default_email_field() -> String {
    "email".to_string()
}

fn default_id_field() -> String {
    "id".to_string()
}

fn default_name_field() -> String {
    "name".to_string()
}

// --------------------------------------------------------------------- OAuth 提供方

/// `GET /api/admin/oauth-providers`
pub(super) async fn list_oauth_providers(
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let rows = queries::oauth::list_all(&state.pool).await?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "id": row.id,
                "key": row.key,
                "display_name": row.display_name,
                "client_id": row.client_id,
                "client_secret_masked": mask_stored_secret(&row.client_secret),
                "authorization_url": row.authorization_url,
                "token_url": row.token_url,
                "userinfo_url": row.userinfo_url,
                "scopes": row.scopes,
                "email_field": row.email_field,
                "id_field": row.id_field,
                "name_field": row.name_field,
                "enabled": row.enabled,
                "email_verified": row.email_verified,
            })
        })
        .collect();
    Ok(HttpResponse::Ok().json(items))
}

/// `POST /api/admin/oauth-providers`
pub(super) async fn create_oauth_provider(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    body: web::Json<OAuthIn>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let data = body.into_inner();

    ensure_min_length("key", &data.key, 1)?;
    ensure_max_length("key", &data.key, 64)?;
    validate_oauth_key(&data.key)?;
    ensure_min_length("display_name", &data.display_name, 1)?;
    ensure_max_length("display_name", &data.display_name, 128)?;
    ensure_min_length("client_id", &data.client_id, 1)?;
    ensure_max_length("client_id", &data.client_id, 255)?;
    ensure_min_length("client_secret", &data.client_secret, 1)?;
    ensure_max_length("client_secret", &data.client_secret, 512)?;

    let mut authorization_url = data.authorization_url;
    let mut token_url = data.token_url;
    let mut userinfo_url = data.userinfo_url;
    let mut scopes = data.scopes.clone();
    let mut email_field = data.email_field.clone();
    let mut id_field = data.id_field.clone();
    let mut name_field = data.name_field.clone();
    let preset = data.use_github_preset && data.key == "github";
    if preset {
        if authorization_url.is_empty() {
            authorization_url = GITHUB_PRESET_AUTHORIZATION_URL.to_string();
        }
        if token_url.is_empty() {
            token_url = GITHUB_PRESET_TOKEN_URL.to_string();
        }
        if userinfo_url.is_empty() {
            userinfo_url = GITHUB_PRESET_USERINFO_URL.to_string();
        }
        if scopes.is_empty() {
            scopes = GITHUB_PRESET_SCOPES.to_string();
        }
        if email_field.is_empty() {
            email_field = GITHUB_PRESET_EMAIL_FIELD.to_string();
        }
        if id_field.is_empty() {
            id_field = GITHUB_PRESET_ID_FIELD.to_string();
        }
        if name_field.is_empty() {
            name_field = GITHUB_PRESET_NAME_FIELD.to_string();
        }
    }

    for (field, value) in [
        ("authorization_url", authorization_url.as_str()),
        ("token_url", token_url.as_str()),
        ("userinfo_url", userinfo_url.as_str()),
    ] {
        if value.is_empty() {
            return Err(AppError::bad_request(format!("{field} 不能为空")));
        }
        ensure_max_length(field, value, 512)?;
        require_https(value)?;
    }
    ensure_max_length("scopes", &scopes, 255)?;
    ensure_min_length("email_field", &email_field, 1)?;
    ensure_max_length("email_field", &email_field, 64)?;
    ensure_min_length("id_field", &id_field, 1)?;
    ensure_max_length("id_field", &id_field, 64)?;
    ensure_min_length("name_field", &name_field, 1)?;
    ensure_max_length("name_field", &name_field, 64)?;

    if queries::oauth::find_by_key(&state.pool, &data.key)
        .await?
        .is_some()
    {
        return Err(AppError::conflict("提供方已存在"));
    }

    // GitHub 预置不再隐式信任邮箱；自动账号关联只认授权响应里的逐响应 verified。
    let email_verified = data.email_verified.unwrap_or(false);
    let encrypted = encrypt_secret(&data.client_secret, state.config.app_secret_key.as_deref());
    let now = Utc::now().naive_utc();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    let result = sqlx::query(
        "INSERT INTO oauth_providers (`key`, display_name, client_id, client_secret, \
         authorization_url, token_url, userinfo_url, scopes, email_field, id_field, name_field, \
         enabled, email_verified, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&data.key)
    .bind(&data.display_name)
    .bind(&data.client_id)
    .bind(&encrypted)
    .bind(&authorization_url)
    .bind(&token_url)
    .bind(&userinfo_url)
    .bind(&scopes)
    .bind(&email_field)
    .bind(&id_field)
    .bind(&name_field)
    .bind(data.enabled)
    .bind(email_verified)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let provider_id = result.last_insert_id() as i64;
    audit_tx(
        &mut tx,
        &actor,
        "oauth.create",
        "oauth_provider",
        Some(data.key.clone()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Created().json(json!({"id": provider_id, "key": data.key})))
}

/// `PATCH /api/admin/oauth-providers/{provider_id}`
pub(super) async fn patch_oauth_provider(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
    body: web::Json<OAuthPatch>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let provider_id = path.into_inner();
    let Some(row) = queries::oauth::find_by_id(&state.pool, provider_id).await? else {
        return Err(AppError::not_found("提供方不存在"));
    };
    let data = body.into_inner();
    ensure_optional_length("display_name", data.display_name.as_deref(), 1, 128)?;
    ensure_optional_length("client_id", data.client_id.as_deref(), 1, 255)?;
    ensure_optional_length("client_secret", data.client_secret.as_deref(), 0, 512)?;
    ensure_optional_length(
        "authorization_url",
        data.authorization_url.as_deref(),
        0,
        512,
    )?;
    ensure_optional_length("token_url", data.token_url.as_deref(), 0, 512)?;
    ensure_optional_length("userinfo_url", data.userinfo_url.as_deref(), 0, 512)?;
    ensure_optional_length("scopes", data.scopes.as_deref(), 0, 255)?;
    ensure_optional_length("email_field", data.email_field.as_deref(), 1, 64)?;
    ensure_optional_length("id_field", data.id_field.as_deref(), 1, 64)?;
    ensure_optional_length("name_field", data.name_field.as_deref(), 1, 64)?;

    for (field, value) in [
        ("authorization_url", data.authorization_url.as_deref()),
        ("token_url", data.token_url.as_deref()),
        ("userinfo_url", data.userinfo_url.as_deref()),
    ]
    .into_iter()
    .filter_map(|(field, value)| value.map(|value| (field, value)))
    {
        if value.is_empty() {
            return Err(AppError::bad_request(format!("{field} 不能为空")));
        }
        require_https(value)?;
    }

    let mut fields: Vec<&'static str> = Vec::new();
    let mut has_updates = false;
    let mut update = QueryBuilder::<MySql>::new("UPDATE oauth_providers SET ");
    let mut separator = "";

    if let Some(value) = data.display_name {
        update
            .push(separator)
            .push("display_name = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("display_name");
    }
    if let Some(value) = data.client_id {
        update.push(separator).push("client_id = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("client_id");
    }
    if let Some(value) = data.client_secret {
        let stored = if value.is_empty() {
            value
        } else {
            encrypt_secret(&value, state.config.app_secret_key.as_deref())
        };
        update
            .push(separator)
            .push("client_secret = ")
            .push_bind(stored);
        separator = ", ";
        has_updates = true;
    }
    if let Some(value) = data.authorization_url {
        update
            .push(separator)
            .push("authorization_url = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("authorization_url");
    }
    if let Some(value) = data.token_url {
        update.push(separator).push("token_url = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("token_url");
    }
    if let Some(value) = data.userinfo_url {
        update
            .push(separator)
            .push("userinfo_url = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("userinfo_url");
    }
    if let Some(value) = data.scopes {
        update.push(separator).push("scopes = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("scopes");
    }
    if let Some(value) = data.email_field {
        update
            .push(separator)
            .push("email_field = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("email_field");
    }
    if let Some(value) = data.id_field {
        update.push(separator).push("id_field = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("id_field");
    }
    if let Some(value) = data.name_field {
        update
            .push(separator)
            .push("name_field = ")
            .push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("name_field");
    }
    if let Some(value) = data.enabled {
        update.push(separator).push("enabled = ").push_bind(value);
        separator = ", ";
        has_updates = true;
        fields.push("enabled");
    }
    if let Some(value) = data.email_verified {
        update
            .push(separator)
            .push("email_verified = ")
            .push_bind(value);
        has_updates = true;
        fields.push("email_verified");
    }

    fields.sort_unstable();
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    if has_updates {
        update.push(" WHERE id = ").push_bind(row.id);
        update.build().execute(&mut *tx).await?;
    }
    audit_tx(
        &mut tx,
        &actor,
        "oauth.update",
        "oauth_provider",
        Some(row.key.clone()),
        Some(json!({"fields": fields})),
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Ok().json(json!({"id": row.id})))
}

/// `DELETE /api/admin/oauth-providers/{provider_id}`
pub(super) async fn delete_oauth_provider(
    actor: AuthUser,
    req: HttpRequest,
    state: web::Data<AppState>,
    path: web::Path<i64>,
) -> Result<HttpResponse, AppError> {
    let actor = actor.0;
    let provider_id = path.into_inner();
    let Some(row) = queries::oauth::find_by_id(&state.pool, provider_id).await? else {
        return Err(AppError::not_found("提供方不存在"));
    };
    let ip = state.client_ip(&req);

    let mut tx = state.pool.begin().await?;
    sqlx::query("DELETE FROM oauth_providers WHERE id = ?")
        .bind(row.id)
        .execute(&mut *tx)
        .await?;
    audit_tx(
        &mut tx,
        &actor,
        "oauth.delete",
        "oauth_provider",
        Some(row.key.clone()),
        None,
        ip.as_deref(),
    )
    .await?;
    tx.commit().await?;

    Ok(HttpResponse::Ok().json(json!({"ok": true})))
}

/// 提供方 key 会拼进登录路由 `/api/auth/oauth/{key}/...` 与前端路径。
///
/// 只接受 URL 路径安全字符：`/`、`.`、空白等会让路由永远匹配不到该提供方，
/// 而表单能创建成功。只校验新提交的值，库里既有的 key 读取时不报错。
fn validate_oauth_key(key: &str) -> Result<(), AppError> {
    let safe = key
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_');
    if !safe {
        return Err(AppError::validation("key 只能包含小写字母、数字、- 与 _"));
    }
    Ok(())
}

/// 提供方 URL 必须是 https（本地开发允许 localhost/回环地址的 http）。
fn require_https(value: &str) -> Result<(), AppError> {
    let parsed = url::Url::parse(value)
        .map_err(|_| AppError::bad_request("提供方 URL 必须为 https（本地开发可用 localhost）"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::bad_request("提供方 URL 不能包含用户信息"));
    }
    if parsed.query().is_some_and(|value| !value.is_empty())
        || parsed.fragment().is_some_and(|value| !value.is_empty())
    {
        return Err(AppError::bad_request("提供方 URL 不能包含查询参数或锚点"));
    }
    let local = parsed
        .host_str()
        .map(|host| {
            matches!(
                host.trim_matches(['[', ']']).to_ascii_lowercase().as_str(),
                "localhost" | "127.0.0.1" | "::1"
            )
        })
        .unwrap_or(false);
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if local => Ok(()),
        _ => Err(AppError::bad_request(
            "提供方 URL 必须为 https（本地开发可用 localhost）",
        )),
    }
}
