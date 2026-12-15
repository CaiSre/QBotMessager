//! QQ 机器人事件回调。
//!
//! 入口不经过登录鉴权，安全性完全依赖 Ed25519 签名：平台用机器人 AppSecret
//! 派生密钥，对 `X-Signature-Timestamp + Body` 签名；请求头 `X-Bot-Appid`
//! 只用于选择凭据，不构成身份证明。
//!
//! 本模块只消费扫码绑定需要的两类事件：
//! - `FRIEND_ADD`：用户通过带 `callback_data` 的分享链接添加机器人；
//! - `C2C_MESSAGE_CREATE`：已是好友的用户在单聊中发送绑定码。
//!
//! 其余事件只回 ACK，由平台按需重试；未知 opcode 同样回 ACK，避免反复推送。

use actix_web::{HttpRequest, HttpResponse, web};
use chrono::Utc;
use serde_json::{Value, json};

use crate::crypto::decrypt_secret;
use crate::db::models::{BotProfile, DeliveryAccount, QqAccount};
use crate::db::queries;
use crate::error::AppError;
use crate::services::delivery::binding::{RecipientBindOutcome, consume_recipient_bind_code};
use crate::services::qq::is_valid_target;
use crate::services::qq_bind;
use crate::state::AppState;

/// 回调请求体上限；平台事件远小于此值。
const MAX_CALLBACK_BODY: usize = 1024 * 1024;

/// 注册 QQ 机器人回调路由。
pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.service(web::resource("/qqbot/callback").route(web::post().to(handle_callback)));
}

/// 处理一次平台回调。
async fn handle_callback(
    req: HttpRequest,
    body: web::Payload,
    state: web::Data<AppState>,
) -> Result<HttpResponse, AppError> {
    let app_id = required_header(&req, "x-bot-appid")?;
    let body = match body.to_bytes_limited(MAX_CALLBACK_BODY).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return Err(AppError::bad_request("回调请求体读取失败")),
        Err(_) => return Err(AppError::bad_request("回调请求体过大")),
    };
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|_| AppError::bad_request("回调请求不是合法 JSON"))?;
    let op = payload
        .get("op")
        .and_then(Value::as_u64)
        .unwrap_or_default();

    if !matches!(op, 0 | 13) {
        return Ok(ack());
    }

    let profiles = queries::bots::find_by_appid(&state.pool, app_id).await?;
    let accounts =
        queries::qq_accounts::find_enabled_by_appid_with_owner(&state.pool, app_id).await?;
    if profiles.is_empty() && accounts.is_empty() {
        return Err(AppError::not_found("未找到对应的机器人配置"));
    }
    let secret_key = state.config.app_secret_key.as_deref();

    if op == 13 {
        return validation_response(&payload, &profiles, &accounts, secret_key);
    }

    let signature = required_header(&req, "x-signature-ed25519")?;
    let timestamp = required_header(&req, "x-signature-timestamp")?;
    let verified = profiles.iter().any(|profile| {
        secret_of(profile, secret_key).is_some_and(|secret| {
            qq_bind::verify_event_signature(&secret, timestamp, &body, signature)
        })
    }) || accounts.iter().any(|(qq, _)| {
        decrypt_secret(&qq.qq_app_secret, secret_key)
            .ok()
            .is_some_and(|secret| {
                qq_bind::verify_event_signature(&secret, timestamp, &body, signature)
            })
    });
    if !verified {
        return Err(AppError::unauthorized("回调签名校验失败"));
    }

    let event = payload.get("t").and_then(Value::as_str).unwrap_or_default();
    let data = payload.get("d").cloned().unwrap_or(Value::Null);
    match event {
        "FRIEND_ADD" => {
            let openid = data
                .get("openid")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| is_valid_target(value));
            let code = data
                .get("scene_param")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if let (Some(openid), Some(code)) = (openid, code) {
                complete_binding(&state, app_id, &accounts, code, openid).await;
            }
        }
        "C2C_MESSAGE_CREATE" => {
            let openid = data
                .get("author")
                .and_then(|author| {
                    author
                        .get("user_openid")
                        .or_else(|| author.get("id"))
                        .and_then(Value::as_str)
                })
                .map(str::trim)
                .filter(|value| is_valid_target(value));
            let code = data
                .get("content")
                .and_then(Value::as_str)
                .and_then(qq_bind::parse_bind_code);
            if let (Some(openid), Some(code)) = (openid, code) {
                complete_binding(&state, app_id, &accounts, &code, openid).await;
            }
        }
        _ => {}
    }

    Ok(ack())
}

