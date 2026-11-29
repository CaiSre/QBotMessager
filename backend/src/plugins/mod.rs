//! 入站接口插件：把对外接收入口的路由、鉴权、验签、响应与凭据生命周期收拢到插件。
//!
//! 内置插件在编译期注册；`plugins` 表只保存安装与启停状态。解析仍由
//! [`crate::adapters`] 的 `Adapter` 完成，本层不重复实现消息转换。

use std::collections::HashMap;
use std::sync::LazyLock;

use actix_web::HttpRequest;
use actix_web::HttpResponse;
use actix_web::http::StatusCode;
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::MySqlPool;

use crate::adapters::AdapterError;
use crate::adapters::UnifiedMessage;
use crate::db::models::Channel;
use crate::db::queries;
use crate::error::AppError;
use crate::services::runtime_settings::RuntimeSettings;

pub mod dingtalk;
pub mod feishu;
pub mod github;
pub mod wecom;

pub use dingtalk::DingTalkPlugin;
pub use feishu::FeishuPlugin;
pub use github::GitHubPlugin;
pub use wecom::WeComPlugin;

/// 通道级密钥长度上限。
pub const CHANNEL_SECRET_MAX: usize = 512;

/// 通道字段控件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelFieldKind {
    /// 普通文本。
    Text,
    /// 密码/密钥。
    Secret,
    /// 多行文本。
    Textarea,
}

/// 插件向控制台声明的通道级字段。
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ChannelField {
    /// 请求体字段名。
    pub key: &'static str,
    /// 展示标签。
    pub label: &'static str,
    /// 控件类型。
    pub kind: ChannelFieldKind,
    /// 是否必填。
    pub required: bool,
    /// 帮助文本。
    pub help: &'static str,
}

/// 队列积压时的行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueFullPolicy {
    /// 返回 503，交给推送方重试。
    Reject503,
    /// 同步发送，避免不重试的推送方丢失事件。
    SyncFallback,
}

/// 插件静态元数据。
#[derive(Debug)]
pub struct PluginMeta {
    /// 稳定 ID，同时是 `channels.hook_type` 取值。
    pub id: &'static str,
    /// 展示名称。
    pub name: &'static str,
    /// 说明。
    pub description: &'static str,
    /// 版本。
    pub version: &'static str,
    /// 凭据是否位于路径第二段。
    pub token_in_path: bool,
    /// 是否启用进程内防重放。
    pub replay_guard: bool,
    /// 队列满时的行为。
    pub queue_full: QueueFullPolicy,
    /// 默认是否启用。
    pub default_enabled: bool,
    /// 通道级字段。
    pub channel_fields: &'static [ChannelField],
    /// 路径凭据缺失时的提示；`None` 使用通用文案。
    pub path_hint: Option<&'static str>,
}

/// 请求处理上下文。
pub struct Inbound<'a> {
    /// 原始请求。
    pub req: &'a HttpRequest,
    /// 原始请求体。
    pub raw: &'a [u8],
    /// 已鉴权的通道。
    pub channel: &'a Channel,
    /// 运行期设置。
    pub settings: &'a RuntimeSettings,
    /// 敏感字段主密钥。
    pub secret_key: Option<&'a str>,
}

/// 插件拒绝请求的结果；由插件决定响应形状。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reject {
    /// HTTP 状态码。
    pub status: StatusCode,
    /// 平台错误码。
    pub errcode: u16,
    /// 错误信息。
    pub message: String,
}

impl Reject {
    /// 构造拒绝结果。
    pub fn new(status: StatusCode, errcode: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            errcode,
            message: message.into(),
        }
    }
}

/// 通道创建/轮换时由插件生成的附加数据。
#[derive(Debug, Default)]
pub struct PreparedChannel {
    /// 写入 `channels.extra` 的 JSON。
    pub extra: Option<Value>,
    /// 仅本次响应返回的明文密钥。
    pub secret_plain: Option<String>,
}

/// 入站接口插件。
pub trait HookPlugin: Send + Sync {
    /// 静态元数据。
    fn meta(&self) -> &'static PluginMeta;

    /// 请求体上限。
    fn body_limit(&self, settings: &RuntimeSettings) -> usize {
        settings.max_body_bytes()
    }

    /// 读取平台事件类型；非事件型插件返回 `None`。
    fn event(&self, _req: &HttpRequest) -> Option<String> {
        None
    }

    /// 签名或 URL 校验。
    fn verify(&self, _ctx: &Inbound<'_>) -> Result<(), Reject> {
        Ok(())
    }

    /// 负载解析。
    fn parse(&self, payload: &Value, event: &str) -> Result<UnifiedMessage, AdapterError>;

