//! 用户自定义入站插件：按管理台配置的请求头与字段映射接收 JSON 请求。
//!
//! 自定义插件与内置插件共用同一条 Webhook 主流程，ID 固定为 `custom-{slug}`：
//! 凭据通过 `X-Webhook-Token` 传递；通道默认使用 token-only 模式（只校验
//! Webhook Token，不强制签名或防重放请求头），也可显式选择 HMAC 签名模式。
//! 签名密钥保存在通道 `extra`；无显式 `auth_mode` 的旧通道按签名模式处理，
//! 缺少密钥时返回 401，管理员轮换凭据后才恢复访问。投递 ID 优先取配置的
//! 请求头，缺失时回退 `X-QBot-Nonce`；token-only 模式仅在携带投递 ID 时
//! 机会性启用防重放，签名模式始终启用防重放。

use std::borrow::Cow;

use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use actix_web::http::header::HeaderMap;
use chrono::Utc;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::{
    ChannelAuthMode, HookPlugin, Inbound, PluginMeta, PreparedChannel, QueueFullPolicy, Reject,
};
use crate::adapters::base::value_text;
use crate::adapters::{AdapterError, FMT_TEXT, UnifiedMessage};
use crate::crypto::{decrypt_secret, hex_lower, random_token, try_encrypt_secret};
use crate::db::models::CustomPluginRow;
use crate::error::AppError;

/// 自定义插件 ID 前缀。
pub const ID_PREFIX: &str = "custom-";
/// slug 最大长度。
pub const SLUG_MAX_LEN: usize = 64;
/// 名称最大长度。
pub const NAME_MAX_LEN: usize = 128;
/// 说明最大长度。
pub const DESCRIPTION_MAX_LEN: usize = 512;
/// 投递 ID 请求头数量上限。
pub const DELIVERY_HEADERS_MAX: usize = 16;
/// 单个请求头名长度上限。
pub const HEADER_NAME_MAX_LEN: usize = 128;
/// `message_rules` JSON 序列化后的字节上限。
pub const MESSAGE_RULES_MAX_BYTES: usize = 8 * 1024;
/// 自定义请求体上限的最小值。
pub const BODY_LIMIT_MIN: i64 = 1024;
/// 自定义请求体上限的最大值（与运行设置的全局上限一致）。
pub const BODY_LIMIT_MAX: i64 = 10_485_760;
/// HMAC 时间戳允许的时钟偏差（秒）。
pub const SIGNATURE_CLOCK_SKEW_SECONDS: i64 = 300;
/// 签名时间戳头。
pub const TIMESTAMP_HEADER: &str = "X-QBot-Timestamp";
/// 签名 nonce 头。
pub const NONCE_HEADER: &str = "X-QBot-Nonce";
/// HMAC-SHA256 签名头。
pub const SIGNATURE_HEADER: &str = "X-QBot-Signature";

/// 自定义插件定义。
pub struct CustomPlugin {
    meta: PluginMeta,
    delivery_headers: Vec<String>,
    message_rules: Value,
    body_limit: Option<usize>,
}

impl CustomPlugin {
    /// 由数据库行构造插件；非法请求头在运行期静默跳过。
    pub fn new(row: CustomPluginRow) -> Self {
        let delivery_headers = headers_from_json(&row.delivery_headers);
        let message_rules = if row.message_rules.is_object() {
            row.message_rules
        } else {
            json!({})
        };
        let body_limit = row
            .body_limit
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| (BODY_LIMIT_MIN as usize..=BODY_LIMIT_MAX as usize).contains(value));
        let path_hint = format!(
            "请使用 /webhook/{ID_PREFIX}{}，并通过 X-Webhook-Token 认证；签名模式还需 X-QBot-Signature",
            row.slug
        );
        let meta = PluginMeta {
            id: Cow::Owned(format!("{ID_PREFIX}{}", row.slug)),
            name: Cow::Owned(row.name),
            description: Cow::Owned(row.description),
            version: Cow::Borrowed(env!("CARGO_PKG_VERSION")),
            token_in_path: false,
            // 兼容旧地址的路径凭据形态；新地址只通过请求头传递 token。
            accepts_path_token: true,
            // 第三方回调里的 openid 不代表 QQ 目标。
            body_targets: false,
            // 声明具备防重放能力；实际是否启用由 `replay_guard()` 按请求判定。
            replay_guard: true,
            queue_full: QueueFullPolicy::Reject503,
            default_enabled: false,
            channel_fields: Cow::Owned(Vec::new()),
            path_hint: Some(Cow::Owned(path_hint)),
        };
        Self {
            meta,
            delivery_headers,
            message_rules,
            body_limit,
        }
    }

    /// 测试用最小构造。
    #[cfg(test)]
    pub(crate) fn for_test(slug: &str, name: &str, delivery_headers: Vec<String>) -> Self {
        Self::new(CustomPluginRow {
            id: 0,
            slug: slug.to_string(),
            name: name.to_string(),
            description: String::new(),
            enabled: true,
            body_limit: None,
            delivery_headers: Value::Array(
                delivery_headers
                    .into_iter()
                    .map(Value::String)
                    .collect::<Vec<_>>(),
            ),
            message_rules: json!({}),
            created_by: 0,
            created_at: chrono::Utc::now().naive_utc(),
            updated_at: chrono::Utc::now().naive_utc(),
        })
    }
}

