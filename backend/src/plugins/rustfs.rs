//! RustFS 入站插件：Authorization 凭据、内容哈希去重与桶事件推送。
//!
//! RustFS 的桶通知没有签名能力，只会在请求里带上配置好的 Authorization 头；
//! 凭据复用 Webhook 主流程的 token 提取（路径、`X-Webhook-Token`、`Authorization:
//! Bearer` 与受全局开关控制的查询参数），本插件不做签名校验。事件类型与对象筛选
//! 全部在 RustFS 侧配置，插件侧不再二次过滤。
//!
//! RustFS 也不发送投递 ID，去重改用原始请求体哈希：存储转发重投的字节一致，
//! 哈希因此稳定。

use std::borrow::Cow;

use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{HookPlugin, Inbound, PluginMeta, QueueFullPolicy};
use crate::adapters::{Adapter, AdapterError, RustFSAdapter, UnifiedMessage};
use crate::crypto::hex_lower;

static META: PluginMeta = PluginMeta {
    id: Cow::Borrowed("rustfs"),
    name: Cow::Borrowed("RustFS"),
    description: Cow::Borrowed(
        "接收 RustFS 桶事件通知，转换为 Markdown 并按通道配置投递到 QQ 或微信。",
    ),
    version: Cow::Borrowed(env!("CARGO_PKG_VERSION")),
    token_in_path: false,
    // 复用主流程全部凭据来源，兼容把 token 放在旧路径中的地址。
    accepts_path_token: true,
    body_targets: false,
    replay_guard: true,
    queue_full: QueueFullPolicy::Reject503,
    default_enabled: true,
    channel_fields: Cow::Borrowed(&[]),
    path_hint: None,
};

/// RustFS 入站插件。
pub struct RustFSPlugin;

impl HookPlugin for RustFSPlugin {
    fn meta(&self) -> &PluginMeta {
        &META
    }

    fn parse(&self, payload: &Value, event: &str) -> Result<UnifiedMessage, AdapterError> {
        RustFSAdapter.parse(payload, event)
    }

    fn delivery_id(&self, ctx: &Inbound<'_>, _payload: &Value) -> Option<String> {
        Some(content_delivery_id(ctx.raw))
    }

    fn respond(&self, status: StatusCode, errcode: u16, errmsg: &str) -> HttpResponse {
        let body = if errcode == 0 {
            json!({"ok": true})
        } else {
            json!({"ok": false, "error": errmsg})
        };
        HttpResponse::build(status).json(body)
    }
}

/// 原始请求体的内容哈希，取 SHA-256 十六进制前 32 位。
fn content_delivery_id(raw: &[u8]) -> String {
    let hex = hex_lower(&Sha256::digest(raw));
    hex[..32].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::registry;

    #[test]
    fn content_delivery_id_is_stable_and_short() {
        let id = content_delivery_id(b"{\"Records\":[]}");
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(id, content_delivery_id(b"{\"Records\":[]}"));
        assert_ne!(id, content_delivery_id(b"{\"Records\":[1]}"));
    }

    #[test]
    fn meta_declares_header_token_and_reject_policy() {
        let plugin = registry().get("rustfs").expect("内置插件可查");
        let meta = plugin.meta();
        assert_eq!(meta.name, "RustFS");
        assert!(!meta.token_in_path);
        assert!(meta.replay_guard);
        assert_eq!(meta.queue_full, QueueFullPolicy::Reject503);
        assert!(meta.channel_fields.is_empty());
        assert!(!plugin.meta().body_targets);
        assert!(plugin.meta().accepts_path_token);
    }
}
