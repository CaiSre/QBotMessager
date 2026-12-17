//! 微信 iLink HTTP 协议客户端。
//!
//! 这里只处理 JSON 协议、客户端头部、URL 白名单与错误归一化，不读取数据库。
//! 二维码状态与 `getupdates` 都可能长时间等待，因此长轮询客户端单独使用 45 秒
//! 超时；普通二维码取码和发送仍使用 15 秒。所有服务端可返回的 URL 都必须先经过
//! HTTPS/域名白名单校验，避免把 Bot token 发往任意主机。

use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::Client;
use serde_json::{Map, Value, json};
use url::Url;

use crate::services::wechat::token::ContextToken;

/// 默认 iLink API 地址。
pub const DEFAULT_API_BASE: &str = "https://ilinkai.weixin.qq.com";
/// 参考实现当前使用的渠道版本；可由运行期设置覆盖。
pub const DEFAULT_CHANNEL_VERSION: &str = "2.4.10";
/// 普通请求超时。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// 长轮询请求超时。
pub const LONG_POLL_TIMEOUT: Duration = Duration::from_secs(45);
/// 建连超时。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 消息发送成功但响应未带消息 ID。
pub const CODE_SUCCESS: i64 = 0;
/// `context_token` 失效。
pub const CODE_CONTEXT_EXPIRED: i64 = -2;
/// 机器人登录失效。
pub const CODE_LOGIN_EXPIRED: i64 = -14;

/// 可用的 iLink API 基地址。
#[derive(Clone, PartialEq, Eq)]
pub struct ApiBase {
    url: Url,
}

impl ApiBase {
    /// 解析并校验生产环境 API 地址。
    pub fn parse(raw: &str) -> Result<Self, WechatError> {
        Self::parse_url(raw, false)
    }

    /// 解析服务端返回的 redirect host。
    pub fn from_redirect_host(host: &str) -> Result<Self, WechatError> {
        let host = host.trim();
        if host.is_empty()
            || host.contains("://")
            || host.contains('/')
            || host.contains('?')
            || host.contains('#')
            || host.contains('@')
        {
            return Err(endpoint_error());
        }
        let base = Self::parse(&format!("https://{host}"))?;
        if !matches!(base.url.path(), "" | "/") {
            return Err(endpoint_error());
        }
        Ok(base)
    }

    fn parse_url(raw: &str, allow_test_http: bool) -> Result<Self, WechatError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(endpoint_error());
        }
        let url = Url::parse(raw).map_err(|_| endpoint_error())?;
        let https = url.scheme() == "https";
        let test_http = cfg!(test)
            && allow_test_http
            && url.scheme() == "http"
            && url
                .host_str()
                .and_then(|host| host.parse::<IpAddr>().ok())
                .is_some_and(|ip| ip.is_loopback());
        if !https && !test_http {
            return Err(endpoint_error());
        }
        if url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(endpoint_error());
        }
        if https && url.port_or_known_default() != Some(443) {
            return Err(endpoint_error());
        }
        if !test_http && !trusted_api_host(url.host_str().unwrap_or_default()) {
            return Err(endpoint_error());
        }
        Ok(Self { url })
    }

    /// 拼接 API 路径。
    pub fn join(&self, path: &str) -> Result<Url, WechatError> {
        Url::parse(&format!(
            "{}/{}",
            self.as_str().trim_end_matches('/'),
            path.trim_start_matches('/')
        ))
        .map_err(|_| endpoint_error())
    }

    /// 字符串表示，不含查询参数或用户信息。
    pub fn as_str(&self) -> &str {
        self.url.as_str().trim_end_matches('/')
    }

    #[cfg(test)]
    pub(crate) fn from_test_http(raw: &str) -> Self {
        Self::parse_url(raw, true).expect("测试 HTTP 地址必须有效")
    }
}

impl fmt::Debug for ApiBase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ApiBase").field(&self.as_str()).finish()
    }
}

/// 是否为允许的腾讯 API 域名。
pub fn trusted_api_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.parse::<IpAddr>().is_ok() {
        return false;
    }
    host == "weixin.qq.com"
        || host.ends_with(".weixin.qq.com")
        || host == "qq.com"
        || host.ends_with(".qq.com")
}

/// 渠道版本号，编码为 iLink 的 `0x00MMNNPP`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelVersion {
    /// 主版本。
    pub major: u8,
    /// 次版本。
    pub minor: u8,
    /// 修订号。
    pub patch: u8,
}

impl ChannelVersion {
    /// 解析三段十进制版本；允许 `v` 前缀和第三段后的任意后缀。
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw
            .trim()
            .strip_prefix('v')
            .or_else(|| raw.trim().strip_prefix('V'))
            .unwrap_or(raw.trim());
        let mut rest = raw;
        let major = take_version_component(&mut rest)?;
        rest = rest.strip_prefix('.')?;
        let minor = take_version_component(&mut rest)?;
        rest = rest.strip_prefix('.')?;
        let patch = take_version_component(&mut rest)?;
        Some(Self {
            major,
            minor,
            patch,
        })
    }

    /// 无法解析时使用默认版本。
    pub fn parse_or_default(raw: &str) -> Self {
        Self::parse(raw).unwrap_or_default()
    }

    /// 按 `0x00MMNNPP` 编码为十进制字符串。
    pub fn encoded(self) -> String {
        ((u32::from(self.major) << 16) | (u32::from(self.minor) << 8) | u32::from(self.patch))
            .to_string()
    }
}