impl HookPlugin for CustomPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn body_limit(&self, settings: &crate::services::runtime_settings::RuntimeSettings) -> usize {
        self.body_limit.unwrap_or_else(|| settings.max_body_bytes())
    }

    fn parse(&self, payload: &Value, _event: &str) -> Result<UnifiedMessage, AdapterError> {
        let Some(rules) = self
            .message_rules
            .as_object()
            .filter(|rules| !rules.is_empty())
        else {
            let mut message = UnifiedMessage::text(payload.to_string());
            message.source_msgtype = "custom".to_string();
            return Ok(message);
        };

        let title = rule_text(payload, rules, "title");
        let content = rule_text(payload, rules, "content");
        let source = rule_text(payload, rules, "source");
        let url = rule_text(payload, rules, "url");

        let mut parts = Vec::new();
        if !content.is_empty() {
            parts.push(content);
        }
        if !source.is_empty() {
            parts.push(format!("来源：{source}"));
        }
        if !url.is_empty() {
            parts.push(url);
        }

        Ok(UnifiedMessage {
            fmt: FMT_TEXT.to_string(),
            title: (!title.is_empty()).then_some(title),
            body: parts.join("\n"),
            source_msgtype: "custom".to_string(),
            ..UnifiedMessage::default()
        })
    }

    fn delivery_id(&self, ctx: &Inbound<'_>, _payload: &Value) -> Option<String> {
        first_header_value(ctx.req.headers(), &self.delivery_headers)
            .or_else(|| header_value(ctx.req.headers(), NONCE_HEADER))
    }

    /// 签名模式始终启用防重放；token-only 仅在请求携带投递 ID 时机会性启用。
    fn replay_guard(&self, ctx: &Inbound<'_>) -> bool {
        if effective_auth_mode(ctx.channel) == ChannelAuthMode::Token {
            return self.delivery_id(ctx, &Value::Null).is_some();
        }
        true
    }

    /// 自定义插件凭据位于路径第二段，必须覆盖默认实现（默认实现不含 token）。
    fn webhook_url(&self, base: &str, token: &str) -> String {
        let _ = token;
        format!("{base}/webhook/{}", self.meta.id)
    }

    fn supports_token_only(&self) -> bool {
        true
    }

    fn verify(&self, ctx: &Inbound<'_>) -> Result<(), Reject> {
        if effective_auth_mode(ctx.channel) == ChannelAuthMode::Token {
            // token-only 模式仍由 Webhook 主流程校验 X-Webhook-Token、Bearer 或查询参数。
            return Ok(());
        }

        let stored = stored_secret(ctx.channel);
        if stored.is_empty() {
            return Err(Reject::new(
                StatusCode::UNAUTHORIZED,
                401,
                "旧版通道请先轮换凭据以启用签名",
            ));
        }

        let timestamp = header_value(ctx.req.headers(), TIMESTAMP_HEADER)
            .ok_or_else(|| missing_header(TIMESTAMP_HEADER))?;
        valid_nonce(ctx.req.headers())?;
        let signature = header_value(ctx.req.headers(), SIGNATURE_HEADER)
            .ok_or_else(|| missing_header(SIGNATURE_HEADER))?;
        let timestamp: i64 = timestamp
            .parse()
            .map_err(|_| Reject::new(StatusCode::UNAUTHORIZED, 401, "签名时间戳格式非法"))?;
        let now = Utc::now().timestamp();
        if timestamp.abs_diff(now) > u64::try_from(SIGNATURE_CLOCK_SKEW_SECONDS).unwrap_or(u64::MAX)
        {
            return Err(Reject::new(
                StatusCode::UNAUTHORIZED,
                401,
                "签名时间戳已过期",
            ));
        }

        let secret = decrypt_secret(&stored, ctx.secret_key).map_err(|_| {
            Reject::new(
                StatusCode::BAD_GATEWAY,
                502,
                "签名密钥无法解密，请检查 APP_SECRET_KEY",
            )
        })?;
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
            .map_err(|_| Reject::new(StatusCode::BAD_GATEWAY, 502, "签名密钥无法使用"))?;
        mac.update(&canonical_bytes(&self.delivery_headers, ctx));
        let expected = format!("sha256={}", hex_lower(&mac.finalize().into_bytes()));
        if expected.as_bytes().ct_eq(signature.as_bytes()).unwrap_u8() != 1 {
            return Err(Reject::new(StatusCode::UNAUTHORIZED, 401, "签名不匹配"));
        }
        Ok(())
    }

    fn prepare_channel(
        &self,
        secret: Option<&str>,
        secret_key: Option<&str>,
    ) -> Result<PreparedChannel, AppError> {
        let secret = match secret.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) if value.len() < 16 => {
                return Err(AppError::validation("签名密钥至少需要 16 个字符"));
            }
            Some(value) => value.to_string(),
            None => random_token(32),
        };
        let secret_cipher = encrypt_secret_value(&secret, secret_key)?;
        Ok(PreparedChannel {
            extra: Some(json!({
                "secret_cipher": secret_cipher,
                "auth_mode": ChannelAuthMode::Signature.as_str(),
            })),
            secret_plain: Some(secret),
        })
    }

    fn prepare_channel_with_mode(
        &self,
        secret: Option<&str>,
        secret_key: Option<&str>,
        auth_mode: ChannelAuthMode,
    ) -> Result<PreparedChannel, AppError> {
        match auth_mode {
            ChannelAuthMode::Signature => self.prepare_channel(secret, secret_key),
            ChannelAuthMode::Token => {
                if secret.is_some_and(|value| !value.trim().is_empty()) {
                    return Err(AppError::validation(
                        "token-only 模式不接受签名密钥，请清空 Secret",
                    ));
                }
                Ok(PreparedChannel {
                    extra: Some(json!({
                        "auth_mode": ChannelAuthMode::Token.as_str(),
                    })),
                    secret_plain: None,
                })
            }
        }
    }

    fn rotate_channel(
        &self,
        channel: &crate::db::models::Channel,
        secret_key: Option<&str>,
    ) -> Result<PreparedChannel, AppError> {
        if effective_auth_mode(channel) == ChannelAuthMode::Token {
            return Ok(PreparedChannel {
                extra: channel.extra.clone(),
                secret_plain: None,
            });
        }

        let secret = random_token(32);
        let secret_cipher = encrypt_secret_value(&secret, secret_key)?;
        Ok(PreparedChannel {
            extra: Some(json!({
                "secret_cipher": secret_cipher,
                "auth_mode": ChannelAuthMode::Signature.as_str(),
            })),
            secret_plain: Some(secret),
        })
    }

    fn respond(&self, status: StatusCode, _errcode: u16, errmsg: &str) -> HttpResponse {
        if status.is_success() {
            HttpResponse::build(status).json(json!({"ok": true}))
        } else {
            HttpResponse::build(status).json(json!({"ok": false, "error": errmsg}))
        }
    }
}

