//! 飞书入站插件。

use std::borrow::Cow;

use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use serde_json::{Value, json};

use super::{HookPlugin, Inbound, PluginMeta, QueueFullPolicy};
use crate::adapters::{Adapter, AdapterError, FeishuAdapter, UnifiedMessage};

static META: PluginMeta = PluginMeta {
    id: Cow::Borrowed("feishu"),
    name: Cow::Borrowed("飞书"),
    description: Cow::Borrowed("接收飞书自定义机器人消息，并按通道配置投递到 QQ 或微信。"),
    version: Cow::Borrowed(env!("CARGO_PKG_VERSION")),
    token_in_path: false,
    accepts_path_token: false,
    body_targets: true,
    replay_guard: false,
    queue_full: QueueFullPolicy::Reject503,
    default_enabled: true,
    channel_fields: Cow::Borrowed(&[]),
    path_hint: None,
};

/// 飞书入站插件。
pub struct FeishuPlugin;

impl HookPlugin for FeishuPlugin {
    fn meta(&self) -> &PluginMeta {
        &META
    }

    fn parse(&self, payload: &Value, event: &str) -> Result<UnifiedMessage, AdapterError> {
        FeishuAdapter::new().parse(payload, event)
    }

    fn delivery_id(&self, _ctx: &Inbound<'_>, payload: &Value) -> Option<String> {
        payload
            .get("header")
            .and_then(|header| header.get("event_id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    }

    fn respond(&self, status: StatusCode, errcode: u16, errmsg: &str) -> HttpResponse {
        let body = if errcode == 0 {
            json!({"code": 0, "msg": "success", "data": {}})
        } else {
            json!({"code": errcode, "msg": errmsg, "data": {"error": errmsg}})
        };
        HttpResponse::build(status).json(body)
    }
}