impl Default for ChannelVersion {
    fn default() -> Self {
        Self::parse(DEFAULT_CHANNEL_VERSION).expect("默认渠道版本必须是合法三段版本")
    }
}

fn take_version_component(raw: &mut &str) -> Option<u8> {
    let digits = raw.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let (number, rest) = raw.split_at(digits);
    let value = number.parse::<u16>().ok()?;
    if value > u16::from(u8::MAX) {
        return None;
    }
    *raw = rest;
    Some(value as u8)
}

/// 客户端的版本与观测标识。
#[derive(Debug, Clone)]
pub struct ClientSettings {
    channel_version: ChannelVersion,
}

impl ClientSettings {
    /// 使用指定渠道版本。
    pub fn new(channel_version: ChannelVersion) -> Self {
        Self { channel_version }
    }

    /// 从运行期设置字符串读取，非法时回退默认值。
    pub fn from_setting(raw: &str) -> Self {
        Self::new(ChannelVersion::parse_or_default(raw))
    }

    /// 当前渠道版本。
    pub fn channel_version(&self) -> ChannelVersion {
        self.channel_version
    }
}

impl Default for ClientSettings {
    fn default() -> Self {
        Self::new(ChannelVersion::default())
    }
}

/// iLink 观测用的 bot agent。
pub fn bot_agent() -> &'static str {
    concat!("QBotMessager/", env!("CARGO_PKG_VERSION"))
}

/// 生成 `X-WECHAT-UIN`：随机 u32 十进制字符串的 base64。
pub fn wechat_uin() -> String {
    let random = rand::random::<u32>();
    STANDARD.encode(random.to_string().as_bytes())
}

/// Bot token。`Debug` 永远不输出明文。
#[derive(Clone, PartialEq, Eq)]
pub struct BotToken(String);

impl BotToken {
    /// 包装数据库解密后的 token。
    pub fn new(value: impl Into<String>) -> Result<Self, WechatError> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(invalid_response());
        }
        Ok(Self(value))
    }

    /// 仅在构造 HTTP Authorization 头时取出明文。
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BotToken([redacted])")
    }
}

/// 微信用户 ID。`Debug` 不输出原值，避免日志泄露平台身份。
#[derive(Clone, PartialEq, Eq)]
pub struct UserId(String);

impl UserId {
    /// 校验并包装微信用户 ID。
    pub fn new(value: impl Into<String>) -> Result<Self, WechatError> {
        let value = value.into();
        let value = value.trim();
        if value.is_empty() || value.chars().count() > 256 || value.chars().any(char::is_control) {
            return Err(invalid_response());
        }
        Ok(Self(value.to_string()))
    }

    /// 发送请求需要原值。
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UserId([redacted])")
    }
}

/// 登录成功后得到的机器人凭据。
#[derive(Clone, Debug)]
pub struct BotCredentials {
    /// Bot token。
    pub token: BotToken,
    /// 该账号的 API 基地址。
    pub api_base: ApiBase,
}

/// 二维码取码结果。
#[derive(Clone)]
pub struct LoginQrCode {
    /// 状态轮询使用的二维码值。
    pub qrcode: String,
    /// 前端展示的二维码图片内容或 URL。
    pub image_content: String,
}

impl fmt::Debug for LoginQrCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginQrCode")
            .field("qrcode", &"[redacted]")
            .field("image_content_present", &!self.image_content.is_empty())
            .finish()
    }
}

/// 二维码状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginQrStatus {
    /// 等待扫码。
    Wait,
    /// 已扫码。
    Scanned,
    /// 扫码完成并签发凭据。
    Confirmed,
    /// 需要用户输入手机上的数字。
    NeedVerifyCode,
    /// 二维码过期。
    Expired,
    /// PIN 错误次数过多。
    VerifyCodeBlocked,
    /// 已扫码但后续轮询应切换到 redirect host。
    ScannedButRedirect,
    /// 已绑定但没有签发新凭据。
    BindedRedirect,
    /// 协议新增且当前实现不识别的状态。
    Unknown,
}

/// 二维码状态轮询结果。
#[derive(Clone)]
pub struct LoginQrPoll {
    /// 当前状态。
    pub status: LoginQrStatus,
    /// 新签发的 Bot token。
    pub bot_token: Option<BotToken>,
    /// 机器人标识。
    pub ilink_bot_id: Option<String>,
    /// 新 API 基地址。
    pub api_base: Option<ApiBase>,
    /// 扫码者微信用户 ID。
    pub ilink_user_id: Option<UserId>,
    /// 后续轮询使用的重定向地址。
    pub redirect_base: Option<ApiBase>,
}

impl fmt::Debug for LoginQrPoll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginQrPoll")
            .field("status", &self.status)
            .field("has_bot_token", &self.bot_token.is_some())
            .field("has_bot_id", &self.ilink_bot_id.is_some())
            .field("api_base", &self.api_base)
            .field("has_user_id", &self.ilink_user_id.is_some())
            .field("has_redirect", &self.redirect_base.is_some())
            .finish()
    }
}

/// 一条入站消息的协议字段。
#[derive(Clone)]
pub struct InboundMessage {
    /// 微信消息 ID。
    pub message_id: Option<String>,
    /// 发送者。
    pub from_user_id: Option<UserId>,
    /// 群 ID；非空消息应忽略。
    pub group_id: Option<String>,
    /// 消息类型。
    pub message_type: Option<i64>,
    /// 原始创建时间（毫秒）。
    pub create_time_ms: Option<i64>,
    /// 最新上下文 token。
    pub context_token: Option<ContextToken>,
    /// 第一条文本内容。
    pub text: Option<String>,
}