/// slug 规则：`^[a-z0-9][a-z0-9-]{0,63}$`。
pub fn valid_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= SLUG_MAX_LEN
        && bytes.iter().enumerate().all(|(index, byte)| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || (index > 0 && *byte == b'-')
        })
}

/// HTTP 头名校验（RFC 7230 token）。
pub fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= HEADER_NAME_MAX_LEN
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// 规范化投递请求头数组：去空白、校验名称、忽略大小写去重、限制数量。
pub fn normalize_delivery_headers(headers: &[String]) -> Result<Vec<String>, String> {
    let mut result: Vec<String> = Vec::with_capacity(headers.len());
    let mut seen = std::collections::HashSet::new();
    for header in headers {
        let header = header.trim();
        if header.is_empty() {
            continue;
        }
        if !valid_header_name(header) {
            return Err(format!("请求头名不合法：{header}"));
        }
        if seen.insert(header.to_ascii_lowercase()) {
            result.push(header.to_string());
        }
    }
    // 数量上限按规范化后的有效请求头计数，空项与大小写重复不占名额。
    if result.len() > DELIVERY_HEADERS_MAX {
        return Err(format!("识别请求头最多 {DELIVERY_HEADERS_MAX} 个"));
    }
    Ok(result)
}

/// 校验字段映射：必须是对象，值只能是字符串，总大小不超过上限。
pub fn validate_message_rules(rules: &Value) -> Result<(), String> {
    let Some(object) = rules.as_object() else {
        return Err("字段映射必须是 JSON 对象".to_string());
    };
    if serde_json::to_vec(rules).is_ok_and(|bytes| bytes.len() > MESSAGE_RULES_MAX_BYTES) {
        return Err(format!(
            "字段映射不能超过 {} KiB",
            MESSAGE_RULES_MAX_BYTES / 1024
        ));
    }
    for (key, value) in object {
        let Some(path) = value.as_str() else {
            return Err(format!("字段映射 {key} 的值必须是字符串"));
        };
        if json_pointer(path.trim()).is_none() {
            return Err(format!("字段映射 {key} 的路径不合法，应形如 $.a.b"));
        }
    }
    Ok(())
}

/// 把 `$.a.b` 形式的路径转换为 JSON Pointer（`/a/b`）。
///
/// 仅支持点号分隔的简单路径与 `$` 根节点；非法路径返回 `None`。
pub fn json_pointer(path: &str) -> Option<String> {
    let rest = path.strip_prefix('$')?;
    if rest.is_empty() {
        return Some(String::new());
    }
    if !rest.starts_with('.') {
        return None;
    }
    let mut pointer = String::new();
    for segment in rest[1..].split('.') {
        if segment.is_empty() {
            return None;
        }
        // JSON 数组下标不允许前导零；`01` 既不是合法下标，也不应静默解析成 1。
        if segment.len() > 1
            && segment.starts_with('0')
            && segment.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        pointer.push('/');
        pointer.push_str(&segment.replace('~', "~0").replace('/', "~1"));
    }
    Some(pointer)
}

