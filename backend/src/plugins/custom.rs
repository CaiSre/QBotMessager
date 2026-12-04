//! 用户自定义入站插件：按管理台配置的请求头与字段映射接收 JSON 请求。
//!
//! 自定义插件与内置插件共用同一条 Webhook 主流程，ID 固定为 `custom-{slug}`：
//! 凭据位于路径第二段，投递 ID 按配置的请求头顺序取第一个非空值。首版不做签名
//! 校验，也不支持非 JSON 请求体。

use std::borrow::Cow;

use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use actix_web::http::header::HeaderMap;
use serde_json::{Map, Value, json};

use super::{HookPlugin, Inbound, PluginMeta, QueueFullPolicy};
use crate::adapters::base::value_text;
use crate::adapters::{AdapterError, FMT_TEXT, UnifiedMessage};
use crate::db::models::CustomPluginRow;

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
        let path_hint = format!("请使用 /webhook/{ID_PREFIX}{}/{{token}}", row.slug);
        let meta = PluginMeta {
            id: Cow::Owned(format!("{ID_PREFIX}{}", row.slug)),
            name: Cow::Owned(row.name),
            description: Cow::Owned(row.description),
            version: Cow::Borrowed(env!("CARGO_PKG_VERSION")),
            token_in_path: true,
            // 配置了投递请求头才启用进程内防重放。
            replay_guard: !delivery_headers.is_empty(),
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
        let Some(rules) = self.message_rules.as_object() else {
            return Ok(UnifiedMessage::text(payload.to_string()));
        };
        if rules.is_empty() {
            return Ok(UnifiedMessage::text(payload.to_string()));
        }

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
    }

    /// 第三方回调里的 openid 不代表 QQ 目标，一律使用机器人默认目标。
    fn body_targets(&self) -> bool {
        false
    }

    /// 自定义插件凭据位于路径第二段，必须覆盖默认实现（默认实现不含 token）。
    fn webhook_url(&self, base: &str, token: &str) -> String {
        format!("{base}/webhook/{}/{token}", self.meta.id)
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
    if headers.len() > DELIVERY_HEADERS_MAX {
        return Err(format!("识别请求头最多 {DELIVERY_HEADERS_MAX} 个"));
    }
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
        if !path.trim().is_empty() && json_pointer(path.trim()).is_none() {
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
        assert!(plugin.meta().token_in_path);
        assert!(plugin.meta().replay_guard);
        // 路径凭据插件必须把 token 拼进地址，不能用 trait 默认实现。
        assert_eq!(
            plugin.webhook_url("https://push.example.com", "abc"),
            "https://push.example.com/webhook/custom-demo/abc"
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
        assert!(!plugin.meta().replay_guard);
        let payload = json!({"hello": "world"});
        let message = plugin.parse(&payload, "").unwrap();
        assert_eq!(message.body, payload.to_string());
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
        assert!(!plugin.body_targets());
        let settings = crate::services::runtime_settings::RuntimeSettings::new(None);
        assert_eq!(plugin.body_limit(&settings), 4096);
    }
}
