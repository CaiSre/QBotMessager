//! 钉钉入站插件。

use std::borrow::Cow;

use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use serde_json::Value;

use super::{
    HookPlugin, Inbound, PluginMeta, QueueFullPolicy, simple_response, standard_delivery_id,
};
use crate::adapters::{Adapter, AdapterError, DingTalkAdapter, UnifiedMessage};

static META: PluginMeta = PluginMeta {
    id: Cow::Borrowed("dingtalk"),
    name: Cow::Borrowed("钉钉"),
    description: Cow::Borrowed("接收钉钉自定义机器人消息，并按通道配置投递到 QQ 或微信。"),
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

/// 钉钉入站插件。
pub struct DingTalkPlugin;

impl HookPlugin for DingTalkPlugin {
    fn meta(&self) -> &PluginMeta {
        &META
    }

    fn parse(&self, payload: &Value, event: &str) -> Result<UnifiedMessage, AdapterError> {
        DingTalkAdapter::new().parse(payload, event)
    }

    fn delivery_id(&self, _ctx: &Inbound<'_>, payload: &Value) -> Option<String> {
        standard_delivery_id(payload)
    }

    fn respond(&self, status: StatusCode, errcode: u16, errmsg: &str) -> HttpResponse {
        simple_response(status, errcode, errmsg)
    }
}
