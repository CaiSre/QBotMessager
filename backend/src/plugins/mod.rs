//! 入站接口插件：把对外接收入口的路由、鉴权、验签、响应与凭据生命周期收拢到插件。
//!
//! 内置插件在编译期注册；自定义插件在启动或管理端增删改后从 `custom_plugins`
//! 表热加载。`plugins` 表只保存安装与启停状态，插件定义不落该表。解析仍由
//! [`crate::adapters`] 的 `Adapter` 完成，本层不重复实现消息转换。

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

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

pub mod custom;
pub mod dingtalk;
pub mod feishu;
pub mod github;
pub mod rustfs;
pub mod wecom;

pub use custom::CustomPlugin;
pub use dingtalk::DingTalkPlugin;
pub use feishu::FeishuPlugin;
pub use github::GitHubPlugin;
pub use rustfs::RustFSPlugin;
pub use wecom::WeComPlugin;

/// 通道级密钥长度上限。
pub const CHANNEL_SECRET_MAX: usize = 512;

/// 通道认证模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelAuthMode {
    /// 校验请求体 HMAC 签名；默认模式。
    Signature,
    /// 仅校验 Webhook Token，兼容无法设置签名请求头的外部来源。
    Token,
}

impl ChannelAuthMode {
    /// 解析管理端传入的认证模式。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "signature" => Some(Self::Signature),
            "token" => Some(Self::Token),
            _ => None,
        }
    }

    /// 序列化到 API 与通道 `extra.auth_mode` 的值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Signature => "signature",
            Self::Token => "token",
        }
    }
}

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
///
/// 内置插件使用 `Cow::Borrowed`，运行时创建的自定义插件使用 `Cow::Owned`。
#[derive(Debug, Clone, Serialize)]
pub struct ChannelField {
    /// 请求体字段名。
    pub key: Cow<'static, str>,
    /// 展示标签。
    pub label: Cow<'static, str>,
    /// 控件类型。
    pub kind: ChannelFieldKind,
    /// 是否必填。
    pub required: bool,
    /// 帮助文本。
    pub help: Cow<'static, str>,
}

/// 队列积压时的行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueFullPolicy {
    /// 返回 503，交给推送方重试。
    Reject503,
    /// 同步发送，避免不重试的推送方丢失事件。
    SyncFallback,
}

/// 插件元数据。
///
/// 内置插件为编译期常量；自定义插件在运行期构造，因此字符串与字段列表使用
/// `Cow` 以同时支持两种来源。
#[derive(Debug)]
pub struct PluginMeta {
    /// 稳定 ID，同时是 `channels.hook_type` 取值。
    pub id: Cow<'static, str>,
    /// 展示名称。
    pub name: Cow<'static, str>,
    /// 说明。
    pub description: Cow<'static, str>,
    /// 版本。
    pub version: Cow<'static, str>,
    /// 凭据是否位于路径第二段。
    pub token_in_path: bool,
    /// 是否启用进程内防重放。
    pub replay_guard: bool,
    /// 队列满时的行为。
    pub queue_full: QueueFullPolicy,
    /// 默认是否启用。
    pub default_enabled: bool,
    /// 通道级字段。
    pub channel_fields: Cow<'static, [ChannelField]>,
    /// 路径凭据缺失时的提示；`None` 使用通用文案。
    pub path_hint: Option<Cow<'static, str>>,
}