impl fmt::Debug for InboundMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InboundMessage")
            .field("message_id", &self.message_id)
            .field("has_sender", &self.from_user_id.is_some())
            .field("has_group", &self.group_id.is_some())
            .field("message_type", &self.message_type)
            .field("create_time_ms", &self.create_time_ms)
            .field("has_context_token", &self.context_token.is_some())
            .field("has_text", &self.text.is_some())
            .finish()
    }
}

/// `getupdates` 返回的一批消息。
#[derive(Debug, Clone)]
pub struct UpdatesBatch {
    /// 新游标；空值不推进。
    pub cursor: Option<String>,
    /// 消息列表。
    pub messages: Vec<InboundMessage>,
    /// 服务端建议的下一次长轮询超时。
    pub longpolling_timeout_ms: Option<u64>,
}

/// 主动发送结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendReceipt {
    /// 服务端返回消息 ID。
    Delivered {
        /// 微信消息 ID。
        message_id: String,
    },
    /// `ret=0` 但没有消息 ID。
    DeliveredUnconfirmed,
}

/// 错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WechatErrorKind {
    /// 连接失败或超时。
    Network,
    /// HTTP 5xx。
    Server,
    /// 其他非成功 HTTP 状态。
    Http,
    /// 响应 JSON 或必填字段非法。
    InvalidResponse,
    /// 机器人登录失效。
    LoginExpired,
    /// 上下文 token 失效。
    ContextExpired,
    /// 没有上下文 token，未发起请求。
    ContextMissing,
    /// 未知业务错误。
    Business,
    /// URL 或配置不满足安全约束。
    Endpoint,
}

/// 微信客户端错误。错误信息不包含响应体、URL 查询、用户 ID 或 token。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct WechatError {
    /// 分类。
    pub kind: WechatErrorKind,
    /// 平台业务码。
    pub code: Option<i64>,
    /// 是否允许重试。
    pub retryable: bool,
    /// HTTP 状态。
    pub http_status: Option<u16>,
    /// 可展示的安全信息。
    pub message: String,
}

impl WechatError {
    fn new(
        kind: WechatErrorKind,
        code: Option<i64>,
        retryable: bool,
        http_status: Option<u16>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            code,
            retryable,
            http_status,
            message: message.into(),
        }
    }
}

fn endpoint_error() -> WechatError {
    WechatError::new(
        WechatErrorKind::Endpoint,
        None,
        false,
        None,
        "微信接口地址不满足 HTTPS 或域名白名单要求",
    )
}

fn invalid_response() -> WechatError {
    WechatError::new(
        WechatErrorKind::InvalidResponse,
        None,
        false,
        None,
        "微信接口响应格式非法",
    )
}

fn network_error() -> WechatError {
    WechatError::new(
        WechatErrorKind::Network,
        None,
        true,
        None,
        "微信接口网络请求失败或超时",
    )
}

fn http_error(status: u16) -> WechatError {
    let server = (500..=599).contains(&status);
    WechatError::new(
        if server {
            WechatErrorKind::Server
        } else {
            WechatErrorKind::Http
        },
        None,
        server,
        Some(status),
        format!("微信接口返回 HTTP {status}"),
    )
}

fn business_error(code: i64) -> WechatError {
    match code {
        CODE_LOGIN_EXPIRED => WechatError::new(
            WechatErrorKind::LoginExpired,
            Some(code),
            false,
            None,
            "微信机器人登录已失效",
        ),
        CODE_CONTEXT_EXPIRED => WechatError::new(
            WechatErrorKind::ContextExpired,
            Some(code),
            false,
            None,
            "微信上下文已失效",
        ),
        CODE_SUCCESS => unreachable!("成功码不构造错误"),
        _ => WechatError::new(
            WechatErrorKind::Business,
            Some(code),
            false,
            None,
            format!("微信接口业务错误 {code}"),
        ),
    }
}

/// 微信协议客户端。
pub struct WechatClient {
    http: Client,
    long_poll_http: Client,
    settings: Arc<RwLock<ClientSettings>>,
}

impl WechatClient {
    /// 创建客户端。
    pub fn new(http: Client, long_poll_http: Client, settings: ClientSettings) -> Self {
        Self {
            http,
            long_poll_http,
            settings: Arc::new(RwLock::new(settings)),
        }
    }

    /// 热更新渠道版本；后续请求立即使用新版本头与 `base_info`。
    pub fn set_channel_version(&self, version: ChannelVersion) {
        self.settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .channel_version = version;
    }

    /// 当前渠道版本。
    pub fn channel_version(&self) -> ChannelVersion {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .channel_version
    }

    /// 获取登录二维码。
    pub async fn fetch_login_qrcode(&self, api: &ApiBase) -> Result<LoginQrCode, WechatError> {
        let url = api.join("/ilink/bot/get_bot_qrcode?bot_type=3")?;
        let request = self
            .app_headers(self.http.post(url), true, true)
            .json(&json!({"local_token_list": []}));
        let value = self.execute_json(request).await?;
        let qrcode = required_string(&value, "qrcode")?;
        let image_content = required_string(&value, "qrcode_img_content")?;
        Ok(LoginQrCode {
            qrcode,
            image_content,
        })
    }