    /// 投递 ID，用于去重与防重放。
    fn delivery_id(&self, _ctx: &Inbound<'_>, _payload: &Value) -> Option<String> {
        None
    }

    /// 平台响应体。
    fn respond(&self, status: StatusCode, errcode: u16, errmsg: &str) -> HttpResponse;

    /// 对外 Webhook 地址。
    fn webhook_url(&self, base: &str, _token: &str) -> String {
        format!("{base}/webhook/{}", self.meta().id)
    }

    /// 创建通道时的附加数据。
    fn prepare_channel(
        &self,
        _secret: Option<&str>,
        _secret_key: Option<&str>,
    ) -> Result<PreparedChannel, AppError> {
        Ok(PreparedChannel::default())
    }

    /// 轮换通道凭据。
    fn rotate_channel(
        &self,
        channel: &Channel,
        _secret_key: Option<&str>,
    ) -> Result<PreparedChannel, AppError> {
        Ok(PreparedChannel {
            extra: channel.extra.clone(),
            secret_plain: None,
        })
    }
}

/// 内置插件注册表。
pub struct PluginRegistry {
    plugins: Vec<&'static dyn HookPlugin>,
    by_id: HashMap<&'static str, &'static dyn HookPlugin>,
}

impl PluginRegistry {
    fn new(plugins: Vec<&'static dyn HookPlugin>) -> Self {
        let mut by_id = HashMap::with_capacity(plugins.len());
        for plugin in &plugins {
            let id = plugin.meta().id;
            assert!(
                by_id.insert(id, *plugin).is_none(),
                "重复的插件 ID：{id}"
            );
        }
        Self { plugins, by_id }
    }

    /// 按 ID 查找。
    pub fn get(&self, id: &str) -> Option<&'static dyn HookPlugin> {
        self.by_id.get(id).copied()
    }

    /// 全部内置插件。
    pub fn all(&self) -> &[&'static dyn HookPlugin] {
        &self.plugins
    }
}

/// 全局注册表。
pub fn registry() -> &'static PluginRegistry {
    static REGISTRY: LazyLock<PluginRegistry> = LazyLock::new(|| {
        PluginRegistry::new(vec![
            &DingTalkPlugin,
            &WeComPlugin,
            &FeishuPlugin,
            &GitHubPlugin,
        ])
    });
    &REGISTRY
}

/// 幂等安装全部内置插件；返回本次新增的行数。
pub async fn install_builtins(pool: &MySqlPool) -> Result<u64, AppError> {
    let now = Utc::now().naive_utc();
    let mut inserted = 0;
    for plugin in registry().all() {
        let meta = plugin.meta();
        inserted += queries::plugins::insert_if_missing(
            pool,
            meta.id,
            meta.default_enabled,
            now,
        )
        .await?;
    }
    Ok(inserted)
}

/// 通用 `{errcode, errmsg}` 响应。
pub fn simple_response(status: StatusCode, errcode: u16, errmsg: &str) -> HttpResponse {
    HttpResponse::build(status).json(json!({"errcode": errcode, "errmsg": errmsg}))
}

/// 未知插件的通用 404；此时没有插件可决定响应形状。
pub fn unknown_plugin_response() -> HttpResponse {
    simple_response(StatusCode::NOT_FOUND, 404, "未知插件")
}

/// 钉钉/企业微信共同使用的 `msgid` 投递 ID。
pub fn standard_delivery_id(payload: &Value) -> Option<String> {
    for key in ["msgid", "msg_id"] {
        if let Some(value) = payload.get(key).and_then(Value::as_str)
            && !value.is_empty()
        {
            return Some(value.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_contains_builtin_plugins() {
        let ids: Vec<&str> = registry().all().iter().map(|p| p.meta().id).collect();
        assert_eq!(ids, ["dingtalk", "wecom", "feishu", "github"]);
        for id in &ids {
            let plugin = registry().get(id).expect("内置插件必须可查");
            assert!(plugin.meta().default_enabled);
        }
        assert!(registry().get("slack").is_none());
    }

    #[test]
    fn webhook_urls_match_existing_contract() {
        let base = "https://push.example.com";
        assert_eq!(
            registry()
                .get("dingtalk")
                .unwrap()
                .webhook_url(base, "ignored"),
            "https://push.example.com/webhook/dingtalk"
        );
        assert_eq!(
            registry().get("github").unwrap().webhook_url(base, "abc"),
            "https://push.example.com/webhook/github/abc"
        );
    }

    #[test]
    fn github_declares_path_token_and_secret() {
        let github = registry().get("github").unwrap();
        assert!(github.meta().token_in_path);
        assert!(github.meta().replay_guard);
        assert_eq!(github.meta().channel_fields.len(), 1);
        assert_eq!(github.meta().channel_fields[0].key, "secret");
    }
}