/// `op = 13`：返回 `event_ts + plain_token` 的签名。
fn validation_response(
    payload: &Value,
    profiles: &[BotProfile],
    accounts: &[(QqAccount, DeliveryAccount)],
    secret_key: Option<&str>,
) -> Result<HttpResponse, AppError> {
    let data = payload
        .get("d")
        .ok_or_else(|| AppError::bad_request("缺少回调验证数据"))?;
    let plain_token = data
        .get("plain_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::bad_request("缺少 plain_token"))?;
    let event_ts = data
        .get("event_ts")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::bad_request("缺少 event_ts"))?;

    for profile in profiles {
        if let Some(secret) = secret_of(profile, secret_key)
            && let Some(signature) = qq_bind::validation_signature(&secret, event_ts, plain_token)
        {
            return Ok(HttpResponse::Ok().json(json!({
                "plain_token": plain_token,
                "signature": signature,
            })));
        }
    }
    for (qq, _) in accounts {
        if let Ok(secret) = decrypt_secret(&qq.qq_app_secret, secret_key)
            && let Some(signature) = qq_bind::validation_signature(&secret, event_ts, plain_token)
        {
            return Ok(HttpResponse::Ok().json(json!({
                "plain_token": plain_token,
                "signature": signature,
            })));
        }
    }
    Err(AppError::Internal(
        "机器人 AppSecret 无法解密，无法完成回调验证".to_string(),
    ))
}

/// 执行一次绑定；事件失败只记录日志，仍向平台 ACK。
async fn complete_binding(
    state: &AppState,
    app_id: &str,
    accounts: &[(QqAccount, DeliveryAccount)],
    code: &str,
    openid: &str,
) {
    let now = Utc::now().naive_utc();
    for (_qq, account) in accounts {
        match consume_recipient_bind_code(
            &state.pool,
            account.id,
            "qq",
            code,
            openid,
            state.config.app_secret_key.as_deref(),
            now,
        )
        .await
        {
            Ok(RecipientBindOutcome::Bound { .. } | RecipientBindOutcome::AlreadyBound { .. }) => {
                return;
            }
            Ok(RecipientBindOutcome::Conflict) => {
                tracing::debug!(app_id, account_id = account.id, "平台身份已绑定其他接收人");
                return;
            }
            Ok(RecipientBindOutcome::Unavailable) => {}
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    app_id,
                    account_id = account.id,
                    "接收人绑定写入失败"
                );
                return;
            }
        }
    }
    match qq_bind::complete_binding(&state.pool, app_id, code, openid, now).await {
        Ok(qq_bind::BindOutcome::Bound { .. }) => {}
        Ok(qq_bind::BindOutcome::AlreadyBound { .. }) => {}
        Ok(qq_bind::BindOutcome::Unavailable) => {
            tracing::debug!(app_id, "回调中的绑定码不可用（不存在、跨机器人或已过期）");
        }
        Ok(qq_bind::BindOutcome::Full) => {
            tracing::warn!(app_id, "默认用户 openid 已达上限，扫码绑定未写入");
        }
        Err(err) => tracing::warn!(app_id, error = %err, "扫码绑定写入失败"),
    }
}

/// 读取必填请求头。
fn required_header<'a>(req: &'a HttpRequest, name: &str) -> Result<&'a str, AppError> {
    req.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::bad_request(format!("缺少请求头 {name}")))
}

/// 解密机器人 AppSecret；失败视为该凭据不可用。
fn secret_of(profile: &BotProfile, key: Option<&str>) -> Option<String> {
    decrypt_secret(&profile.qq_app_secret, key).ok()
}

/// HTTP 回调 ACK。
fn ack() -> HttpResponse {
    HttpResponse::Ok().json(json!({ "op": 12, "d": 0 }))
}