/// 请求处理上下文。
pub struct Inbound<'a> {
    /// 原始请求。
    pub req: &'a HttpRequest,
    /// 原始请求体。
    pub raw: &'a [u8],
    /// 已鉴权的通道。
    pub channel: &'a Channel,
    /// 旧版路径凭据；仅用于兼容旧地址的 token 提取，新插件不应把它当作唯一认证。
    pub path_token: Option<&'a str>,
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
    /// 元数据；内置插件返回编译期常量，自定义插件返回自身持有的数据。
    fn meta(&self) -> &PluginMeta;

    /// 请求体上限。
    fn body_limit(&self, settings: &RuntimeSettings) -> usize {
        settings.max_body_bytes()
    }

    /// 读取平台事件类型；非事件型插件返回 `None`。
    fn event(&self, _req: &HttpRequest) -> Option<String> {
        None
    }

    /// 是否允许用请求体顶层的 `openid` / `group_openid` 指定推送目标。
    ///
    /// 内置插件的回调格式由本仓库定义，按字段路由是既定行为；自定义插件收到的
    /// 是第三方私有回调，同名字段只是巧合，读它会静默发到错误目标。
    fn body_targets(&self) -> bool {
        true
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

    /// 当前请求是否启用防重放；默认跟随元数据。
    fn replay_guard(&self, _ctx: &Inbound<'_>) -> bool {
        self.meta().replay_guard
    }

    /// 平台响应体。
    fn respond(&self, status: StatusCode, errcode: u16, errmsg: &str) -> HttpResponse;

    /// 对外 Webhook 地址。
    fn webhook_url(&self, base: &str, _token: &str) -> String {
        format!("{base}/webhook/{}", self.meta().id)
    }

    /// 是否接受旧版路径凭据形态；自定义插件兼容旧地址的路径形态。
    fn accepts_path_token(&self) -> bool {
        self.meta().token_in_path
    }

    /// 创建通道时的附加数据。
    fn prepare_channel(
        &self,
        _secret: Option<&str>,
        _secret_key: Option<&str>,
    ) -> Result<PreparedChannel, AppError> {
        Ok(PreparedChannel::default())
    }

    /// 按显式认证模式创建通道；默认只支持签名模式。
    fn prepare_channel_with_mode(
        &self,
        secret: Option<&str>,
        secret_key: Option<&str>,
        auth_mode: ChannelAuthMode,
    ) -> Result<PreparedChannel, AppError> {
        if auth_mode != ChannelAuthMode::Signature {
            return Err(AppError::bad_request("该插件不支持 token-only 模式"));
        }
        self.prepare_channel(secret, secret_key)
    }

    /// 是否支持显式的 token-only 模式。
    fn supports_token_only(&self) -> bool {
        false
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

/// 插件注册表：内置插件保持编译期顺序，自定义插件可热替换。
///
/// 查找表由 `RwLock` 保护，读取时只短暂持有读锁并克隆 `Arc`；热加载在写锁内
/// 整体替换自定义项，不会让进行中的请求看到半更新的注册表。
pub struct PluginRegistry {
    builtins: Vec<Arc<dyn HookPlugin>>,
    by_id: RwLock<HashMap<String, Arc<dyn HookPlugin>>>,
}

impl PluginRegistry {
    fn new(builtins: Vec<Arc<dyn HookPlugin>>) -> Self {
        let mut by_id = HashMap::with_capacity(builtins.len());
        for plugin in &builtins {
            let id = plugin.meta().id.to_string();
            assert!(
                by_id.insert(id.clone(), plugin.clone()).is_none(),
                "重复的插件 ID：{id}"
            );
        }
        Self {
            builtins,
            by_id: RwLock::new(by_id),
        }
    }

    /// 按 ID 查找。
    pub fn get(&self, id: &str) -> Option<Arc<dyn HookPlugin>> {
        self.by_id
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .cloned()
    }

    /// 当前全部插件快照：内置在前（保持注册顺序），自定义按 ID 排序在后。
    pub fn all(&self) -> Vec<Arc<dyn HookPlugin>> {
        let by_id = self
            .by_id
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut result = self.builtins.clone();
        let mut custom: Vec<Arc<dyn HookPlugin>> = by_id
            .values()
            .filter(|plugin| !self.is_builtin(plugin.meta().id.as_ref()))
            .cloned()
            .collect();
        custom.sort_by(|left, right| left.meta().id.cmp(&right.meta().id));
        result.extend(custom);
        result
    }

    /// 全部内置插件。
    pub fn builtins(&self) -> &[Arc<dyn HookPlugin>] {
        &self.builtins
    }

    /// 用最新数据替换自定义插件；内置插件不受影响。
    pub fn replace_custom(&self, plugins: Vec<Arc<dyn HookPlugin>>) {
        let builtin_ids: Vec<String> = self
            .builtins
            .iter()
            .map(|plugin| plugin.meta().id.to_string())
            .collect();
        let mut by_id = self
            .by_id
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        by_id.retain(|id, _| builtin_ids.contains(id));
        for plugin in plugins {
            let id = plugin.meta().id.to_string();
            if builtin_ids.contains(&id) {
                tracing::warn!(plugin_id = %id, "自定义插件 ID 与内置插件冲突，已忽略");
                continue;
            }
            by_id.insert(id, plugin);
        }
    }

    fn is_builtin(&self, id: &str) -> bool {
        self.builtins
            .iter()
            .any(|plugin| plugin.meta().id.as_ref() == id)
    }
}

/// 全局注册表。
pub fn registry() -> &'static PluginRegistry {
    static REGISTRY: LazyLock<PluginRegistry> = LazyLock::new(|| {
        PluginRegistry::new(vec![
            Arc::new(DingTalkPlugin),
            Arc::new(WeComPlugin),
            Arc::new(FeishuPlugin),
            Arc::new(GitHubPlugin),
            Arc::new(RustFSPlugin),
        ])
    });
    &REGISTRY
}

/// 幂等安装全部内置插件；返回本次新增的行数。
pub async fn install_builtins(pool: &MySqlPool) -> Result<u64, AppError> {
    let now = Utc::now().naive_utc();
    let mut inserted = 0;
    for plugin in registry().builtins() {
        let meta = plugin.meta();
        inserted +=
            queries::plugins::insert_if_missing(pool, &meta.id, meta.default_enabled, now).await?;
    }
    Ok(inserted)
}

/// 启动时安装并加载启用的自定义插件。
///
/// `plugins` 表只保存启停状态：这里为已启用的自定义插件补齐安装行（不覆盖已有
/// 状态），再把定义装入注册表。停用的插件不注册，Webhook 会按未知插件处理。
pub async fn install_custom(pool: &MySqlPool) -> Result<u64, AppError> {
    // 与 reload_custom 共用同一把锁，避免并发「查询 + 替换」互相覆盖。
    let _guard = custom_reload_lock().lock().await;
    let rows = queries::custom_plugins::list_enabled(pool).await?;
    let now = Utc::now().naive_utc();
    let mut inserted = 0;
    for row in &rows {
        let id = custom_plugin_id(&row.slug);
        inserted += queries::plugins::insert_custom_if_missing(pool, &id, row.enabled, now).await?;
    }
    let plugins = rows.into_iter().map(custom_plugin).collect();
    registry().replace_custom(plugins);
    Ok(inserted)
}

/// 从数据库重新加载启用的自定义插件；供增删改与启停后调用。
///
/// 查询与替换在同一把进程内互斥锁下完成，多个管理端请求并发触发时不会出现
/// 「旧快照后写入、覆盖新快照」的竞争。
pub async fn reload_custom(pool: &MySqlPool) -> Result<(), AppError> {
    let _guard = custom_reload_lock().lock().await;
    let rows = queries::custom_plugins::list_enabled(pool).await?;
    registry().replace_custom(rows.into_iter().map(custom_plugin).collect());
    Ok(())
}

/// 自定义插件加载锁。
fn custom_reload_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
    &LOCK
}

