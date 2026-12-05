//! 钩子适配器：负载 → 统一消息模型。
//!
//! 各钩子类型（钉钉 / 企业微信 / 飞书 / GitHub / RustFS）的适配器实现本模块的
//! [`Adapter`] trait。统一消息结构复用 `renderer` 中的定义，避免两份模型漂移。

pub use crate::renderer::{Attachment, FMT_MARKDOWN, FMT_TEXT, UnifiedMessage};

use serde_json::{Map, Value};

/// 负载非法或消息类型不受支持。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PayloadError(pub String);

impl PayloadError {
    /// 构造错误。
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// 事件合法但不在订阅范围内；调用方应按成功确认并跳过推送。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct IgnoredEvent(pub String);

impl IgnoredEvent {
    /// 构造忽略事件。
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// 适配器错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdapterError {
    /// 负载非法或不支持。
    #[error(transparent)]
    Payload(#[from] PayloadError),
    /// 合法但无需推送的事件。
    #[error(transparent)]
    Ignored(#[from] IgnoredEvent),
}

impl AdapterError {
    /// 构造负载错误。
    pub fn payload(message: impl Into<String>) -> Self {
        Self::Payload(PayloadError::new(message))
    }

    /// 构造忽略事件。
    pub fn ignored(message: impl Into<String>) -> Self {
        Self::Ignored(IgnoredEvent::new(message))
    }

    /// 是否为应静默确认的忽略事件。
    pub fn is_ignored(&self) -> bool {
        matches!(self, Self::Ignored(_))
    }
}

/// 钩子适配器。
///
/// `parse` 读取钩子原始 webhook JSON，返回统一消息；`event` 为钩子事件类型
/// （GitHub 用 `X-GitHub-Event`，其余钩子类型传空串）。
pub trait Adapter: Send + Sync {
    /// 解析原始负载。
    fn parse(&self, payload: &Value, event: &str) -> Result<UnifiedMessage, AdapterError>;
}

/// 把 JSON 值渲染为展示用文本：字符串原样、null 为空串、其余按 JSON 字面量。
///
/// 布尔在提及列表 / 标题编号里极少出现，渲染成 `true` / `false` 是合理降级；
/// null 视为字段缺失，避免把字面量 `null` 推送到 QQ。
pub fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// JSON 值是否非空（字符串看长度，数组和对象看元素数）。
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// 把可选值当作 JSON 对象取出，非对象返回 `None`。
pub(crate) fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// 取字符串字段原文（不去空白），缺失或非字符串为空串。
pub(crate) fn raw_str<'a>(map: &'a Map<String, Value>, key: &str) -> &'a str {
    map.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// 取字符串字段并去除首尾空白。
pub(crate) fn stripped(map: &Map<String, Value>, key: &str) -> String {
    raw_str(map, key).trim().to_string()
}

/// 从对象中取同名的子对象，缺失或非对象返回 `None`。
pub(crate) fn object_field<'a>(
    map: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a Map<String, Value>> {
    map.get(key).and_then(Value::as_object)
}

/// 从可选对象中取字符串字段并去除首尾空白，缺失或非字符串按空串处理。
pub(crate) fn stripped_field(map: Option<&Map<String, Value>>, key: &str) -> String {
    map.map(|map| stripped(map, key)).unwrap_or_default()
}

/// 按顺序返回第一个「非空」（见 [`truthy`]）的字符串字段。
pub(crate) fn first_truthy_str<'a>(
    map: Option<&'a Map<String, Value>>,
    keys: &[&str],
) -> Option<&'a str> {
    let map = map?;
    keys.iter()
        .filter_map(|key| map.get(*key))
        .find(|value| truthy(value))
        .and_then(Value::as_str)
}

/// 空串转 `None`，否则原样返回。
pub(crate) fn non_empty(text: String) -> Option<String> {
    if text.is_empty() { None } else { Some(text) }
}

/// 按顺序返回第一个「非空」（见 [`truthy`]）的字段值。
pub(crate) fn first_truthy<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| map.get(*key))
        .find(|value| truthy(value))
}