fn rule_text(payload: &Value, rules: &Map<String, Value>, key: &str) -> String {
    let Some(path) = rules.get(key).and_then(Value::as_str) else {
        return String::new();
    };
    let path = path.trim();
    if path.is_empty() {
        return String::new();
    }
    let Some(pointer) = json_pointer(path) else {
        return String::new();
    };
    payload
        .pointer(&pointer)
        .map(value_text)
        .unwrap_or_default()
}

fn headers_from_json(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty() && valid_header_name(name))
                .take(DELIVERY_HEADERS_MAX)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn first_header_value(headers: &HeaderMap, names: &[String]) -> Option<String> {
    for name in names {
        let Some(value) = headers.get(name.as_str()) else {
            continue;
        };
        let Ok(value) = value.to_str() else {
            continue;
        };
        let value = value.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// 读取通道中加密保存的自定义 Webhook 签名密钥。
fn stored_secret(channel: &crate::db::models::Channel) -> String {
    channel
        .extra
        .as_ref()
        .and_then(|extra| extra.get("secret_cipher"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// 读取通道显式配置的认证模式；旧通道没有该字段时返回 `None`。
pub fn auth_mode(channel: &crate::db::models::Channel) -> Option<ChannelAuthMode> {
    channel
        .extra
        .as_ref()
        .and_then(|extra| extra.get("auth_mode"))
        .and_then(Value::as_str)
        .and_then(ChannelAuthMode::parse)
}

/// 通道生效的认证模式：无显式 `auth_mode` 的旧通道一律按签名模式处理。
pub fn effective_auth_mode(channel: &crate::db::models::Channel) -> ChannelAuthMode {
    auth_mode(channel).unwrap_or(ChannelAuthMode::Signature)
}

fn missing_header(name: &str) -> Reject {
    Reject::new(StatusCode::UNAUTHORIZED, 401, format!("缺少 {name} 签名头"))
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 加密签名密钥；失败时让通道创建/轮换失败，不降级为明文。
fn encrypt_secret_value(secret: &str, key: Option<&str>) -> Result<String, AppError> {
    try_encrypt_secret(secret, key)
        .map_err(|err| AppError::internal(format!("签名密钥加密失败：{err}")))
}

/// 构造 HMAC 覆盖的规范化请求内容。
fn canonical_bytes(delivery_headers: &[String], ctx: &Inbound<'_>) -> Vec<u8> {
    let body_hash = hex_lower(&Sha256::digest(ctx.raw));
    let mut canonical = format!(
        "{}\n{}\n{}\n{}\n{}",
        ctx.req.method(),
        ctx.req.path(),
        header_value(ctx.req.headers(), TIMESTAMP_HEADER).unwrap_or_default(),
        header_value(ctx.req.headers(), NONCE_HEADER).unwrap_or_default(),
        body_hash
    )
    .into_bytes();
    for name in delivery_headers {
        let value = header_value(ctx.req.headers(), name).unwrap_or_default();
        canonical.push(b'\n');
        canonical.extend_from_slice(name.to_ascii_lowercase().as_bytes());
        canonical.push(b':');
        canonical.extend_from_slice(value.as_bytes());
    }
    canonical
}

fn valid_nonce(headers: &HeaderMap) -> Result<String, Reject> {
    let nonce = header_value(headers, NONCE_HEADER).ok_or_else(|| missing_header(NONCE_HEADER))?;
    let valid = (16..=128).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~'));
    if valid {
        Ok(nonce)
    } else {
        Err(Reject::new(StatusCode::UNAUTHORIZED, 401, "nonce 格式非法"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_rules_match_contract() {
        for slug in [
            "a",
            "order-event",
            "0abc",
            "a-b-c",
            &"a".repeat(SLUG_MAX_LEN),
        ] {
            assert!(valid_slug(slug), "{slug}");
        }
        for slug in [
            "",
            "-a",
            "A",
            "a_b",
            "a.b",
            "a b",
            &"a".repeat(SLUG_MAX_LEN + 1),
            "中文",
        ] {
            assert!(!valid_slug(slug), "{slug}");
        }
    }

    #[test]
    fn header_names_and_normalization() {
        assert!(valid_header_name("X-Delivery-Id"));
        assert!(valid_header_name("x_custom~1"));
        assert!(!valid_header_name(""));
        assert!(!valid_header_name("bad header"));
        assert!(!valid_header_name("bad:header"));

        let headers = normalize_delivery_headers(&[
            " X-Delivery ".to_string(),
            "x-delivery".to_string(),
            "X-Request-Id".to_string(),
            "".to_string(),
        ])
        .unwrap();
        assert_eq!(headers, ["X-Delivery", "X-Request-Id"]);
        let mut normalized = vec!["X-Dup".to_string(), "x-dup".to_string(), " ".to_string()];
        for index in 0..14 {
            normalized.push(format!("X-Header-{index}"));
        }
        assert_eq!(
            normalize_delivery_headers(&normalized).unwrap().len(),
            15,
            "空项与重复项不应计入口径"
        );
        let mut overflow: Vec<String> = (0..=DELIVERY_HEADERS_MAX)
            .map(|index| format!("X-Header-{index}"))
            .collect();
        overflow.truncate(DELIVERY_HEADERS_MAX + 1);
        assert!(normalize_delivery_headers(&overflow).is_err());
    }

    #[test]
    fn json_pointer_resolves_nested_paths() {
        let payload = json!({"a": {"b": "x"}, "items": [{"id": 7}], "s": "a/b~c"});
        assert_eq!(
            payload.pointer(&json_pointer("$.a.b").unwrap()),
            Some(&Value::String("x".to_string()))
        );
        assert_eq!(json_pointer("$").as_deref(), Some(""));
        assert!(
            payload
                .pointer(&json_pointer("$.items.0").unwrap())
                .is_some()
        );
        assert_eq!(json_pointer("$.s").unwrap(), "/s", "普通字符串不需要转义");
        assert!(json_pointer("a.b").is_none());
        assert!(json_pointer("$.a..b").is_none());
        assert!(json_pointer("$x").is_none());
        // 数组下标不允许前导零，避免把 `01` 误解析成 1。
        assert!(json_pointer("$.items.01").is_none());
        assert!(json_pointer("$.items.10").is_some());
        // 缺失字段不报错，按空值处理。
        assert!(
            payload
                .pointer(&json_pointer("$.missing").unwrap())
                .is_none()
        );
    }

    #[test]
    fn message_rules_extract_configured_fields() {
        let rules = json!({"title": "$.title", "content": "$.content", "source": "$.source", "url": "$.url"});
        assert!(validate_message_rules(&rules).is_ok());
        assert!(validate_message_rules(&json!([])).is_err());
        assert!(validate_message_rules(&json!({"title": 1})).is_err());
        assert!(validate_message_rules(&json!({"title": "a.b"})).is_err());
        assert!(validate_message_rules(&json!({"title": ""})).is_err());
        assert!(validate_message_rules(&json!({"title": "   "})).is_err());

        let plugin = CustomPlugin::new(CustomPluginRow {
            id: 1,
            slug: "demo".to_string(),
            name: "示例".to_string(),
            description: String::new(),
            enabled: true,
            body_limit: None,
            delivery_headers: json!(["X-Delivery"]),
            message_rules: rules,
            created_by: 1,
            created_at: chrono::Utc::now().naive_utc(),
            updated_at: chrono::Utc::now().naive_utc(),
        });
        assert_eq!(plugin.meta().id, "custom-demo");
        assert!(!plugin.meta().token_in_path);
        assert!(plugin.meta().accepts_path_token);
        assert!(!plugin.meta().body_targets);
        assert!(plugin.meta().replay_guard);
        // 新地址不含凭据；token 通过请求头传递，避免进入访问日志。
        assert_eq!(
            plugin.webhook_url("https://push.example.com", "abc"),
            "https://push.example.com/webhook/custom-demo"
        );

        let message = plugin
            .parse(
                &json!({"title": "标题", "content": "正文", "source": "系统", "url": "https://example.com"}),
                "",
            )
            .unwrap();
        assert_eq!(message.title.as_deref(), Some("标题"));
        assert_eq!(message.body, "正文\n来源：系统\nhttps://example.com");
    }

    #[test]
    fn empty_rules_use_whole_payload() {
        let plugin = CustomPlugin::for_test("raw", "原始", Vec::new());
        assert!(plugin.meta().replay_guard);
        let payload = json!({"hello": "world"});
        let message = plugin.parse(&payload, "").unwrap();
        assert_eq!(message.body, payload.to_string());
        assert_eq!(message.source_msgtype, "custom");
        assert!(message.title.is_none());
        // 缺失字段留空，不报错。
        let empty = CustomPlugin::new(CustomPluginRow {
            id: 1,
            slug: "mapped".to_string(),
            name: "映射".to_string(),
            description: String::new(),
            enabled: true,
            body_limit: None,
            delivery_headers: json!([]),
            message_rules: json!({"title": "$.missing"}),
            created_by: 1,
            created_at: chrono::Utc::now().naive_utc(),
            updated_at: chrono::Utc::now().naive_utc(),
        })
        .parse(&payload, "")
        .unwrap();
        assert!(empty.title.is_none());
        assert!(empty.body.is_empty());
        // null 视为缺失，不渲染成字面量 "null"。
        assert_eq!(value_text(&Value::Null), "");
    }

    #[test]
    fn delivery_header_order_is_respected() {
        let headers = ["X-Second", "X-First"];
        let mut map = HeaderMap::new();
        map.insert(
            actix_web::http::header::HeaderName::from_static("x-first"),
            "one".parse().unwrap(),
        );
        map.insert(
            actix_web::http::header::HeaderName::from_static("x-second"),
            "  ".parse().unwrap(),
        );
        let names: Vec<String> = headers.iter().map(|name| name.to_string()).collect();
        assert_eq!(first_header_value(&map, &names), Some("one".to_string()));

        map.insert(
            actix_web::http::header::HeaderName::from_static("x-second"),
            "two".parse().unwrap(),
        );
        assert_eq!(
            first_header_value(&map, &names),
            Some("two".to_string()),
            "按配置顺序取第一个非空值"
        );
        assert!(first_header_value(&HeaderMap::new(), &names).is_none());
    }

    #[test]
    fn invalid_stored_headers_are_skipped() {
        let plugin = CustomPlugin::new(CustomPluginRow {
            id: 1,
            slug: "demo".to_string(),
            name: "示例".to_string(),
            description: String::new(),
            enabled: true,
            body_limit: Some(4096),
            delivery_headers: json!(["bad header", "X-Good", 42]),
            message_rules: json!({}),
            created_by: 1,
            created_at: chrono::Utc::now().naive_utc(),
            updated_at: chrono::Utc::now().naive_utc(),
        });
        assert!(plugin.meta().replay_guard);
        // 自定义插件不按请求体字段路由，避免第三方回调里的 openid 把消息发错目标。
        assert!(!plugin.meta().body_targets);
        let settings = crate::services::runtime_settings::RuntimeSettings::new(None);
        assert_eq!(plugin.body_limit(&settings), 4096);
    }

    fn signed_request(
        timestamp: &str,
        nonce: &str,
        raw: &[u8],
        signature: &str,
    ) -> actix_web::HttpRequest {
        actix_web::test::TestRequest::default()
            .method(actix_web::http::Method::POST)
            .uri("/webhook/custom-demo")
            .insert_header((TIMESTAMP_HEADER, timestamp))
            .insert_header((NONCE_HEADER, nonce))
            .insert_header((SIGNATURE_HEADER, signature))
            .insert_header(("X-Delivery-Id", "delivery-1"))
            .set_payload(raw.to_vec())
            .to_http_request()
    }

    fn inbound<'a>(
        req: &'a actix_web::HttpRequest,
        raw: &'a [u8],
        channel: &'a crate::db::models::Channel,
        settings: &'a crate::services::runtime_settings::RuntimeSettings,
        path_token: Option<&'a str>,
    ) -> Inbound<'a> {
        Inbound {
            req,
            raw,
            channel,
            path_token,
            settings,
            secret_key: None,
        }
    }

    fn custom_channel(extra: Option<Value>) -> crate::db::models::Channel {
        crate::db::models::Channel {
            id: 1,
            owner_user_id: 1,
            hook_type: "custom-demo".to_string(),
            push_source: String::new(),
            webhook_token_hash: String::new(),
            enabled: true,
            extra,
            mode: "single".to_string(),
            primary_provider: None,
            wechat_pending_ttl_seconds: 3600,
            created_at: chrono::Utc::now().naive_utc(),
        }
    }

    #[test]
    fn custom_webhook_requires_hmac_after_rotation() {
        let plugin = CustomPlugin::for_test("demo", "示例", vec!["X-Delivery-Id".to_string()]);
        let settings = crate::services::runtime_settings::RuntimeSettings::new(None);
        let raw = r#"{"title":"标题"}"#.as_bytes().to_vec();
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let nonce = "nonce-0123456789abcdef";
        let channel = custom_channel(Some(json!({"secret_cipher": "plain1:hmac-secret"})));

        let request = signed_request(&timestamp, nonce, &raw, "placeholder");
        let context = inbound(&request, &raw, &channel, &settings, None);
        let mut mac = Hmac::<Sha256>::new_from_slice(b"hmac-secret").unwrap();
        mac.update(&canonical_bytes(&plugin.delivery_headers, &context));
        let signature = format!("sha256={}", hex_lower(&mac.finalize().into_bytes()));
        let request = signed_request(&timestamp, nonce, &raw, &signature);
        let context = inbound(&request, &raw, &channel, &settings, None);
        assert!(plugin.verify(&context).is_ok());

        let tampered = r#"{"title":"篡改"}"#.as_bytes().to_vec();
        let request = signed_request(&timestamp, nonce, &tampered, &signature);
        let context = inbound(&request, &tampered, &channel, &settings, None);
        assert_eq!(plugin.verify(&context).unwrap_err().message, "签名不匹配");

        let expired =
            (chrono::Utc::now().timestamp() - SIGNATURE_CLOCK_SKEW_SECONDS - 1).to_string();
        let request = signed_request(&expired, nonce, &raw, &signature);
        let context = inbound(&request, &raw, &channel, &settings, None);
        assert_eq!(
            plugin.verify(&context).unwrap_err().message,
            "签名时间戳已过期"
        );

        for timestamp in [i64::MAX.to_string(), i64::MIN.to_string()] {
            let request = signed_request(&timestamp, nonce, &raw, &signature);
            let context = inbound(&request, &raw, &channel, &settings, None);
            assert_eq!(
                plugin.verify(&context).unwrap_err().message,
                "签名时间戳已过期"
            );
        }
    }

    #[test]
    fn legacy_secretless_channel_requires_rotation() {
        let plugin = CustomPlugin::for_test("demo", "示例", Vec::new());
        let settings = crate::services::runtime_settings::RuntimeSettings::new(None);
        let raw = Vec::new();
        let channel = custom_channel(None);

        let request = actix_web::test::TestRequest::default()
            .method(actix_web::http::Method::POST)
            .uri("/webhook/custom-demo/legacy-token")
            .to_http_request();
        let context = inbound(&request, &raw, &channel, &settings, Some("legacy-token"));
        assert_eq!(
            plugin.verify(&context).unwrap_err().message,
            "旧版通道请先轮换凭据以启用签名"
        );
        assert_eq!(plugin.delivery_id(&context, &json!({})), None);
        assert!(plugin.replay_guard(&context));

        let request = actix_web::test::TestRequest::default()
            .method(actix_web::http::Method::POST)
            .uri("/webhook/custom-demo")
            .to_http_request();
        let context = inbound(&request, &raw, &channel, &settings, None);
        assert_eq!(
            plugin.verify(&context).unwrap_err().message,
            "旧版通道请先轮换凭据以启用签名"
        );

        let prepared = plugin
            .rotate_channel(&channel, None)
            .expect("轮换旧通道应生成签名密钥");
        let secret = prepared.secret_plain.expect("轮换后应返回一次性明文密钥");
        let extra = prepared.extra.expect("轮换后应写入通道 extra");
        assert_eq!(extra["auth_mode"], json!("signature"));
        assert!(
            extra["secret_cipher"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        let rotated_channel = custom_channel(Some(extra));

        let timestamp = chrono::Utc::now().timestamp().to_string();
        let nonce = "nonce-0123456789abcdef";
        let request = signed_request(&timestamp, nonce, &raw, "placeholder");
        let context = inbound(&request, &raw, &rotated_channel, &settings, None);
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(&canonical_bytes(&plugin.delivery_headers, &context));
        let signature = format!("sha256={}", hex_lower(&mac.finalize().into_bytes()));
        let request = signed_request(&timestamp, nonce, &raw, &signature);
        let context = inbound(&request, &raw, &rotated_channel, &settings, None);
        assert!(plugin.verify(&context).is_ok());
    }

    #[test]
    fn signature_rejects_missing_headers_and_invalid_nonce_or_timestamp() {
        let plugin = CustomPlugin::for_test("demo", "示例", vec!["X-Delivery-Id".to_string()]);
        let settings = crate::services::runtime_settings::RuntimeSettings::new(None);
        let channel = custom_channel(Some(json!({"secret_cipher": "plain1:hmac-secret"})));
        let raw = r#"{"title":"标题"}"#.as_bytes().to_vec();
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let nonce = "nonce-0123456789abcdef";

        let base = || {
            actix_web::test::TestRequest::default()
                .method(actix_web::http::Method::POST)
                .uri("/webhook/custom-demo")
                .insert_header(("X-Delivery-Id", "delivery-1"))
                .set_payload(raw.clone())
        };
        let check = |request: actix_web::HttpRequest| {
            let context = inbound(&request, &raw, &channel, &settings, None);
            plugin.verify(&context).expect_err("缺少签名头必须拒绝")
        };

        let missing_timestamp = base()
            .insert_header((NONCE_HEADER, nonce))
            .insert_header((SIGNATURE_HEADER, "sha256=placeholder"))
            .to_http_request();
        assert_eq!(
            check(missing_timestamp).message,
            "缺少 X-QBot-Timestamp 签名头"
        );

        let missing_nonce = base()
            .insert_header((TIMESTAMP_HEADER, timestamp.as_str()))
            .insert_header((SIGNATURE_HEADER, "sha256=placeholder"))
            .to_http_request();
        assert_eq!(check(missing_nonce).message, "缺少 X-QBot-Nonce 签名头");

        let missing_signature = base()
            .insert_header((TIMESTAMP_HEADER, timestamp.as_str()))
            .insert_header((NONCE_HEADER, nonce))
            .to_http_request();
        assert_eq!(
            check(missing_signature).message,
            "缺少 X-QBot-Signature 签名头"
        );

        for bad_nonce in ["short", "bad nonce 0123456789", &"a".repeat(129)] {
            let request = base()
                .insert_header((TIMESTAMP_HEADER, timestamp.as_str()))
                .insert_header((NONCE_HEADER, bad_nonce))
                .insert_header((SIGNATURE_HEADER, "sha256=placeholder"))
                .to_http_request();
            assert_eq!(check(request).message, "nonce 格式非法");
        }

        let bad_timestamp = base()
            .insert_header((TIMESTAMP_HEADER, "not-a-timestamp"))
            .insert_header((NONCE_HEADER, nonce))
            .insert_header((SIGNATURE_HEADER, "sha256=placeholder"))
            .to_http_request();
        assert_eq!(check(bad_timestamp).message, "签名时间戳格式非法");
    }

    #[test]
    fn message_rules_size_boundary_and_empty_object() {
        assert!(validate_message_rules(&json!({})).is_ok());
        let mut segments = 0usize;
        loop {
            let candidate = json!({"title": format!("${}", ".a".repeat(segments + 1))});
            if serde_json::to_vec(&candidate).unwrap().len() > MESSAGE_RULES_MAX_BYTES {
                break;
            }
            segments += 1;
        }
        let ok = json!({"title": format!("${}", ".a".repeat(segments))});
        assert!(serde_json::to_vec(&ok).unwrap().len() <= MESSAGE_RULES_MAX_BYTES);
        assert!(validate_message_rules(&ok).is_ok());
        let too_big = json!({"title": format!("${}", ".a".repeat(segments + 1))});
        assert_eq!(
            validate_message_rules(&too_big).unwrap_err(),
            "字段映射不能超过 8 KiB"
        );
    }

    #[test]
    fn header_name_boundaries_and_body_limit_storage_fallback() {
        assert!(valid_header_name(&format!("X-{}", "A".repeat(126))));
        assert!(!valid_header_name(&format!("X-{}", "A".repeat(127))));
        assert!(!valid_header_name("bad header"));
        assert!(!valid_header_name("bad:header"));

        let mut headers: Vec<String> = (0..DELIVERY_HEADERS_MAX)
            .map(|index| format!("X-H{index}"))
            .collect();
        headers.push("x-h0".to_string());
        headers.push(" ".to_string());
        assert_eq!(
            normalize_delivery_headers(&headers).unwrap().len(),
            DELIVERY_HEADERS_MAX
        );

        let settings = crate::services::runtime_settings::RuntimeSettings::new(None);
        let row = |body_limit: Option<i32>| CustomPluginRow {
            id: 1,
            slug: "demo".to_string(),
            name: "示例".to_string(),
            description: String::new(),
            enabled: true,
            body_limit,
            delivery_headers: json!([]),
            message_rules: json!({}),
            created_by: 1,
            created_at: chrono::Utc::now().naive_utc(),
            updated_at: chrono::Utc::now().naive_utc(),
        };
        assert_eq!(
            CustomPlugin::new(row(Some(500))).body_limit(&settings),
            settings.max_body_bytes(),
            "库中越界 body_limit 回退全局上限"
        );
        assert_eq!(
            CustomPlugin::new(row(Some(1024))).body_limit(&settings),
            1024
        );
        assert_eq!(
            CustomPlugin::new(row(Some(10_485_760))).body_limit(&settings),
            10_485_760
        );
        assert_eq!(
            CustomPlugin::new(row(None)).body_limit(&settings),
            settings.max_body_bytes()
        );
    }

    #[test]
    fn token_only_mode_skips_hmac_and_replays_only_with_delivery_id() {
        let plugin = CustomPlugin::for_test("demo", "示例", vec!["X-Delivery-Id".to_string()]);
        let settings = crate::services::runtime_settings::RuntimeSettings::new(None);
        let channel = custom_channel(Some(json!({"auth_mode": "token"})));
        let request = actix_web::test::TestRequest::default()
            .method(actix_web::http::Method::POST)
            .uri("/webhook/custom-demo")
            .to_http_request();
        let context = inbound(&request, &[], &channel, &settings, None);
        assert!(plugin.verify(&context).is_ok());
        assert!(
            !plugin.replay_guard(&context),
            "缺少投递 ID 时不应要求防重放"
        );
        assert_eq!(plugin.delivery_id(&context, &json!({})), None);

        let request = actix_web::test::TestRequest::default()
            .method(actix_web::http::Method::POST)
            .uri("/webhook/custom-demo")
            .insert_header(("X-Delivery-Id", "delivery-1"))
            .to_http_request();
        let context = inbound(&request, &[], &channel, &settings, None);
        assert!(plugin.replay_guard(&context));
        assert_eq!(
            plugin.delivery_id(&context, &json!({})),
            Some("delivery-1".to_string())
        );

        let request = actix_web::test::TestRequest::default()
            .method(actix_web::http::Method::POST)
            .uri("/webhook/custom-demo")
            .insert_header((NONCE_HEADER, "nonce-0123456789abcdef"))
            .to_http_request();
        let context = inbound(&request, &[], &channel, &settings, None);
        assert!(plugin.replay_guard(&context));

        // 签名模式始终要求防重放，即使未带任何投递头。
        let signature_channel =
            custom_channel(Some(json!({"secret_cipher": "plain1:hmac-secret"})));
        let request = actix_web::test::TestRequest::default()
            .method(actix_web::http::Method::POST)
            .uri("/webhook/custom-demo")
            .to_http_request();
        let context = inbound(&request, &[], &signature_channel, &settings, None);
        assert!(plugin.replay_guard(&context));

        let prepared = plugin.rotate_channel(&channel, None).unwrap();
        assert!(prepared.secret_plain.is_none());
        assert_eq!(prepared.extra.unwrap()["auth_mode"], json!("token"));
    }

    #[test]
    fn nonce_is_delivery_fallback_for_replay_guard() {
        let plugin = CustomPlugin::for_test("demo", "示例", Vec::new());
        let settings = crate::services::runtime_settings::RuntimeSettings::new(None);
        let nonce = "nonce-0123456789abcdef";
        let request = actix_web::test::TestRequest::default()
            .insert_header((NONCE_HEADER, nonce))
            .to_http_request();
        let channel = custom_channel(Some(json!({"auth_mode": "token"})));
        let context = inbound(&request, &[], &channel, &settings, None);
        assert_eq!(
            plugin.delivery_id(&context, &json!({})),
            Some(nonce.to_string())
        );
        assert!(plugin.replay_guard(&context));

        let legacy = custom_channel(None);
        let context = inbound(&request, &[], &legacy, &settings, None);
        assert_eq!(
            plugin.delivery_id(&context, &json!({})),
            Some(nonce.to_string())
        );
        assert!(plugin.replay_guard(&context));
    }
}