    /// 轮询二维码状态。
    pub async fn poll_login_status(
        &self,
        api: &ApiBase,
        qrcode: &str,
        verify_code: Option<&str>,
    ) -> Result<LoginQrPoll, WechatError> {
        let mut url = api.join("/ilink/bot/get_qrcode_status")?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("qrcode", qrcode);
            if let Some(verify_code) = verify_code {
                query.append_pair("verify_code", verify_code);
            }
        }
        let request = self.app_headers(
            self.long_poll_http.get(url).timeout(LONG_POLL_TIMEOUT),
            false,
            false,
        );
        let value = self.execute_json(request).await?;
        let raw_status = required_string(&value, "status")?;
        let status = login_status(&raw_status);
        let bot_token = optional_string(&value, "bot_token")
            .map(BotToken::new)
            .transpose()?;
        let ilink_bot_id = optional_string(&value, "ilink_bot_id");
        let api_base = optional_string(&value, "baseurl")
            .map(|raw| ApiBase::parse(&raw))
            .transpose()?;
        let ilink_user_id = optional_string(&value, "ilink_user_id")
            .map(UserId::new)
            .transpose()?;
        let redirect_base = optional_string(&value, "redirect_host")
            .map(|raw| ApiBase::from_redirect_host(&raw))
            .transpose()?;
        Ok(LoginQrPoll {
            status,
            bot_token,
            ilink_bot_id,
            api_base,
            ilink_user_id,
            redirect_base,
        })
    }

    /// 长轮询获取私聊消息。
    pub async fn get_updates(
        &self,
        credentials: &BotCredentials,
        cursor: &str,
    ) -> Result<UpdatesBatch, WechatError> {
        let url = credentials.api_base.join("/ilink/bot/getupdates")?;
        let request = self
            .bot_headers(
                self.long_poll_http.post(url).timeout(LONG_POLL_TIMEOUT),
                &credentials.token,
            )
            .json(&json!({
                "get_updates_buf": cursor,
                "base_info": self.base_info(),
            }));
        let value = self.execute_json(request).await?;
        if business_code_present(&value) {
            business_result(&value)?;
        }
        let cursor = optional_string(&value, "get_updates_buf").filter(|value| !value.is_empty());
        let longpolling_timeout_ms = value
            .get("longpolling_timeout_ms")
            .and_then(flexible_i64)
            .filter(|value| *value > 0)
            .and_then(|value| u64::try_from(value).ok());
        let messages = match value.get("msgs") {
            Some(Value::Array(items)) => items
                .iter()
                .map(parse_inbound_message)
                .collect::<Result<Vec<_>, _>>()?,
            Some(Value::Null) | None => Vec::new(),
            Some(_) => return Err(invalid_response()),
        };
        Ok(UpdatesBatch {
            cursor,
            messages,
            longpolling_timeout_ms,
        })
    }

    /// 主动发送文本消息。没有 `context_token` 时在发请求前直接失败。
    #[allow(clippy::too_many_arguments)]
    pub async fn send_text(
        &self,
        credentials: &BotCredentials,
        to_user_id: &UserId,
        context_token: Option<&str>,
        client_id: &str,
        text: &str,
    ) -> Result<SendReceipt, WechatError> {
        let result = self
            .send_text_inner(credentials, to_user_id, context_token, client_id, text)
            .await;
        if let Err(error) = &result {
            tracing::warn!(
                client_id = %client_id,
                kind = ?error.kind,
                code = error.code,
                http_status = error.http_status,
                retryable = error.retryable,
                "微信消息发送失败"
            );
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_text_inner(
        &self,
        credentials: &BotCredentials,
        to_user_id: &UserId,
        context_token: Option<&str>,
        client_id: &str,
        text: &str,
    ) -> Result<SendReceipt, WechatError> {
        let Some(context_token) = context_token.filter(|value| !value.trim().is_empty()) else {
            return Err(WechatError::new(
                WechatErrorKind::ContextMissing,
                None,
                false,
                None,
                "微信绑定没有可用的 context_token，未发起发送",
            ));
        };
        let url = credentials.api_base.join("/ilink/bot/sendmessage")?;
        let request = self
            .bot_headers(
                self.http.post(url).timeout(REQUEST_TIMEOUT),
                &credentials.token,
            )
            .json(&json!({
                "msg": {
                    "from_user_id": "",
                    "to_user_id": to_user_id.expose(),
                    "client_id": client_id,
                    "message_type": 2,
                    "message_state": 2,
                    "context_token": context_token,
                    "item_list": [{
                        "type": 1,
                        "text_item": {"text": text},
                    }],
                },
                "base_info": self.base_info(),
            }));
        let response = request.send().await.map_err(|_| network_error())?;
        let status = response.status();
        if !status.is_success() {
            return Err(http_error(status.as_u16()));
        }
        let value = response
            .json::<Value>()
            .await
            .map_err(|_| invalid_response())?;
        let message_id = response_message_id(&value);
        if business_code_present(&value) {
            business_result(&value)?;
        } else if message_id.is_none() {
            return Err(invalid_response());
        }
        Ok(match message_id {
            Some(message_id) => SendReceipt::Delivered { message_id },
            None => SendReceipt::DeliveredUnconfirmed,
        })
    }

    async fn execute_json(&self, request: reqwest::RequestBuilder) -> Result<Value, WechatError> {
        let response = request.send().await.map_err(|_| network_error())?;
        let status = response.status();
        if !status.is_success() {
            return Err(http_error(status.as_u16()));
        }
        response
            .json::<Value>()
            .await
            .map_err(|_| invalid_response())
    }

    fn base_info(&self) -> Value {
        let version = self.channel_version();
        json!({
            "channel_version": format!("{}.{}.{}", version.major, version.minor, version.patch),
            "bot_agent": bot_agent(),
        })
    }

    fn app_headers(
        &self,
        request: reqwest::RequestBuilder,
        authorization_type: bool,
        include_wechat_uin: bool,
    ) -> reqwest::RequestBuilder {
        let version = self.channel_version();
        let mut request = request
            .header("iLink-App-Id", "bot")
            .header("iLink-App-ClientVersion", version.encoded());
        if authorization_type {
            request = request.header("AuthorizationType", "ilink_bot_token");
        }
        if include_wechat_uin {
            request = request.header("X-WECHAT-UIN", wechat_uin());
        }
        request
    }

    fn bot_headers(
        &self,
        request: reqwest::RequestBuilder,
        token: &BotToken,
    ) -> reqwest::RequestBuilder {
        self.app_headers(request, true, true).header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", token.expose()),
        )
    }
}

