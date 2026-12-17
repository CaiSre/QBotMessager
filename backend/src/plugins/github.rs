//! GitHub 入站插件：HMAC-SHA256 验签、投递去重与路径凭据。

use std::borrow::Cow;

use actix_web::HttpRequest;
use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use super::{
    CHANNEL_SECRET_MAX, ChannelField, ChannelFieldKind, HookPlugin, Inbound, PluginMeta,
    PreparedChannel, QueueFullPolicy, Reject,
};
use crate::adapters::{Adapter, AdapterError, GitHubAdapter, UnifiedMessage};
use crate::crypto::{decrypt_secret, encrypt_secret, hex_lower, random_token};
use crate::db::models::Channel;
use crate::error::AppError;

/// 事件类型头。
const EVENT_HEADER: &str = "X-GitHub-Event";
/// 投递 ID 头。
const DELIVERY_HEADER: &str = "X-GitHub-Delivery";
/// 签名头。
const SIGNATURE_HEADER: &str = "X-Hub-Signature-256";

/// 通道级字段：签名密钥。
const CHANNEL_FIELDS: [ChannelField; 1] = [ChannelField {
    key: Cow::Borrowed("secret"),
    label: Cow::Borrowed("签名密钥 Secret"),
    kind: ChannelFieldKind::Secret,
    required: false,
    help: Cow::Borrowed("留空时自动生成，用于校验 X-Hub-Signature-256；仅在创建/轮换时展示一次。"),
}];

static META: PluginMeta = PluginMeta {
    id: Cow::Borrowed("github"),
    name: Cow::Borrowed("GitHub"),
    description: Cow::Borrowed(
        "接收 GitHub Webhook，校验 HMAC-SHA256 签名，并按事件和通道配置投递到 QQ 或微信。",
    ),
    version: Cow::Borrowed(env!("CARGO_PKG_VERSION")),
    token_in_path: true,
    accepts_path_token: true,
    body_targets: true,
    replay_guard: true,
    queue_full: QueueFullPolicy::SyncFallback,
    default_enabled: true,
    channel_fields: Cow::Borrowed(&CHANNEL_FIELDS),
    path_hint: Some(Cow::Borrowed("GitHub 通道请使用 /webhook/github/{token}")),
};

/// GitHub 入站插件。
pub struct GitHubPlugin;

impl HookPlugin for GitHubPlugin {
    fn meta(&self) -> &PluginMeta {
        &META
    }

    fn body_limit(&self, settings: &crate::services::runtime_settings::RuntimeSettings) -> usize {
        settings.github_max_body_bytes()
    }

    fn event(&self, req: &HttpRequest) -> Option<String> {
        req.headers()
            .get(EVENT_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    }

    fn verify(&self, ctx: &Inbound<'_>) -> Result<(), Reject> {
        let stored = ctx
            .channel
            .extra
            .as_ref()
            .and_then(|extra| extra.get("secret_cipher"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if stored.is_empty() {
            return Err(Reject::new(
                StatusCode::UNAUTHORIZED,
                401,
                "通道未配置签名密钥",
            ));
        }
        let secret = decrypt_secret(stored, ctx.secret_key).map_err(|_| {
            Reject::new(
                StatusCode::BAD_GATEWAY,
                502,
                "签名密钥无法解密，请检查 APP_SECRET_KEY",
            )
        })?;

        let header = ctx
            .req
            .headers()
            .get(SIGNATURE_HEADER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .trim();
        if !header.starts_with("sha256=") {
            return Err(Reject::new(
                StatusCode::UNAUTHORIZED,
                401,
                "缺少 X-Hub-Signature-256 签名",
            ));
        }

        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| {
            Reject::new(
                StatusCode::BAD_GATEWAY,
                502,
                "签名密钥无法解密，请检查 APP_SECRET_KEY",
            )
        })?;
        mac.update(ctx.raw);
        let expected = format!("sha256={}", hex_lower(&mac.finalize().into_bytes()));
        if expected.as_bytes().ct_eq(header.as_bytes()).unwrap_u8() != 1 {
            return Err(Reject::new(StatusCode::UNAUTHORIZED, 401, "签名不匹配"));
        }
        Ok(())
    }

    fn parse(&self, payload: &Value, event: &str) -> Result<UnifiedMessage, AdapterError> {
        GitHubAdapter::new().parse(payload, event)
    }

    fn delivery_id(&self, ctx: &Inbound<'_>, _payload: &Value) -> Option<String> {
        ctx.req
            .headers()
            .get(DELIVERY_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    fn respond(&self, status: StatusCode, errcode: u16, errmsg: &str) -> HttpResponse {
        let body = if errcode == 0 {
            json!({"ok": true})
        } else {
            json!({"ok": false, "error": errmsg})
        };
        HttpResponse::build(status).json(body)
    }

    fn webhook_url(&self, base: &str, token: &str) -> String {
        format!("{base}/webhook/github/{token}")
    }

    fn prepare_channel(
        &self,
        secret: Option<&str>,
        secret_key: Option<&str>,
    ) -> Result<PreparedChannel, AppError> {
        let secret = match secret.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => {
                if value.chars().count() > CHANNEL_SECRET_MAX {
                    return Err(AppError::validation(format!(
                        "Secret 最长 {CHANNEL_SECRET_MAX} 个字符"
                    )));
                }
                value.to_string()
            }
            None => random_token(32),
        };
        Ok(PreparedChannel {
            extra: Some(json!({
                "secret_cipher": encrypt_secret(&secret, secret_key),
            })),
            secret_plain: Some(secret),
        })
    }

    fn rotate_channel(
        &self,
        channel: &Channel,
        secret_key: Option<&str>,
    ) -> Result<PreparedChannel, AppError> {
        let secret = random_token(32);
        let mut object = match channel.extra.clone() {
            Some(Value::Object(object)) => object,
            _ => serde_json::Map::new(),
        };
        object.insert(
            "secret_cipher".to_string(),
            Value::String(encrypt_secret(&secret, secret_key)),
        );
        Ok(PreparedChannel {
            extra: Some(Value::Object(object)),
            secret_plain: Some(secret),
        })
    }
}