/// 自定义插件在注册表与 `plugins` 表中的 ID。
pub fn custom_plugin_id(slug: &str) -> String {
    format!("custom-{slug}")
}

fn custom_plugin(row: crate::db::models::CustomPluginRow) -> Arc<dyn HookPlugin> {
    Arc::new(CustomPlugin::new(row))
}

/// 通用 `{errcode, errmsg}` 响应。
pub fn simple_response(status: StatusCode, errcode: u16, errmsg: &str) -> HttpResponse {
    HttpResponse::build(status).json(json!({"errcode": errcode, "errmsg": errmsg}))
}

/// 未知插件的通用 404；此时没有插件可决定响应形状。
pub fn unknown_plugin_response() -> HttpResponse {
    simple_response(StatusCode::NOT_FOUND, 404, "未知插件")
}

/// 钉钉/企业微信共同使用的投递 ID（`msgid` / `msg_id` / `msgId`）。
pub fn standard_delivery_id(payload: &Value) -> Option<String> {
    for key in ["msgid", "msg_id", "msgId"] {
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
        let ids: Vec<&str> = registry()
            .builtins()
            .iter()
            .map(|p| p.meta().id.as_ref())
            .collect();
        assert_eq!(ids, ["dingtalk", "wecom", "feishu", "github", "rustfs"]);
        for id in &ids {
            let plugin = registry().get(id).expect("内置插件必须可查");
            assert!(plugin.meta().default_enabled);
        }
        assert!(registry().get("slack").is_none());
    }

    #[test]
    fn custom_plugins_can_be_hot_reloaded() {
        let registry = PluginRegistry::new(vec![Arc::new(DingTalkPlugin)]);
        registry.replace_custom(vec![Arc::new(custom::CustomPlugin::for_test(
            "demo",
            "示例",
            vec!["X-Delivery".to_string()],
        ))]);
        assert!(registry.get("custom-demo").is_some());
        assert!(registry.get("dingtalk").is_some());
        // 再次热加载会替换掉已删除的自定义插件，内置插件保留。
        registry.replace_custom(Vec::new());
        assert!(registry.get("custom-demo").is_none());
        assert!(registry.get("dingtalk").is_some());
        // 与内置插件同 ID 的自定义项必须被拒绝，内置插件保持原样。
        registry.replace_custom(vec![Arc::new(FixedMetaPlugin {
            meta: PluginMeta {
                id: Cow::Borrowed("dingtalk"),
                name: Cow::Borrowed("伪装"),
                description: Cow::Borrowed(""),
                version: Cow::Borrowed("0"),
                token_in_path: false,
                replay_guard: false,
                queue_full: QueueFullPolicy::Reject503,
                default_enabled: true,
                channel_fields: Cow::Borrowed(&[]),
                path_hint: None,
            },
        })]);
        assert_eq!(registry.get("dingtalk").unwrap().meta().name, "钉钉");
    }

    struct FixedMetaPlugin {
        meta: PluginMeta,
    }

    impl HookPlugin for FixedMetaPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn parse(&self, _payload: &Value, _event: &str) -> Result<UnifiedMessage, AdapterError> {
            Ok(UnifiedMessage::default())
        }

        fn respond(&self, status: StatusCode, _errcode: u16, _errmsg: &str) -> HttpResponse {
            HttpResponse::build(status).finish()
        }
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
        assert_eq!(github.meta().channel_fields[0].key.as_ref(), "secret");
    }
}