/// 同一 target 的自动重试必须使用稳定 client_id。
pub fn stable_client_id(delivery_id: &str, target_id: &str) -> String {
    format!("qbot-{delivery_id}-{target_id}")
}

fn login_status(raw: &str) -> LoginQrStatus {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.contains("need_verifycode") {
        return LoginQrStatus::NeedVerifyCode;
    }
    match normalized.as_str() {
        "wait" => LoginQrStatus::Wait,
        "scaned" | "scanned" => LoginQrStatus::Scanned,
        "confirmed" => LoginQrStatus::Confirmed,
        "expired" => LoginQrStatus::Expired,
        "verify_code_blocked" => LoginQrStatus::VerifyCodeBlocked,
        "scaned_but_redirect" | "scanned_but_redirect" => LoginQrStatus::ScannedButRedirect,
        "binded_redirect" | "bound_redirect" => LoginQrStatus::BindedRedirect,
        _ => LoginQrStatus::Unknown,
    }
}

fn parse_inbound_message(value: &Value) -> Result<InboundMessage, WechatError> {
    let Value::Object(object) = value else {
        return Err(invalid_response());
    };
    let message_id = optional_flexible_string(object, "message_id");
    let from_user_id = object_string(object, "from_user_id")
        .map(UserId::new)
        .transpose()?;
    let group_id = object_string(object, "group_id");
    let message_type = object.get("message_type").and_then(flexible_i64);
    let create_time_ms = object.get("create_time_ms").and_then(flexible_i64);
    let context_token = object_string(object, "context_token").map(ContextToken::new);
    let text = object
        .get("item_list")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find_map(item_text));
    Ok(InboundMessage {
        message_id,
        from_user_id,
        group_id,
        message_type,
        create_time_ms,
        context_token,
        text,
    })
}

fn item_text(item: &Value) -> Option<String> {
    if item.get("type").and_then(flexible_i64) != Some(1) {
        return None;
    }
    item.get("text_item")
        .and_then(|value| value.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn business_result(value: &Value) -> Result<(), WechatError> {
    let object = value.as_object().ok_or_else(invalid_response)?;
    let codes: Vec<i64> = ["ret", "code", "errcode"]
        .into_iter()
        .filter_map(|key| object.get(key).and_then(flexible_i64))
        .collect();
    if codes.contains(&CODE_LOGIN_EXPIRED) {
        return Err(business_error(CODE_LOGIN_EXPIRED));
    }
    if codes.contains(&CODE_CONTEXT_EXPIRED) {
        return Err(business_error(CODE_CONTEXT_EXPIRED));
    }
    let Some(code) = ["ret", "code", "errcode"]
        .into_iter()
        .find_map(|key| object.get(key).and_then(flexible_i64))
    else {
        return Err(invalid_response());
    };
    if code == CODE_SUCCESS {
        Ok(())
    } else {
        Err(business_error(code))
    }
}

fn business_code_present(value: &Value) -> bool {
    ["ret", "code", "errcode"]
        .into_iter()
        .any(|key| value.get(key).and_then(flexible_i64).is_some())
}

fn response_message_id(value: &Value) -> Option<String> {
    value
        .get("message_id")
        .or_else(|| value.get("msg_id"))
        .and_then(flexible_string)
        .or_else(|| {
            value
                .get("msg")
                .and_then(|msg| msg.get("message_id").or_else(|| msg.get("msg_id")))
                .and_then(flexible_string)
        })
        .filter(|value| !value.is_empty())
}

fn required_string(value: &Value, key: &str) -> Result<String, WechatError> {
    optional_string(value, key).ok_or_else(invalid_response)
}

fn optional_string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn object_string(object: &Map<String, Value>, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn optional_flexible_string(object: &Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(flexible_string)
}

fn flexible_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        }
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn flexible_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(value) => value.trim().parse::<i64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::http;
    use crate::services::wechat::test_support::MockWechat;
    use serde_json::json;

    #[test]
    fn channel_version_parses_and_encodes() {
        let version = ChannelVersion::parse("2.4.10").unwrap();
        assert_eq!(
            version,
            ChannelVersion {
                major: 2,
                minor: 4,
                patch: 10
            }
        );
        assert_eq!(version.encoded(), "132106");
        assert_eq!(
            ChannelVersion::parse("v3.0.1-rc.1").unwrap(),
            ChannelVersion {
                major: 3,
                minor: 0,
                patch: 1
            }
        );
        assert_eq!(
            ChannelVersion::parse("3.0.1/hermes-1.2.0").unwrap().patch,
            1
        );
    }

    #[test]
    fn channel_version_rejects_invalid_and_falls_back() {
        for invalid in ["", "3.0", "3..1", "hermes-1.2.0", "256.0.1", "1.2.x"] {
            assert!(ChannelVersion::parse(invalid).is_none(), "{invalid}");
            assert_eq!(
                ChannelVersion::parse_or_default(invalid),
                ChannelVersion::default()
            );
        }
    }

    #[test]
    fn api_base_rejects_unsafe_or_untrusted_hosts() {
        for invalid in [
            "http://ilinkai.weixin.qq.com",
            "https://localhost",
            "https://127.0.0.1",
            "https://weixin.qq.com.evil.test",
            "https://user@ilinkai.weixin.qq.com",
            "https://ilinkai.weixin.qq.com?x=1",
            "https://ilinkai.weixin.qq.com#fragment",
            "https://ilinkai.weixin.qq.com:8443",
        ] {
            assert!(ApiBase::parse(invalid).is_err(), "{invalid}");
        }
        assert!(ApiBase::parse("https://ilinkai.weixin.qq.com").is_ok());
        assert!(ApiBase::parse("https://sub.weixin.qq.com").is_ok());
        assert!(ApiBase::parse("https://evilweixin.qq.com").is_ok());
        assert!(ApiBase::from_redirect_host("redirect.qq.com").is_ok());
        assert!(ApiBase::from_redirect_host("https://redirect.qq.com").is_err());
    }

    #[test]
    fn wechat_uin_is_base64_of_decimal_u32() {
        for _ in 0..32 {
            let encoded = wechat_uin();
            let decoded = STANDARD.decode(encoded).unwrap();
            let text = String::from_utf8(decoded).unwrap();
            assert!(text.parse::<u32>().is_ok());
            assert_eq!(text, text.parse::<u32>().unwrap().to_string());
        }
    }

    #[test]
    fn bot_agent_uses_package_version() {
        assert_eq!(
            bot_agent(),
            concat!("QBotMessager/", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn business_codes_classify_special_codes_first() {
        let login = json!({"ret": 0, "code": -14});
        assert_eq!(
            business_result(&login).unwrap_err().kind,
            WechatErrorKind::LoginExpired
        );
        let context = json!({"ret": -2});
        assert_eq!(
            business_result(&context).unwrap_err().kind,
            WechatErrorKind::ContextExpired
        );
        assert!(business_result(&json!({"ret": 0})).is_ok());
        let unknown = business_result(&json!({"code": 99})).unwrap_err();
        assert_eq!(unknown.kind, WechatErrorKind::Business);
        assert!(!unknown.retryable);
        assert_eq!(unknown.code, Some(99));
    }

    #[test]
    fn errors_do_not_embed_sensitive_values() {
        let error = network_error();
        let rendered = format!("{error:?} {error}");
        assert!(!rendered.contains("context_token"));
        assert!(!rendered.contains("user_id"));
        assert!(!rendered.contains("bot_token"));
    }

    #[test]
    fn secure_wrappers_redact_debug() {
        let token = BotToken::new("secret-token").unwrap();
        let user = UserId::new("sensitive-user").unwrap();
        let context = ContextToken::new("sensitive-context");
        let rendered = format!("{token:?} {user:?} {context:?}");
        assert!(!rendered.contains("secret-token"));
        assert!(!rendered.contains("sensitive-user"));
        assert!(!rendered.contains("sensitive-context"));
    }

    #[test]
    fn stable_client_id_is_deterministic() {
        assert_eq!(
            stable_client_id("delivery-1", "target-9"),
            "qbot-delivery-1-target-9"
        );
    }

    #[test]
    fn message_parser_keeps_text_and_redacts_context_in_debug() {
        let message = parse_inbound_message(&json!({
            "message_id": 42,
            "from_user_id": "user-secret",
            "message_type": 1,
            "create_time_ms": 1234,
            "context_token": "context-secret",
            "item_list": [{"type": 1, "text_item": {"text": " hello "}}],
        }))
        .unwrap();
        assert_eq!(message.message_id.as_deref(), Some("42"));
        assert_eq!(message.text.as_deref(), Some("hello"));
        let rendered = format!("{message:?}");
        assert!(!rendered.contains("user-secret"));
        assert!(!rendered.contains("context-secret"));
    }

    fn test_client() -> WechatClient {
        WechatClient::new(
            http::client().unwrap(),
            http::wechat_long_poll_client().unwrap(),
            ClientSettings::default(),
        )
    }

    fn credentials(mock: &MockWechat) -> BotCredentials {
        BotCredentials {
            token: BotToken::new("secret-bot-token").unwrap(),
            api_base: mock.api_base().clone(),
        }
    }

    #[tokio::test]
    async fn qr_fetch_sends_protocol_headers_without_bearer() {
        let mock = MockWechat::start().await;
        mock.push_qr(json!({
            "qrcode": "qr-value",
            "qrcode_img_content": "qr-image",
        }));
        let client = test_client();
        let qr = client.fetch_login_qrcode(mock.api_base()).await.unwrap();
        assert_eq!(qr.qrcode, "qr-value");
        assert_eq!(qr.image_content, "qr-image");
        let requests = mock.requests();
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/ilink/bot/get_bot_qrcode");
        assert_eq!(request.query.get("bot_type").map(String::as_str), Some("3"));
        assert_eq!(request.body, json!({"local_token_list": []}));
        assert_eq!(
            request.headers.get("authorizationtype").map(String::as_str),
            Some("ilink_bot_token")
        );
        assert!(!request.headers.contains_key("authorization"));
        assert_eq!(
            request.headers.get("ilink-app-id").map(String::as_str),
            Some("bot")
        );
        assert_eq!(
            request
                .headers
                .get("ilink-app-clientversion")
                .map(String::as_str),
            Some(ChannelVersion::default().encoded().as_str())
        );
        let uin = STANDARD
            .decode(request.headers.get("x-wechat-uin").unwrap())
            .unwrap();
        assert!(String::from_utf8(uin).unwrap().parse::<u32>().is_ok());
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn qr_status_omits_bot_auth_headers() {
        let mock = MockWechat::start().await;
        mock.push_status(json!({"status": "wait"}));
        let client = test_client();
        let poll = client
            .poll_login_status(mock.api_base(), "qr value", Some("123456"))
            .await
            .unwrap();
        assert_eq!(poll.status, LoginQrStatus::Wait);
        let request = &mock.requests()[0];
        assert!(!request.headers.contains_key("authorization"));
        assert!(!request.headers.contains_key("authorizationtype"));
        assert!(!request.headers.contains_key("x-wechat-uin"));
        assert_eq!(
            request.headers.get("ilink-app-id").map(String::as_str),
            Some("bot")
        );
        assert_eq!(
            request.query.get("qrcode").map(String::as_str),
            Some("qr value")
        );
        assert_eq!(
            request.query.get("verify_code").map(String::as_str),
            Some("123456")
        );
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn getupdates_sends_bearer_cursor_and_base_info() {
        let mock = MockWechat::start().await;
        mock.push_updates(json!({
            "ret": 0,
            "get_updates_buf": "next-cursor",
            "longpolling_timeout_ms": 35000,
            "msgs": [{
                "message_id": 7,
                "from_user_id": "user-secret",
                "message_type": 1,
                "create_time_ms": 1234,
                "context_token": "context-secret",
                "item_list": [{"type": 1, "text_item": {"text": "正文"}}],
            }],
        }));
        let client = test_client();
        let credentials = credentials(&mock);
        let batch = client
            .get_updates(&credentials, "old-cursor")
            .await
            .unwrap();
        assert_eq!(batch.cursor.as_deref(), Some("next-cursor"));
        assert_eq!(batch.longpolling_timeout_ms, Some(35_000));
        assert_eq!(batch.messages[0].text.as_deref(), Some("正文"));
        assert!(batch.messages[0].context_token.is_some());
        let request = &mock.requests()[0];
        assert_eq!(request.path, "/ilink/bot/getupdates");
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer secret-bot-token")
        );
        assert_eq!(
            request.headers.get("authorizationtype").map(String::as_str),
            Some("ilink_bot_token")
        );
        assert!(request.headers.contains_key("x-wechat-uin"));
        assert_eq!(request.body["get_updates_buf"], "old-cursor");
        assert_eq!(
            request.body["base_info"]["channel_version"],
            DEFAULT_CHANNEL_VERSION
        );
        assert_eq!(request.body["base_info"]["bot_agent"], bot_agent());
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("secret-bot-token"));
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn runtime_channel_version_drives_headers_and_hot_reloads() {
        let mock = MockWechat::start().await;
        mock.push_updates(json!({
            "ret": 0,
            "get_updates_buf": "next-cursor",
            "msgs": [],
        }));
        mock.push_send(json!({"ret": 0, "message_id": "message-1"}));
        mock.push_send(json!({"ret": 0, "message_id": "message-2"}));
        let client = WechatClient::new(
            http::client().unwrap(),
            http::wechat_long_poll_client().unwrap(),
            ClientSettings::from_setting("2.5.1"),
        );
        let credentials = credentials(&mock);
        let target = UserId::new("target-user").unwrap();
        client.get_updates(&credentials, "").await.unwrap();
        client
            .send_text(&credentials, &target, Some("ctx"), "cid-1", "正文")
            .await
            .unwrap();

        let first_encoded = ChannelVersion::parse("2.5.1").unwrap().encoded();
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(
                request
                    .headers
                    .get("ilink-app-clientversion")
                    .map(String::as_str),
                Some(first_encoded.as_str())
            );
            assert_eq!(request.body["base_info"]["channel_version"], "2.5.1");
        }

        client.set_channel_version(ChannelVersion::parse("v2.6.3").unwrap());
        client
            .send_text(&credentials, &target, Some("ctx"), "cid-2", "正文")
            .await
            .unwrap();
        let requests = mock.requests();
        let last = &requests[2];
        assert_eq!(
            last.headers
                .get("ilink-app-clientversion")
                .map(String::as_str),
            Some(ChannelVersion::parse("2.6.3").unwrap().encoded().as_str())
        );
        assert_eq!(last.body["base_info"]["channel_version"], "2.6.3");
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn getupdates_accepts_success_without_business_code() {
        let mock = MockWechat::start().await;
        mock.push_updates(json!({
            "get_updates_buf": "next-cursor",
            "longpolling_timeout_ms": 35000,
            "msgs": [],
        }));
        let client = test_client();
        let credentials = credentials(&mock);
        let batch = client
            .get_updates(&credentials, "old-cursor")
            .await
            .unwrap();
        assert_eq!(batch.cursor.as_deref(), Some("next-cursor"));
        assert_eq!(batch.longpolling_timeout_ms, Some(35_000));
        assert!(batch.messages.is_empty());
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn send_text_builds_stable_protocol_payload() {
        let mock = MockWechat::start().await;
        mock.push_send(json!({"ret": 0, "message_id": "message-1"}));
        let client = test_client();
        let credentials = credentials(&mock);
        let target = UserId::new("target-user").unwrap();
        let client_id = stable_client_id("delivery-1", "target-1");
        let receipt = client
            .send_text(
                &credentials,
                &target,
                Some("context-value"),
                &client_id,
                "业务消息正文",
            )
            .await
            .unwrap();
        assert_eq!(
            receipt,
            SendReceipt::Delivered {
                message_id: "message-1".to_string()
            }
        );
        let request = &mock.requests()[0];
        assert_eq!(request.path, "/ilink/bot/sendmessage");
        assert_eq!(request.body["msg"]["from_user_id"], "");
        assert_eq!(request.body["msg"]["to_user_id"], "target-user");
        assert_eq!(request.body["msg"]["client_id"], client_id);
        assert_eq!(request.body["msg"]["message_type"], 2);
        assert_eq!(request.body["msg"]["message_state"], 2);
        assert_eq!(request.body["msg"]["context_token"], "context-value");
        assert_eq!(
            request.body["msg"]["item_list"][0]["text_item"]["text"],
            "业务消息正文"
        );
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer secret-bot-token")
        );
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn missing_context_never_sends_request() {
        let mock = MockWechat::start().await;
        let client = test_client();
        let error = client
            .send_text(
                &credentials(&mock),
                &UserId::new("target").unwrap(),
                None,
                "client",
                "body",
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind, WechatErrorKind::ContextMissing);
        assert!(!error.retryable);
        assert!(mock.requests().is_empty());
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn send_failure_log_and_error_omit_credentials() {
        let (logs, _guard) = crate::services::wechat::test_support::capture_logs();
        let mock = MockWechat::start().await;
        mock.push_send(json!({"ret": -2}));
        let client = test_client();
        let error = client
            .send_text(
                &credentials(&mock),
                &UserId::new("target-secret").unwrap(),
                Some("context-secret"),
                "request-1",
                "body",
            )
            .await
            .unwrap_err();
        let captured = logs.text();
        assert!(captured.contains("微信消息发送失败"), "{captured}");
        assert!(captured.contains("ContextExpired"));
        let rendered = format!("{error:?} {error}");
        for sensitive in ["secret-bot-token", "context-secret", "target-secret"] {
            assert!(!captured.contains(sensitive), "{captured}");
            assert!(!rendered.contains(sensitive), "{rendered}");
        }
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn send_response_codes_are_classified_and_unconfirmed_is_distinct() {
        let mock = MockWechat::start().await;
        let client = test_client();
        let credentials = credentials(&mock);
        let target = UserId::new("target").unwrap();

        mock.push_send(json!({"ret": -2}));
        let error = client
            .send_text(&credentials, &target, Some("context"), "client", "body")
            .await
            .unwrap_err();
        assert_eq!(error.kind, WechatErrorKind::ContextExpired);

        mock.push_send(json!({"ret": -14}));
        let error = client
            .send_text(&credentials, &target, Some("context"), "client", "body")
            .await
            .unwrap_err();
        assert_eq!(error.kind, WechatErrorKind::LoginExpired);

        mock.push_send(json!({"code": 99}));
        let error = client
            .send_text(&credentials, &target, Some("context"), "client", "body")
            .await
            .unwrap_err();
        assert_eq!(error.kind, WechatErrorKind::Business);
        assert!(!error.retryable);

        mock.push_send(json!({"ret": 0}));
        assert_eq!(
            client
                .send_text(&credentials, &target, Some("context"), "client", "body")
                .await
                .unwrap(),
            SendReceipt::DeliveredUnconfirmed
        );

        mock.push_send(json!({"message_id": "message-2"}));
        assert_eq!(
            client
                .send_text(&credentials, &target, Some("context"), "client", "body")
                .await
                .unwrap(),
            SendReceipt::Delivered {
                message_id: "message-2".to_string()
            }
        );

        mock.push_send(json!({"status": "ok"}));
        let error = client
            .send_text(&credentials, &target, Some("context"), "client", "body")
            .await
            .unwrap_err();
        assert_eq!(error.kind, WechatErrorKind::InvalidResponse);
        mock.shutdown().await;
    }

    #[test]
    fn http_5xx_is_retryable_and_other_http_is_not() {
        let server = http_error(503);
        assert_eq!(server.kind, WechatErrorKind::Server);
        assert!(server.retryable);
        let client = http_error(403);
        assert_eq!(client.kind, WechatErrorKind::Http);
        assert!(!client.retryable);
    }

    #[tokio::test]
    async fn outbound_clients_do_not_follow_redirects() {
        let mock = MockWechat::start().await;
        let url = mock.redirect_url();
        let normal = http::client().unwrap();
        let long_poll = http::wechat_long_poll_client().unwrap();
        assert_eq!(
            normal.get(&url).send().await.unwrap().status().as_u16(),
            302
        );
        assert_eq!(
            long_poll.get(&url).send().await.unwrap().status().as_u16(),
            302
        );
        mock.shutdown().await;
    }
}
