//! 系统设置：非敏感运行配置持久化到数据库，并通过内存缓存即时生效。
//!
//! 运行期系统设置（库表持久化 + 环境变量首启导入）：
//! - 50 项设置以 `system_settings` 表为准；
//! - 启动时若库中缺少某项，而同名环境变量的值与默认值不同，则**一次性**写入库
//!   （来源标记 `environment`），此后运行期只读数据库；
//! - 敏感项（`smtp_password`）用 Fernet 密文入库，缓存里保留明文供服务使用；
//! - 管理端修改后调用 [`RuntimeSettings::validate`] → [`RuntimeSettings::persist`] →
//!   [`RuntimeSettings::apply`]，再调用 [`RuntimeSettings::apply_side_effects`]
//!   让频控参数立即采用新值。

use std::collections::BTreeMap;
use std::env;
use std::time::Duration;

use chrono::Utc;
use serde::Serialize;
use serde_json::Value;
use sqlx::MySqlPool;

use crate::config::RetentionPolicy;
use crate::crypto::{decrypt_secret, encrypt_secret};
use crate::error::AppError;
use crate::services::qq;
use crate::services::throttle::{AttemptLimiter, IssueLimiter, LimiterRegistry};
use crate::services::wechat::client::{ChannelVersion, DEFAULT_CHANNEL_VERSION};

/// 默认应用名。
pub const DEFAULT_APP_NAME: &str = "QBotMessager";
/// 默认会话 Cookie 名。
pub const DEFAULT_COOKIE_NAME: &str = "sid";
/// 默认推送队列全局上限。
pub const DEFAULT_PUSH_QUEUE_MAX: i64 = 200;
/// 默认推送队列单用户上限。
pub const DEFAULT_PUSH_QUEUE_MAX_PER_USER: i64 = 20;

const WECHAT_LIMIT: &str = "wechat_context_token_send_limit";
const WECHAT_REMINDER: &str = "wechat_context_token_reminder_at";

/// 站点与访问。
pub const GROUP_SITE: &str = "站点与访问";
/// 网络与反向代理。
pub const GROUP_NETWORK: &str = "网络与反向代理";
/// 账号与安全。
pub const GROUP_ACCOUNT: &str = "账号与安全";
/// 邮件服务。
pub const GROUP_MAIL: &str = "邮件服务";
/// QQ 推送。
pub const GROUP_QQ: &str = "QQ 推送";
/// 微信 iLink。
pub const GROUP_WECHAT: &str = "微信 iLink";
/// 推送队列。
pub const GROUP_QUEUE: &str = "推送队列";
/// 数据保留。
pub const GROUP_RETENTION: &str = "数据保留";

/// 邮件服务「SMTP 连接」小节。
pub const SECTION_SMTP: &str = "SMTP 连接";
/// 邮件服务「验证码与发码限制」小节。
pub const SECTION_EMAIL_CODES: &str = "验证码与发码限制";
/// 数据保留「清理周期」小节。
pub const SECTION_RETENTION_INTERVAL: &str = "清理周期";
/// 数据保留「各数据保留天数」小节。
pub const SECTION_RETENTION_DAYS: &str = "各数据保留天数";

/// 单来源发码限流的窗口长度（秒）。
pub const EMAIL_CODE_IP_WINDOW_SECONDS: u64 = 3600;

/// 设置值类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingKind {
    /// 布尔。
    Bool,
    /// 整数。
    Int,
    /// 浮点数。
    Float,
    /// 文本。
    Str,
    /// 枚举文本。
    Select,
}

/// 设置项默认值（可直接放进静态目录）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingDefault {
    /// 布尔默认值。
    Bool(bool),
    /// 整数默认值。
    Int(i64),
    /// 浮点数默认值。
    Float(f64),
    /// 文本默认值。
    Str(&'static str),
}

impl SettingDefault {
    /// 转成运行期值。
    pub fn to_value(self) -> SettingValue {
        match self {
            Self::Bool(value) => SettingValue::Bool(value),
            Self::Int(value) => SettingValue::Int(value),
            Self::Float(value) => SettingValue::Float(value),
            Self::Str(value) => SettingValue::Str(value.to_string()),
        }
    }

    /// 转成 JSON 表示。
    pub fn to_json(self) -> Value {
        self.to_value().to_json()
    }
}

/// 运行期设置值。
#[derive(Debug, Clone, PartialEq)]
pub enum SettingValue {
    /// 布尔。
    Bool(bool),
    /// 整数。
    Int(i64),
    /// 浮点数。
    Float(f64),
    /// 文本。
    Str(String),
}

impl SettingValue {
    /// 取布尔值；非布尔返回 `false`。
    pub fn as_bool(&self) -> bool {
        matches!(self, Self::Bool(value) if *value)
    }

    /// 取整数；非整数返回 0。
    pub fn as_i64(&self) -> i64 {
        match self {
            Self::Bool(value) => i64::from(*value),
            Self::Int(value) => *value,
            Self::Float(value) => *value as i64,
            Self::Str(_) => 0,
        }
    }

    /// 取浮点数；非数字返回 0.0。
    pub fn as_f64(&self) -> f64 {
        match self {
            Self::Bool(value) => {
                if *value {
                    1.0
                } else {
                    0.0
                }
            }
            Self::Int(value) => *value as f64,
            Self::Float(value) => *value,
            Self::Str(_) => 0.0,
        }
    }

    /// 取文本；非文本返回空串。
    pub fn as_str(&self) -> &str {
        match self {
            Self::Str(value) => value,
            _ => "",
        }
    }

    /// 转成 JSON 表示。
    pub fn to_json(&self) -> Value {
        match self {
            Self::Bool(value) => Value::Bool(*value),
            Self::Int(value) => Value::Number((*value).into()),
            Self::Float(value) => serde_json::Number::from_f64(*value)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            Self::Str(value) => Value::String(value.clone()),
        }
    }
}

/// 设置项来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingSource {
    /// 使用内置默认值。
    Default,
    /// 由环境变量一次性导入。
    Environment,
    /// 来自数据库。
    Database,
}

impl SettingSource {
    /// 来源标识字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Environment => "environment",
            Self::Database => "database",
        }
    }
}

/// 单个设置项的声明。
#[derive(Debug, Clone, Copy)]
pub struct SettingSpec {
    /// 设置键（也是环境变量名的大写形式）。
    pub key: &'static str,
    /// 展示名。
    pub label: &'static str,
    /// 分组。
    pub group: &'static str,
    /// 小节；空串表示无小节。
    pub section: &'static str,
    /// 类型。
    pub kind: SettingKind,
    /// 默认值。
    pub default: SettingDefault,
    /// 说明。
    pub description: &'static str,
    /// 数值下限。
    pub minimum: Option<f64>,
    /// 数值上限。
    pub maximum: Option<f64>,
    /// 枚举取值。
    pub options: &'static [&'static str],
    /// 文本最大长度。
    pub max_length: usize,
    /// 是否敏感项（以密文入库）。
    pub secret: bool,
}

/// 全部设置项，顺序即管理页展示顺序。
pub static CATALOG: [SettingSpec; 50] = [
    SettingSpec {
        key: "public_base_url",
        label: "对外访问地址",
        group: GROUP_SITE,
        kind: SettingKind::Str,
        default: SettingDefault::Str(""),
        description: "用于生成 Webhook 地址、OAuth 回调与通行密钥校验；OAuth 与通行密钥必须填写（留空返回 503），未配置时 Webhook 地址仅返回相对路径",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "app_name",
        label: "应用名称",
        group: GROUP_SITE,
        kind: SettingKind::Str,
        default: SettingDefault::Str(DEFAULT_APP_NAME),
        description: "用于浏览器标题、登录页、控制台侧栏与兜底/调试页默认文案；去首尾空白后不能为空，最多 64 字符",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 64,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "timezone",
        label: "统计时区",
        group: GROUP_SITE,
        kind: SettingKind::Str,
        default: SettingDefault::Str(""),
        description: "统计按该时区切分日期，例如 Asia/Shanghai；留空取容器 TZ 或本机时区",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 64,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "max_body_bytes",
        label: "请求体上限",
        group: GROUP_SITE,
        kind: SettingKind::Int,
        default: SettingDefault::Int(65536),
        description: "Webhook 单次请求体上限（字节）",
        minimum: Some(1024.0),
        maximum: Some(10485760.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "github_max_body_bytes",
        label: "GitHub 请求体上限",
        group: GROUP_SITE,
        kind: SettingKind::Int,
        default: SettingDefault::Int(2097152),
        description: "GitHub Webhook 单次请求体上限（字节）；GitHub 自身的负载上限为 25MB",
        minimum: Some(1024.0),
        maximum: Some(26214400.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "webhook_allow_query_token",
        label: "允许 URL 传凭据",
        group: GROUP_SITE,
        kind: SettingKind::Bool,
        default: SettingDefault::Bool(false),
        description: "允许用 ?token= 传 Webhook 凭据；令牌会进入 URL、浏览器历史与访问日志，可能被第三方日志留存，默认关闭",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "trust_proxy",
        label: "信任反向代理",
        group: GROUP_NETWORK,
        kind: SettingKind::Bool,
        default: SettingDefault::Bool(false),
        description: "启用后仅当直连对端命中可信代理列表时才读取 X-Forwarded-For 与 X-Forwarded-Proto；关闭时保留列表但不生效",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "trusted_proxies",
        label: "可信代理列表",
        group: GROUP_NETWORK,
        kind: SettingKind::Str,
        default: SettingDefault::Str(""),
        description: "逗号分隔的 IP/CIDR 列表；启用信任且留空时使用回环与常见私网默认列表，关闭信任时保留但不生效",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 2048,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "register_enabled",
        label: "允许邀请注册",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Bool,
        default: SettingDefault::Bool(false),
        description: "开启后持有邀请码的用户才能注册",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "session_ttl_hours",
        label: "会话有效期",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Int,
        default: SettingDefault::Int(72),
        description: "登录会话有效小时数，对新登录生效",
        minimum: Some(1.0),
        maximum: Some(8760.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "cookie_name",
        label: "会话 Cookie 名称",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Str,
        default: SettingDefault::Str(DEFAULT_COOKIE_NAME),
        description: "1~64 位 RFC 6265 token 字符，禁止以 __Host- 或 __Secure- 开头；HTTPS 下自动加 __Host- 前缀。修改后旧 Cookie 立即失效，现有用户需重新登录",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 64,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "cookie_secure",
        label: "Cookie 仅限 HTTPS",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Bool,
        default: SettingDefault::Bool(false),
        description: "对外访问地址为 https 时会自动开启",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "rp_id",
        label: "通行密钥 RP ID",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Str,
        default: SettingDefault::Str(""),
        description: "WebAuthn 依赖方标识；留空时取对外地址的主机名",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 255,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "rp_name",
        label: "通行密钥显示名称",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Str,
        default: SettingDefault::Str("QBotMessager"),
        description: "创建通行密钥时展示给用户的名称",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 128,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "passkey_require_uv",
        label: "通行密钥强制用户验证",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Bool,
        default: SettingDefault::Bool(true),
        description: "要求 Passkey 登录完成生物识别或设备 PIN；关闭后允许仅用户在场",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "login_max_failures",
        label: "单账号失败上限",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Int,
        default: SettingDefault::Int(5),
        description: "同一（IP, 账号）在统计窗口内的失败次数上限",
        minimum: Some(1.0),
        maximum: Some(1000.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "login_ip_max_failures",
        label: "单 IP 失败上限",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Int,
        default: SettingDefault::Int(30),
        description: "同一 IP 在统计窗口内的失败次数上限",
        minimum: Some(1.0),
        maximum: Some(10000.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "login_window_seconds",
        label: "统计窗口",
        group: GROUP_ACCOUNT,
        kind: SettingKind::Int,
        default: SettingDefault::Int(900),
        description: "登录失败计数的统计窗口（秒）",
        minimum: Some(60.0),
        maximum: Some(86400.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "smtp_host",
        label: "SMTP 服务器",
        group: GROUP_MAIL,
        kind: SettingKind::Str,
        default: SettingDefault::Str(""),
        description: "邮件服务器地址，例如 smtp.example.com；留空则停用邮件验证码",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 255,
        secret: false,
        section: SECTION_SMTP,
    },
    SettingSpec {
        key: "smtp_port",
        label: "SMTP 端口",
        group: GROUP_MAIL,
        kind: SettingKind::Int,
        default: SettingDefault::Int(587),
        description: "常用端口：587（STARTTLS）、465（SSL）、25（不加密）",
        minimum: Some(1.0),
        maximum: Some(65535.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_SMTP,
    },
    SettingSpec {
        key: "smtp_security",
        label: "连接方式",
        group: GROUP_MAIL,
        kind: SettingKind::Select,
        default: SettingDefault::Str("starttls"),
        description: "starttls 为 STARTTLS 升级，ssl 为直接 TLS，none 为明文（不推荐）",
        minimum: None,
        maximum: None,
        options: &["starttls", "ssl", "none"],
        max_length: 512,
        secret: false,
        section: SECTION_SMTP,
    },
    SettingSpec {
        key: "smtp_username",
        label: "SMTP 用户名",
        group: GROUP_MAIL,
        kind: SettingKind::Str,
        default: SettingDefault::Str(""),
        description: "登录邮件服务器的账号；留空则不登录",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 255,
        secret: false,
        section: SECTION_SMTP,
    },
    SettingSpec {
        key: "smtp_password",
        label: "SMTP 密码",
        group: GROUP_MAIL,
        kind: SettingKind::Str,
        default: SettingDefault::Str(""),
        description: "登录邮件服务器的密码或授权码；加密入库，留空保持不变",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 512,
        secret: true,
        section: SECTION_SMTP,
    },
    SettingSpec {
        key: "smtp_from",
        label: "发件人地址",
        group: GROUP_MAIL,
        kind: SettingKind::Str,
        default: SettingDefault::Str(""),
        description: "验证码邮件的发件人；留空时使用 SMTP 用户名",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 255,
        secret: false,
        section: SECTION_SMTP,
    },
    SettingSpec {
        key: "smtp_timeout",
        label: "SMTP 超时",
        group: GROUP_MAIL,
        kind: SettingKind::Int,
        default: SettingDefault::Int(15),
        description: "连接与发送的超时秒数",
        minimum: Some(1.0),
        maximum: Some(120.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_SMTP,
    },
    SettingSpec {
        key: "email_code_ttl_minutes",
        label: "验证码有效期",
        group: GROUP_MAIL,
        kind: SettingKind::Int,
        default: SettingDefault::Int(10),
        description: "邮箱验证码的有效分钟数",
        minimum: Some(1.0),
        maximum: Some(60.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_EMAIL_CODES,
    },
    SettingSpec {
        key: "email_code_resend_seconds",
        label: "重发间隔",
        group: GROUP_MAIL,
        kind: SettingKind::Int,
        default: SettingDefault::Int(60),
        description: "同一邮箱同一用途两次发码的最短间隔（秒）",
        minimum: Some(30.0),
        maximum: Some(600.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_EMAIL_CODES,
    },
    SettingSpec {
        key: "email_code_hourly_limit",
        label: "每小时发码上限",
        group: GROUP_MAIL,
        kind: SettingKind::Int,
        default: SettingDefault::Int(5),
        description: "同一邮箱同一用途每小时最多发送次数",
        minimum: Some(1.0),
        maximum: Some(50.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_EMAIL_CODES,
    },
    SettingSpec {
        key: "email_code_ip_hourly_limit",
        label: "单 IP 每小时发码上限",
        group: GROUP_MAIL,
        kind: SettingKind::Int,
        default: SettingDefault::Int(30),
        description: "同一来源地址每小时最多发起的验证码请求数；反代未透传真实 IP 时所有用户共享此额度",
        minimum: Some(1.0),
        maximum: Some(600.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_EMAIL_CODES,
    },
    SettingSpec {
        key: "qq_host",
        label: "QQ API 域名",
        group: GROUP_QQ,
        kind: SettingKind::Str,
        default: SettingDefault::Str(qq::DEFAULT_HOST),
        description: "仅对引导创建的机器人以及历史上 QQ API 域名留空的机器人生效；在「机器人」页面创建或保存的机器人总是写入显式域名，不受此项影响",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 255,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "qq_qps",
        label: "每秒上限",
        group: GROUP_QQ,
        kind: SettingKind::Int,
        default: SettingDefault::Int(5),
        description: "单个机器人每秒最多发送数",
        minimum: Some(1.0),
        maximum: Some(1000.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "qq_qpm",
        label: "每分钟上限",
        group: GROUP_QQ,
        kind: SettingKind::Int,
        default: SettingDefault::Int(30),
        description: "单个机器人每分钟最多发送数",
        minimum: Some(1.0),
        maximum: Some(100000.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "qq_min_interval",
        label: "最小发送间隔",
        group: GROUP_QQ,
        kind: SettingKind::Float,
        default: SettingDefault::Float(0.21),
        description: "两次发送之间的最小间隔（秒）",
        minimum: Some(0.0),
        maximum: Some(60.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "markdown_max_len",
        label: "Markdown 长度上限",
        group: GROUP_QQ,
        kind: SettingKind::Int,
        default: SettingDefault::Int(4000),
        description: "Markdown 类型消息的长度上限",
        minimum: Some(1.0),
        maximum: Some(100000.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "text_max_len",
        label: "文本长度上限",
        group: GROUP_QQ,
        kind: SettingKind::Int,
        default: SettingDefault::Int(2000),
        description: "纯文本类型消息的长度上限",
        minimum: Some(1.0),
        maximum: Some(100000.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "wechat_ilink_channel_version",
        label: "微信渠道版本",
        group: GROUP_WECHAT,
        kind: SettingKind::Str,
        default: SettingDefault::Str(DEFAULT_CHANNEL_VERSION),
        description: "iLink 请求 base_info.channel_version；必须为三段数字，可用 v 前缀，修改后新请求立即生效",
        minimum: None,
        maximum: None,
        options: &[],
        max_length: 32,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: WECHAT_LIMIT,
        label: "context_token 推送额度",
        group: GROUP_WECHAT,
        kind: SettingKind::Int,
        default: SettingDefault::Int(10),
        description: "单个 context_token 估算可成功出站的消息数；来自公开生态与生产观测，非官方承诺，实际仍以 ret=-2 为准",
        minimum: Some(1.0),
        maximum: Some(100.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: WECHAT_REMINDER,
        label: "额度提醒时机",
        group: GROUP_WECHAT,
        kind: SettingKind::Int,
        default: SettingDefault::Int(9),
        description: "在第几条成功出站消息末尾追加 Markdown 提醒；必须小于推送额度，默认第 9 条",
        minimum: Some(1.0),
        maximum: Some(100.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "push_queue_max",
        label: "全局积压上限",
        group: GROUP_QUEUE,
        kind: SettingKind::Int,
        default: SettingDefault::Int(200),
        description: "全部分片待处理推送任务总数上限；修改后下一次入队立即生效",
        minimum: Some(1.0),
        maximum: Some(1000000.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "push_queue_max_per_user",
        label: "单用户积压上限",
        group: GROUP_QUEUE,
        kind: SettingKind::Int,
        default: SettingDefault::Int(20),
        description: "同一用户可占用的待处理推送任务上限，不能大于全局上限；修改后下一次入队立即生效",
        minimum: Some(1.0),
        maximum: Some(1000000.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: "",
    },
    SettingSpec {
        key: "retention_interval_hours",
        label: "清理执行间隔（小时）",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(24),
        description: "数据保留清理任务的执行间隔小时数；修改后约 60 秒内按新间隔重新排期，不立即补跑",
        minimum: Some(1.0),
        maximum: Some(8760.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_INTERVAL,
    },
    SettingSpec {
        key: "retention_sessions_days",
        label: "过期会话保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(30),
        description: "已过期登录与绑定会话的保留天数；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
    SettingSpec {
        key: "retention_email_codes_days",
        label: "邮箱验证码保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(7),
        description: "邮箱验证码记录的保留天数；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
    SettingSpec {
        key: "retention_email_guards_days",
        label: "发码守卫保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(7),
        description: "邮箱发码守卫记录的保留天数；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
    SettingSpec {
        key: "retention_audit_days",
        label: "管理审计日志保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(180),
        description: "管理审计日志的保留天数；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
    SettingSpec {
        key: "retention_push_logs_days",
        label: "投递明细保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(90),
        description: "delivery、leg 与 target 明细的保留天数；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
    SettingSpec {
        key: "retention_push_preview_days",
        label: "投递正文保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(7),
        description: "delivery 的 payload、纯文本与 Markdown 正文保留天数，到期后清空正文；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
    SettingSpec {
        key: "retention_delivery_notice_days",
        label: "投递通知保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(30),
        description: "delivery notice 的保留天数；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
    SettingSpec {
        key: "retention_system_alert_days",
        label: "系统告警保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(30),
        description: "已解决系统告警的保留天数；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
    SettingSpec {
        key: "retention_wechat_pending_days",
        label: "微信待补发保留天数",
        group: GROUP_RETENTION,
        kind: SettingKind::Int,
        default: SettingDefault::Int(7),
        description: "终态微信待补发记录的保留天数；0 表示关闭清理",
        minimum: Some(0.0),
        maximum: Some(36500.0),
        options: &[],
        max_length: 512,
        secret: false,
        section: SECTION_RETENTION_DAYS,
    },
];

/// 按 key 查找设置声明。
pub fn spec(key: &str) -> Option<&'static SettingSpec> {
    CATALOG.iter().find(|item| item.key == key)
}

/// 全部设置 key（顺序与 [`CATALOG`] 一致）。
pub fn keys() -> impl Iterator<Item = &'static str> {
    CATALOG.iter().map(|item| item.key)
}

/// 管理端设置项视图。
#[derive(Debug, Clone, Serialize)]
pub struct SettingItem {
    /// 键。
    pub key: String,
    /// 展示名。
    pub label: String,
    /// 说明。
    pub description: String,
    /// 小节；空串表示无小节。
    pub section: String,
    /// 类型。
    pub kind: SettingKind,
    /// 当前值（敏感项固定为空串）。
    pub value: Value,
    /// 默认值。
    pub default: Value,
    /// 数值下限。
    pub minimum: Option<f64>,
    /// 数值上限。
    pub maximum: Option<f64>,
    /// 枚举取值。
    pub options: Vec<String>,
    /// 来源。
    pub source: SettingSource,
    /// 是否敏感项。
    pub secret: bool,
    /// 敏感项是否已设置；非敏感项为 `None`。
    pub has_value: Option<bool>,
}

/// 管理端设置分组。
#[derive(Debug, Clone, Serialize)]
pub struct SettingGroup {
    /// 分组名。
    pub name: String,
    /// 组内设置项。
    pub items: Vec<SettingItem>,
}

/// 运行期系统设置缓存。
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    secret_key: Option<String>,
    values: BTreeMap<String, SettingValue>,
    sources: BTreeMap<String, SettingSource>,
    // 旧库中的非法组合只在内存纠正，等管理员下次编辑额度时再成对写回。
    quota_needs_repair: bool,
}

impl RuntimeSettings {
    /// 以默认值初始化缓存；`secret_key` 用于敏感项加解密。
    pub fn new(secret_key: Option<String>) -> Self {
        let mut values = BTreeMap::new();
        let mut sources = BTreeMap::new();
        for item in CATALOG.iter() {
            values.insert(item.key.to_string(), item.default.to_value());
            sources.insert(item.key.to_string(), SettingSource::Default);
        }
        Self {
            secret_key,
            values,
            sources,
            quota_needs_repair: false,
        }
    }

    /// Fernet 主密钥；供推送任务解密队列里的 `app_secret_cipher` 使用。
    pub(crate) fn secret_key(&self) -> Option<&str> {
        self.secret_key.as_deref()
    }

    /// 读取库内设置；缺失项把环境变量中的非默认值一次性落库。
    ///
    /// 数据库读取或落库失败时返回错误；单个值非法或密文损坏只告警并退回默认值，
    /// 单项坏数据只告警并回退默认值，避免拖垮整个服务。
    pub async fn load(
        &mut self,
        pool: &MySqlPool,
        qq_allowed_hosts: &[String],
    ) -> Result<(), AppError> {
        self.load_with_env_import(pool, qq_allowed_hosts, true)
            .await
    }

    /// 只读加载数据库中的运行期设置，不执行环境变量默认值导入写库。
    ///
    /// 供 `worker` 拆分模式启动与周期重载使用：默认值导入只允许 HTTP 模式执行。
    pub async fn load_readonly(
        &mut self,
        pool: &MySqlPool,
        qq_allowed_hosts: &[String],
    ) -> Result<(), AppError> {
        self.load_with_env_import(pool, qq_allowed_hosts, false)
            .await
    }

    async fn load_with_env_import(
        &mut self,
        pool: &MySqlPool,
        qq_allowed_hosts: &[String],
        import_env: bool,
    ) -> Result<(), AppError> {
        self.reset_to_defaults();

        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT `key`, `value` FROM system_settings")
                .fetch_all(pool)
                .await?;
        let rows: BTreeMap<String, String> = rows.into_iter().collect();

        if import_env {
            // 先收集候选值并完成语义校验，再统一处理跨字段组合，
            // 避免把互不满足大小关系的候选值写入数据库。
            let mut candidates: BTreeMap<String, SettingValue> = BTreeMap::new();
            for item in CATALOG.iter() {
                if rows.contains_key(item.key) {
                    continue;
                }
                let Ok(raw) = env::var(item.key.to_ascii_uppercase()) else {
                    continue;
                };
                // 敏感项与 `coerce_string` 一致：保留首尾空白，避免一次性导入时改写密码。
                let raw = if item.secret {
                    raw.as_str()
                } else {
                    raw.trim()
                };
                if raw.is_empty() {
                    continue;
                }
                let value = match coerce_text(item, raw) {
                    Ok(value) => value,
                    Err(message) => {
                        tracing::warn!(
                            "环境变量 {} 的值非法，忽略：{message}",
                            item.key.to_uppercase()
                        );
                        continue;
                    }
                };
                let value = match normalize_semantic_value(item, value) {
                    Ok(value) => value,
                    Err(message) => {
                        tracing::warn!(
                            "环境变量 {} 的值非法，忽略：{message}",
                            item.key.to_uppercase()
                        );
                        continue;
                    }
                };
                if item.key == "qq_host" && !qq::host_allowed(value.as_str(), qq_allowed_hosts) {
                    tracing::warn!(
                        "环境变量 {} 不在 QQ_ALLOWED_HOSTS 白名单中，忽略：{}",
                        item.key.to_uppercase(),
                        value.as_str()
                    );
                    continue;
                }
                if value == item.default.to_value() {
                    continue;
                }
                candidates.insert(item.key.to_string(), value);
            }

            if candidates.contains_key("push_queue_max")
                || candidates.contains_key("push_queue_max_per_user")
            {
                let total = effective_int_value(
                    "push_queue_max",
                    &rows,
                    &candidates,
                    DEFAULT_PUSH_QUEUE_MAX,
                );
                let per_user = effective_int_value(
                    "push_queue_max_per_user",
                    &rows,
                    &candidates,
                    DEFAULT_PUSH_QUEUE_MAX_PER_USER,
                );
                if let Err(message) = crate::config::validate_queue_limits(total, per_user) {
                    tracing::warn!("环境变量中的推送队列上限组合非法，忽略并回退默认值：{message}");
                    candidates.remove("push_queue_max");
                    candidates.remove("push_queue_max_per_user");
                }
            }

            if candidates.contains_key(WECHAT_LIMIT) || candidates.contains_key(WECHAT_REMINDER) {
                let effective =
                    |key| effective_int_value(key, &rows, &candidates, self.int_value(key));
                if let Err(message) =
                    validate_wechat_quota(effective(WECHAT_LIMIT), effective(WECHAT_REMINDER))
                {
                    tracing::warn!("环境变量中的微信额度组合非法，忽略：{message}");
                    candidates.remove(WECHAT_LIMIT);
                    candidates.remove(WECHAT_REMINDER);
                }
            }

            for (key, value) in candidates {
                let Some(item) = spec(&key) else {
                    continue;
                };
                let stored = serialize_value(item, &value, self.secret_key.as_deref());
                let now = Utc::now().naive_utc();
                sqlx::query(
                    "INSERT IGNORE INTO system_settings (`key`, `value`, `created_at`, `updated_at`) \
                     VALUES (?, ?, ?, ?)",
                )
                .bind(&key)
                .bind(stored)
                .bind(now)
                .bind(now)
                .execute(pool)
                .await?;
                self.values.insert(key.clone(), value);
                self.sources.insert(key, SettingSource::Environment);
            }
        }

        for item in CATALOG.iter() {
            let Some(raw) = rows.get(item.key) else {
                continue;
            };
            let raw = if item.secret {
                match decrypt_secret(raw, self.secret_key.as_deref()) {
                    Ok(value) => value,
                    Err(err) => {
                        tracing::warn!(key = item.key, error = %err, "系统设置解密失败");
                        String::new()
                    }
                }
            } else {
                raw.clone()
            };
            match coerce_text(item, &raw) {
                Ok(value)
                    if item.key == "qq_host"
                        && !qq::host_allowed(value.as_str(), qq_allowed_hosts) =>
                {
                    tracing::warn!(
                        key = item.key,
                        value = value.as_str(),
                        "系统设置的 QQ 主机不在 QQ_ALLOWED_HOSTS 白名单中，改用默认值"
                    );
                    self.sources
                        .insert(item.key.to_string(), SettingSource::Database);
                }
                Ok(value) if is_strict_load_key(item.key) => {
                    match normalize_semantic_value(item, value) {
                        Ok(value) => {
                            self.values.insert(item.key.to_string(), value);
                            self.sources
                                .insert(item.key.to_string(), SettingSource::Database);
                        }
                        Err(message) => {
                            tracing::warn!(
                                key = item.key,
                                error = %message,
                                "系统设置的值非法，改用默认值"
                            );
                            // 规格要求库中存在的 key 来源仍记为 database，即使值非法被忽略。
                            self.sources
                                .insert(item.key.to_string(), SettingSource::Database);
                        }
                    }
                }
                Ok(value) => {
                    self.values.insert(item.key.to_string(), value);
                    self.sources
                        .insert(item.key.to_string(), SettingSource::Database);
                }
                Err(message) => {
                    tracing::warn!(
                        key = item.key,
                        error = %message,
                        "系统设置的值非法，改用默认值"
                    );
                    // 规格要求库中存在的 key 来源仍记为 database，即使值非法被忽略。
                    self.sources
                        .insert(item.key.to_string(), SettingSource::Database);
                }
            }
        }

        // 数据库加载后的队列上限校验：非法组合（含与环境变量混合后）告警并回退默认值，
        // 来源按各自加载结果保留。
        let total = self
            .values
            .get("push_queue_max")
            .map(SettingValue::as_i64)
            .unwrap_or(DEFAULT_PUSH_QUEUE_MAX);
        let per_user = self
            .values
            .get("push_queue_max_per_user")
            .map(SettingValue::as_i64)
            .unwrap_or(DEFAULT_PUSH_QUEUE_MAX_PER_USER);
        if let Err(message) = crate::config::validate_queue_limits(total, per_user) {
            tracing::warn!("推送队列上限组合非法，回退默认值：{message}");
            self.values.insert(
                "push_queue_max".to_string(),
                SettingValue::Int(DEFAULT_PUSH_QUEUE_MAX),
            );
            self.values.insert(
                "push_queue_max_per_user".to_string(),
                SettingValue::Int(DEFAULT_PUSH_QUEUE_MAX_PER_USER),
            );
        }

        self.normalize_loaded_quota();

        if import_env
            && self
                .sources
                .values()
                .any(|source| *source == SettingSource::Environment)
        {
            tracing::info!("已将环境变量中的非默认系统设置导入数据库");
        }
        Ok(())
    }

    /// 校验管理端提交的改动，返回可写入数据库的值。
    pub fn validate(
        &self,
        changes: &serde_json::Map<String, Value>,
    ) -> Result<BTreeMap<String, SettingValue>, AppError> {
        let unknown: Vec<&str> = changes
            .keys()
            .filter(|key| spec(key).is_none())
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            return Err(AppError::bad_request(format!(
                "未知设置项：{}",
                unknown.join(", ")
            )));
        }

        let mut values = BTreeMap::new();
        for (key, raw) in changes {
            let Some(item) = spec(key) else {
                continue;
            };
            let value = coerce_json(item, raw).map_err(AppError::bad_request)?;
            // 敏感项留空表示保持原值，避免页面回显导致误清空
            if item.secret && value.as_str().is_empty() {
                continue;
            }
            let value = normalize_semantic_value(item, value).map_err(AppError::bad_request)?;
            values.insert(key.clone(), value);
        }
        if values.contains_key(WECHAT_LIMIT) || values.contains_key(WECHAT_REMINDER) {
            let effective = |key| {
                values
                    .get(key)
                    .map_or_else(|| self.int_value(key), SettingValue::as_i64)
            };
            let limit = effective(WECHAT_LIMIT);
            let reminder = effective(WECHAT_REMINDER);
            validate_wechat_quota(limit, reminder).map_err(AppError::bad_request)?;
            if self.quota_needs_repair {
                values.insert(WECHAT_LIMIT.into(), SettingValue::Int(limit));
                values.insert(WECHAT_REMINDER.into(), SettingValue::Int(reminder));
            }
        }
        if values.contains_key("push_queue_max") || values.contains_key("push_queue_max_per_user") {
            let total = values
                .get("push_queue_max")
                .or_else(|| self.values.get("push_queue_max"))
                .map(SettingValue::as_i64)
                .unwrap_or(DEFAULT_PUSH_QUEUE_MAX);
            let per_user = values
                .get("push_queue_max_per_user")
                .or_else(|| self.values.get("push_queue_max_per_user"))
                .map(SettingValue::as_i64)
                .unwrap_or(DEFAULT_PUSH_QUEUE_MAX_PER_USER);
            crate::config::validate_queue_limits(total, per_user).map_err(AppError::bad_request)?;
        }
        Ok(values)
    }

    /// 把校验过的值整批写进一个事务，任一项失败全部回滚。
    pub async fn persist(
        &self,
        pool: &MySqlPool,
        values: &BTreeMap<String, SettingValue>,
    ) -> Result<(), AppError> {
        let mut tx = pool.begin().await?;
        let now = Utc::now().naive_utc();
        for (key, value) in values {
            let Some(item) = spec(key) else {
                continue;
            };
            let stored = serialize_value(item, value, self.secret_key.as_deref());
            sqlx::query(
                "INSERT INTO system_settings (`key`, `value`, `created_at`, `updated_at`) \
                 VALUES (?, ?, ?, ?) \
                 ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), \
                 `updated_at` = VALUES(`updated_at`)",
            )
            .bind(key)
            .bind(stored)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// 把已持久化的值写入内存缓存。
    pub fn apply(&mut self, values: &BTreeMap<String, SettingValue>) {
        if values.contains_key(WECHAT_LIMIT) && values.contains_key(WECHAT_REMINDER) {
            self.quota_needs_repair = false;
        }
        for (key, value) in values {
            self.values.insert(key.clone(), value.clone());
            self.sources.insert(key.clone(), SettingSource::Database);
        }
    }

    /// 让进程内限速器立即采用新值。
    pub fn apply_side_effects(
        &self,
        limiters: &LimiterRegistry,
        login_limiter: &AttemptLimiter,
        issue_limiter: &IssueLimiter,
    ) {
        limiters.configure(
            self.qq_qps(),
            self.qq_qpm(),
            self.qq_min_interval_duration(),
        );
        login_limiter.configure(
            self.login_max_failures(),
            self.login_ip_max_failures(),
            self.login_window_seconds(),
        );
        issue_limiter.configure(
            self.email_code_ip_hourly_limit(),
            EMAIL_CODE_IP_WINDOW_SECONDS,
        );
    }

    /// 某个设置项的来源。
    pub fn source_of(&self, key: &str) -> SettingSource {
        self.sources
            .get(key)
            .copied()
            .unwrap_or(SettingSource::Default)
    }

    /// 当前全部设置值（只读）。
    pub fn values(&self) -> &BTreeMap<String, SettingValue> {
        &self.values
    }

    /// 取某个设置项的值。
    pub fn get(&self, key: &str) -> Option<&SettingValue> {
        self.values.get(key)
    }

    /// 管理端分组视图。
    pub fn describe_groups(&self) -> Vec<SettingGroup> {
        let mut groups: Vec<SettingGroup> = Vec::new();
        for item in CATALOG.iter() {
            let value = self.value_of(item.key);
            let entry = SettingItem {
                key: item.key.to_string(),
                label: item.label.to_string(),
                description: item.description.to_string(),
                section: item.section.to_string(),
                kind: item.kind,
                value: if item.secret {
                    Value::String(String::new())
                } else {
                    value.to_json()
                },
                default: item.default.to_json(),
                minimum: item.minimum,
                maximum: item.maximum,
                options: item
                    .options
                    .iter()
                    .map(|option| option.to_string())
                    .collect(),
                source: self.source_of(item.key),
                secret: item.secret,
                has_value: if item.secret {
                    Some(!value.as_str().is_empty())
                } else {
                    None
                },
            };
            if let Some(group) = groups.iter_mut().find(|group| group.name == item.group) {
                group.items.push(entry);
            } else {
                groups.push(SettingGroup {
                    name: item.group.to_string(),
                    items: vec![entry],
                });
            }
        }
        groups
    }

    /// 对外访问地址。
    pub fn public_base_url(&self) -> &str {
        self.str_value("public_base_url")
    }

    /// 应用名称。
    pub fn app_name(&self) -> &str {
        self.str_value("app_name")
    }

    /// 统计时区。
    pub fn timezone(&self) -> &str {
        self.str_value("timezone")
    }

    /// 普通请求体上限。
    pub fn max_body_bytes(&self) -> usize {
        self.int_value("max_body_bytes").max(0) as usize
    }

    /// GitHub 请求体上限。
    pub fn github_max_body_bytes(&self) -> usize {
        self.int_value("github_max_body_bytes").max(0) as usize
    }

    /// 是否允许 `?token=`。
    pub fn webhook_allow_query_token(&self) -> bool {
        self.bool_value("webhook_allow_query_token")
    }

    /// 是否信任反向代理转发头。
    pub fn trust_proxy(&self) -> bool {
        self.bool_value("trust_proxy")
    }

    /// 可信代理 CIDR 原始文本。
    pub fn trusted_proxies(&self) -> &str {
        self.str_value("trusted_proxies")
    }

    /// 当前应参与匹配的可信代理 CIDR 列表；关闭信任时返回空列表，
    /// 开启且未配置时使用内置回环与常见私网默认列表。
    pub fn trusted_proxy_cidrs(&self) -> Vec<crate::config::IpCidr> {
        if !self.trust_proxy() {
            return Vec::new();
        }
        let raw = self.trusted_proxies();
        if raw.trim().is_empty() {
            return crate::config::default_trusted_proxy_cidrs();
        }
        crate::config::parse_trusted_proxy_list(raw).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "可信代理列表非法，忽略转发头");
            Vec::new()
        })
    }

    /// 是否允许邀请注册。
    pub fn register_enabled(&self) -> bool {
        self.bool_value("register_enabled")
    }

    /// 会话有效期（小时）。
    pub fn session_ttl_hours(&self) -> i64 {
        self.int_value("session_ttl_hours")
    }

    /// 会话 Cookie 基础名称（不含 `__Host-` 前缀）。
    pub fn cookie_name(&self) -> &str {
        self.str_value("cookie_name")
    }

    /// 是否强制 Cookie 仅限 HTTPS。
    pub fn cookie_secure(&self) -> bool {
        self.bool_value("cookie_secure")
    }

    /// 会话 Cookie 实际是否带 `Secure`：显式开启或对外地址为 https。
    pub fn secure_cookies(&self) -> bool {
        self.cookie_secure()
            || self
                .public_base_url()
                .to_ascii_lowercase()
                .starts_with("https://")
    }

    /// WebAuthn RP ID。
    pub fn rp_id(&self) -> &str {
        self.str_value("rp_id")
    }

    /// WebAuthn 显示名。
    pub fn rp_name(&self) -> &str {
        self.str_value("rp_name")
    }

    /// 是否强制 Passkey 用户验证（UV）。
    pub fn passkey_require_uv(&self) -> bool {
        self.bool_value("passkey_require_uv")
    }

    /// 单账号失败上限。
    pub fn login_max_failures(&self) -> u32 {
        self.int_value("login_max_failures").max(1) as u32
    }

    /// 单 IP 失败上限。
    pub fn login_ip_max_failures(&self) -> u32 {
        self.int_value("login_ip_max_failures").max(1) as u32
    }

    /// 登录失败统计窗口（秒）。
    pub fn login_window_seconds(&self) -> u64 {
        self.int_value("login_window_seconds").max(1) as u64
    }

    /// SMTP 服务器。
    pub fn smtp_host(&self) -> &str {
        self.str_value("smtp_host")
    }

    /// SMTP 端口。
    pub fn smtp_port(&self) -> u16 {
        self.int_value("smtp_port").clamp(1, 65_535) as u16
    }

    /// SMTP 连接方式：`starttls` / `ssl` / `none`。
    pub fn smtp_security(&self) -> &str {
        self.str_value("smtp_security")
    }

    /// SMTP 用户名。
    pub fn smtp_username(&self) -> &str {
        self.str_value("smtp_username")
    }

    /// SMTP 密码（缓存内为明文）。
    pub fn smtp_password(&self) -> &str {
        self.str_value("smtp_password")
    }

    /// 发件人地址。
    pub fn smtp_from(&self) -> &str {
        self.str_value("smtp_from")
    }

    /// SMTP 超时（秒）。
    pub fn smtp_timeout(&self) -> u64 {
        self.int_value("smtp_timeout").max(1) as u64
    }

    /// 邮件是否已配置：需要服务器地址与发件人（或用户名）。
    pub fn smtp_configured(&self) -> bool {
        let sender = if !self.smtp_from().trim().is_empty() {
            self.smtp_from()
        } else {
            self.smtp_username()
        };
        !self.smtp_host().trim().is_empty() && !sender.trim().is_empty()
    }

    /// 验证码有效期（分钟）。
    pub fn email_code_ttl_minutes(&self) -> i64 {
        self.int_value("email_code_ttl_minutes")
    }

    /// 验证码重发间隔（秒）。
    pub fn email_code_resend_seconds(&self) -> u64 {
        self.int_value("email_code_resend_seconds").max(1) as u64
    }

    /// 每小时发码上限。
    pub fn email_code_hourly_limit(&self) -> i64 {
        self.int_value("email_code_hourly_limit")
    }

    /// 单来源每小时发码上限。
    pub fn email_code_ip_hourly_limit(&self) -> u32 {
        self.int_value("email_code_ip_hourly_limit").max(1) as u32
    }

    /// 默认 QQ API 域名。
    pub fn qq_host(&self) -> &str {
        self.str_value("qq_host")
    }

    /// 单机器人 QPS。
    pub fn qq_qps(&self) -> u32 {
        self.int_value("qq_qps").max(1) as u32
    }

    /// 单机器人 QPM。
    pub fn qq_qpm(&self) -> u32 {
        self.int_value("qq_qpm").max(1) as u32
    }

    /// 最小发送间隔（秒）。
    pub fn qq_min_interval(&self) -> f64 {
        let value = self.float_value("qq_min_interval");
        if value.is_finite() && value > 0.0 {
            value
        } else {
            0.0
        }
    }

    /// 最小发送间隔。
    pub fn qq_min_interval_duration(&self) -> Duration {
        Duration::from_secs_f64(self.qq_min_interval())
    }

    /// Markdown 长度上限。
    pub fn markdown_max_len(&self) -> usize {
        self.int_value("markdown_max_len").max(1) as usize
    }

    /// 纯文本长度上限。
    pub fn text_max_len(&self) -> usize {
        self.int_value("text_max_len").max(1) as usize
    }

    /// 推送队列全局积压上限。
    pub fn push_queue_max(&self) -> usize {
        self.int_value("push_queue_max").clamp(
            crate::config::QUEUE_LIMIT_MIN,
            crate::config::QUEUE_LIMIT_MAX,
        ) as usize
    }

    /// 推送队列单用户积压上限。
    pub fn push_queue_max_per_user(&self) -> usize {
        self.int_value("push_queue_max_per_user").clamp(
            crate::config::QUEUE_LIMIT_MIN,
            crate::config::QUEUE_LIMIT_MAX,
        ) as usize
    }

    /// 当前数据保留策略。
    pub fn retention_policy(&self) -> RetentionPolicy {
        let days = |key: &str| {
            self.int_value(key)
                .clamp(0, crate::config::RETENTION_DAYS_MAX) as u32
        };
        RetentionPolicy {
            sessions_days: days("retention_sessions_days"),
            email_codes_days: days("retention_email_codes_days"),
            email_guards_days: days("retention_email_guards_days"),
            audit_days: days("retention_audit_days"),
            push_logs_days: days("retention_push_logs_days"),
            push_preview_days: days("retention_push_preview_days"),
            delivery_notice_days: days("retention_delivery_notice_days"),
            system_alert_days: days("retention_system_alert_days"),
            wechat_pending_days: days("retention_wechat_pending_days"),
            interval_hours: self.int_value("retention_interval_hours").clamp(
                crate::config::RETENTION_INTERVAL_HOURS_MIN,
                crate::config::RETENTION_INTERVAL_HOURS_MAX,
            ) as u32,
        }
    }

    /// 微信 iLink 渠道版本。
    pub fn wechat_ilink_channel_version(&self) -> &str {
        self.str_value("wechat_ilink_channel_version")
    }

    /// 单个 `context_token` 的估算出站额度。
    pub fn wechat_context_token_send_limit(&self) -> i32 {
        self.int_value(WECHAT_LIMIT) as i32
    }

    /// 额度提醒所在的成功出站序号。
    pub fn wechat_context_token_reminder_at(&self) -> i32 {
        self.int_value(WECHAT_REMINDER) as i32
    }

    /// 旧库可能仅配置较低的额度。保留原来有效的提醒时机，控制台与发送端共享同一值。
    fn normalize_loaded_quota(&mut self) {
        let limit = self.int_value(WECHAT_LIMIT);
        let reminder = self.int_value(WECHAT_REMINDER);
        self.quota_needs_repair = false;
        if let Err(message) = validate_wechat_quota(limit, reminder) {
            self.quota_needs_repair = true;
            if limit > 1 {
                self.values
                    .insert(WECHAT_REMINDER.into(), SettingValue::Int(limit - 1));
            } else {
                // 额度为 1 时不存在合法的正数提醒序号。
                for key in [WECHAT_LIMIT, WECHAT_REMINDER] {
                    self.values.insert(
                        key.into(),
                        spec(key).expect("微信额度设置").default.to_value(),
                    );
                }
            }
            tracing::warn!(
                limit,
                reminder,
                "微信额度组合非法，已调整运行期设置：{message}"
            );
        }
    }

    /// 重置为默认值（`load` 的第一步）。
    fn reset_to_defaults(&mut self) {
        for item in CATALOG.iter() {
            self.values
                .insert(item.key.to_string(), item.default.to_value());
            self.sources
                .insert(item.key.to_string(), SettingSource::Default);
        }
    }

    fn value_of(&self, key: &str) -> SettingValue {
        self.values
            .get(key)
            .cloned()
            .or_else(|| spec(key).map(|item| item.default.to_value()))
            .unwrap_or_else(|| SettingValue::Str(String::new()))
    }

    fn bool_value(&self, key: &str) -> bool {
        self.values
            .get(key)
            .map(SettingValue::as_bool)
            .unwrap_or(false)
    }

    fn int_value(&self, key: &str) -> i64 {
        self.values.get(key).map(SettingValue::as_i64).unwrap_or(0)
    }

    fn float_value(&self, key: &str) -> f64 {
        self.values
            .get(key)
            .map(SettingValue::as_f64)
            .unwrap_or(0.0)
    }

    fn str_value(&self, key: &str) -> &str {
        match self.values.get(key) {
            Some(SettingValue::Str(value)) => value,
            _ => "",
        }
    }
}

/// 解析布尔文本；无法识别时返回 `None`，供加载路径告警保留默认值。
pub(crate) fn parse_bool_text(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "y" | "t" => Some(true),
        "0" | "false" | "no" | "off" | "n" | "f" => Some(false),
        _ => None,
    }
}

/// 把库内/环境变量字符串转换为声明类型。
fn coerce_text(item: &SettingSpec, raw: &str) -> Result<SettingValue, String> {
    match item.kind {
        SettingKind::Bool => parse_bool_text(raw)
            .map(SettingValue::Bool)
            .ok_or_else(|| format!("「{}」必须是布尔值", item.label)),
        SettingKind::Int => {
            let value = raw
                .trim()
                .parse::<i64>()
                .map_err(|_| format!("「{}」必须是整数", item.label))?;
            check_number_bounds(item, value as f64)?;
            Ok(SettingValue::Int(value))
        }
        SettingKind::Float => {
            let value = raw
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("「{}」必须是数字", item.label))?;
            check_number_bounds(item, value)?;
            Ok(SettingValue::Float(value))
        }
        SettingKind::Str | SettingKind::Select => coerce_string(item, raw),
    }
}

/// 把管理端 JSON 值转换为声明类型。
fn coerce_json(item: &SettingSpec, raw: &Value) -> Result<SettingValue, String> {
    match item.kind {
        SettingKind::Bool => match raw {
            Value::Bool(value) => Ok(SettingValue::Bool(*value)),
            Value::String(value) => parse_bool_text(value)
                .map(SettingValue::Bool)
                .ok_or_else(|| format!("「{}」必须是布尔值", item.label)),
            _ => Err(format!("「{}」必须是布尔值", item.label)),
        },
        SettingKind::Int => {
            let value = match raw {
                Value::Number(number) => number
                    .as_i64()
                    .or_else(|| {
                        let value = number.as_f64()?;
                        (value.is_finite() && value.fract() == 0.0).then_some(value as i64)
                    })
                    .ok_or_else(|| format!("「{}」必须是整数", item.label))?,
                Value::String(text) => text
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| format!("「{}」必须是整数", item.label))?,
                _ => return Err(format!("「{}」必须是数字", item.label)),
            };
            check_number_bounds(item, value as f64)?;
            Ok(SettingValue::Int(value))
        }
        SettingKind::Float => {
            let value = match raw {
                Value::Number(number) => number
                    .as_f64()
                    .ok_or_else(|| format!("「{}」必须是数字", item.label))?,
                Value::String(text) => text
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| format!("「{}」必须是数字", item.label))?,
                _ => return Err(format!("「{}」必须是数字", item.label)),
            };
            check_number_bounds(item, value)?;
            Ok(SettingValue::Float(value))
        }
        SettingKind::Str | SettingKind::Select => match raw {
            Value::String(value) => coerce_string(item, value),
            _ => Err(format!("「{}」必须是文本", item.label)),
        },
    }
}

/// 文本/枚举校验。
fn coerce_string(item: &SettingSpec, raw: &str) -> Result<SettingValue, String> {
    // 密码可能以空格开头或结尾，静默 trim 会让入库值与用户输入不一致；其余文本项去掉首尾空白。
    let value = if item.secret { raw } else { raw.trim() };
    if value.chars().count() > item.max_length {
        return Err(format!(
            "「{}」不能超过 {} 个字符",
            item.label, item.max_length
        ));
    }
    if item.kind == SettingKind::Select && !item.options.contains(&value) {
        return Err(format!("「{}」取值非法", item.label));
    }
    if item.key == "qq_host" {
        if value.is_empty() {
            return Err(format!("「{}」不能为空", item.label));
        }
        let canonical =
            qq::canonical_host(value).map_err(|err| format!("「{}」{err}", item.label))?;
        return Ok(SettingValue::Str(canonical));
    }
    Ok(SettingValue::Str(value.to_string()))
}

/// 语义校验：管理端新提交值与环境变量导入共用。
///
/// 刻意不放进 `coerce_string`：那个函数同时用于加载库内既有值，
/// 老部署里已经存下的非法值只应告警，不能因为升级就悄悄退回默认值
/// （退回空地址会让通行密钥与 OAuth 直接不可用）。
fn validate_semantics(item: &SettingSpec, value: &SettingValue) -> Result<(), String> {
    let raw = value.as_str();
    match item.key {
        "app_name" => validate_app_name(raw),
        "cookie_name" => validate_cookie_name(raw),
        "trusted_proxies" => crate::config::parse_trusted_proxy_list(raw)
            .map(|_| ())
            .map_err(|message| format!("「{}」{message}", item.label)),
        "public_base_url" if !raw.is_empty() => validate_public_base_url(raw),
        "wechat_ilink_channel_version" if !raw.is_empty() && !is_strict_channel_version(raw) => {
            Err(format!("「{}」必须是三段数字版本，例如 2.4.10", item.label))
        }
        "timezone" if !raw.is_empty() && !is_known_timezone(raw) => Err(format!(
            "「{}」不是可识别的时区，例如 Asia/Shanghai",
            item.label
        )),
        "retention_interval_hours" => {
            crate::config::validate_retention_interval_hours(value.as_i64())
        }
        key if key.starts_with("retention_") => {
            crate::config::validate_retention_days(value.as_i64())
        }
        _ => Ok(()),
    }
}

/// 语义校验并规范化：`trusted_proxies` 规范为去空白后逗号连接的列表。
fn normalize_semantic_value(
    item: &SettingSpec,
    value: SettingValue,
) -> Result<SettingValue, String> {
    validate_semantics(item, &value)?;
    if item.key != "trusted_proxies" {
        return Ok(value);
    }
    let raw = value.as_str().trim();
    if raw.is_empty() {
        return Ok(SettingValue::Str(String::new()));
    }
    let normalized = raw.split(',').map(str::trim).collect::<Vec<_>>().join(",");
    Ok(SettingValue::Str(normalized))
}

/// 数据库加载时对迁入字段执行语义校验与规范化，其余旧字段保持宽松兼容。
fn is_strict_load_key(key: &str) -> bool {
    matches!(key, "app_name" | "cookie_name" | "trusted_proxies")
}

fn validate_wechat_quota(limit: i64, reminder: i64) -> Result<(), &'static str> {
    if reminder >= limit {
        return Err("「额度提醒时机」必须小于「context_token 推送额度」");
    }
    Ok(())
}

/// 计算候选环境变量与库中已有值合并后的整数设置。
fn effective_int_value(
    key: &str,
    rows: &BTreeMap<String, String>,
    candidates: &BTreeMap<String, SettingValue>,
    default: i64,
) -> i64 {
    if let Some(value) = candidates.get(key) {
        return value.as_i64();
    }
    if let Some(raw) = rows.get(key)
        && let Some(item) = spec(key)
        && let Ok(SettingValue::Int(value)) = coerce_text(item, raw)
    {
        return value;
    }
    default
}

/// 应用名称去除首尾空白后不能为空；长度由 `coerce_string` 限制。
fn validate_app_name(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err("「应用名称」不能为空".to_string());
    }
    Ok(())
}

/// 会话 Cookie 名：1..64 位 RFC 6265 token 字符，禁止 `__Host-`/`__Secure-` 前缀。
fn validate_cookie_name(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("「会话 Cookie 名称」不能为空".to_string());
    }
    if raw.chars().count() > 64 {
        return Err("「会话 Cookie 名称」不能超过 64 个字符".to_string());
    }
    if !raw.bytes().all(is_cookie_token_byte) {
        return Err(
            "「会话 Cookie 名称」只能包含 RFC 6265 token 字符，不能含空白、分号等分隔符"
                .to_string(),
        );
    }
    if raw.starts_with("__Host-") || raw.starts_with("__Secure-") {
        return Err("「会话 Cookie 名称」不能以 __Host- 或 __Secure- 开头".to_string());
    }
    Ok(())
}

fn is_cookie_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// 渠道版本必须是三段数字，允许 `v`/`V` 前缀与首尾空白，不接受后缀。
fn is_strict_channel_version(raw: &str) -> bool {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let mut parts = body.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [major, minor, patch]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && ChannelVersion::parse(trimmed).is_some()
}

/// 对外访问地址只接受 `scheme://host[:port]`。
///
/// 该值参与 WebAuthn origin 比对与 OAuth 回调拼接：带上路径会让浏览器断言
/// 永远无法匹配（origin 不含路径），也让回调地址偏离注册值。尾部单个 `/`
/// 允许保留（读取处统一去尾斜杠），其余路径、查询串与锚点一律拒绝。
fn validate_public_base_url(value: &str) -> Result<(), String> {
    let label = "对外访问地址";
    let parsed = url::Url::parse(value)
        .map_err(|_| format!("「{label}」必须是形如 https://example.com 的完整地址"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!("「{label}」必须是 http(s) 地址且包含主机名"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("「{label}」不能包含用户信息"));
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(format!("「{label}」不能包含路径，只填协议与主机名"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!("「{label}」不能包含查询参数或锚点"));
    }
    Ok(())
}

/// 时区是否可被统计口径识别。
///
/// 与后台统计解析 tzdata 的判断保持一致：空串、UTC 别名由调用方处理，
/// 其余必须能在系统 zoneinfo 里找到。缺少 tzdata 的开发机不做可用性判断。
fn is_known_timezone(value: &str) -> bool {
    if value.eq_ignore_ascii_case("UTC")
        || value.eq_ignore_ascii_case("Etc/UTC")
        || value.eq_ignore_ascii_case("GMT")
        || value == "Z"
    {
        return true;
    }
    let valid_name = !value.is_empty()
        && !value.starts_with('/')
        && !value.contains("..")
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '/' | '_' | '-' | '+' | '.'));
    if !valid_name {
        return false;
    }
    let roots = ["/usr/share/zoneinfo", "/usr/lib/zoneinfo", "/etc/zoneinfo"];
    let installed = roots
        .iter()
        .any(|root| std::path::Path::new(root).join("UTC").is_file());
    if !installed {
        return true;
    }
    roots
        .iter()
        .any(|root| std::path::Path::new(root).join(value).is_file())
}

/// 数值上下限校验。
fn check_number_bounds(item: &SettingSpec, value: f64) -> Result<(), String> {
    if value.is_nan() {
        return Err(format!("「{}」必须是数字", item.label));
    }
    if let Some(minimum) = item.minimum
        && value < minimum
    {
        return Err(format!("「{}」不能小于 {minimum}", item.label));
    }
    if let Some(maximum) = item.maximum
        && value > maximum
    {
        return Err(format!("「{}」不能大于 {maximum}", item.label));
    }
    Ok(())
}

/// 把值序列化为库内字符串（敏感项加密）。
fn serialize_value(item: &SettingSpec, value: &SettingValue, secret_key: Option<&str>) -> String {
    if item.secret {
        return encrypt_secret(value.as_str(), secret_key);
    }
    match value {
        SettingValue::Bool(value) => {
            if *value {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        SettingValue::Int(value) => value.to_string(),
        SettingValue::Float(value) => value.to_string(),
        SettingValue::Str(value) => value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_base_url_accepts_origin_only() {
        for value in [
            "https://example.com",
            "https://example.com/",
            "http://localhost:3000",
            "https://push.example.com:8443/",
        ] {
            assert!(validate_public_base_url(value).is_ok(), "{value}");
        }
    }

    #[test]
    fn public_base_url_rejects_path_and_oddities() {
        for value in [
            "https://example.com/app",
            "https://example.com/app/",
            "https://example.com/?a=1",
            "https://example.com/#x",
            "https://example.com?",
            "https://example.com#",
            "https://user:pw@example.com",
            "ftp://example.com",
            "example.com",
            "https://",
        ] {
            assert!(validate_public_base_url(value).is_err(), "{value}");
        }
    }

    fn validate_json(
        settings: &RuntimeSettings,
        raw: &str,
    ) -> Result<BTreeMap<String, SettingValue>, AppError> {
        let value: Value = serde_json::from_str(raw).unwrap();
        settings.validate(value.as_object().unwrap())
    }

    #[test]
    fn admin_writes_reject_bad_values() {
        let settings = RuntimeSettings::new(None);
        assert!(
            validate_json(
                &settings,
                r#"{"public_base_url": "https://example.com/app"}"#
            )
            .is_err()
        );
        assert!(validate_json(&settings, r#"{"timezone": "Mars/Olympus"}"#).is_err());
        assert!(validate_json(&settings, r#"{"wechat_ilink_channel_version": "2.4"}"#).is_err());
        assert!(validate_json(&settings, r#"{"wechat_ilink_channel_version": "v2.4.10"}"#).is_ok());
        assert!(validate_json(&settings, r#"{"wechat_ilink_channel_version": "V2.5.1"}"#).is_ok());
        for invalid in [
            "3.0.1/hermes-1.2.0",
            "v3.0.1-rc.1",
            "2.4.10.1",
            "2.4.x",
            "256.0.1",
        ] {
            let body = format!(r#"{{"wechat_ilink_channel_version": "{invalid}"}}"#);
            assert!(validate_json(&settings, &body).is_err(), "{invalid}");
        }
        assert!(validate_json(&settings, r#"{"register_enabled": "maybe"}"#).is_err());
        assert!(
            validate_json(
                &settings,
                r#"{"public_base_url": "https://example.com", "timezone": "Asia/Shanghai"}"#
            )
            .is_ok()
        );
        // 清空是合法操作：留空表示按请求头推导 / 跟随容器时区。
        assert!(validate_json(&settings, r#"{"public_base_url": "", "timezone": ""}"#).is_ok());
    }

    #[test]
    fn wechat_channel_version_updates_immediately_after_apply() {
        let mut settings = RuntimeSettings::new(None);
        assert_eq!(settings.wechat_ilink_channel_version(), "2.4.10");

        let values = validate_json(&settings, r#"{"wechat_ilink_channel_version": "2.5.1"}"#)
            .expect("合法渠道版本");
        settings.apply(&values);
        assert_eq!(settings.wechat_ilink_channel_version(), "2.5.1");
    }

    #[test]
    fn invalid_stored_quota_uses_one_snapshot_and_repairs_on_edit() {
        let mut settings = RuntimeSettings::new(None);
        settings
            .values
            .insert(WECHAT_LIMIT.into(), SettingValue::Int(5));
        settings.normalize_loaded_quota();
        assert_eq!(settings.wechat_context_token_send_limit(), 5);
        assert_eq!(settings.wechat_context_token_reminder_at(), 4);
        let reminder = settings
            .describe_groups()
            .into_iter()
            .flat_map(|group| group.items)
            .find(|item| item.key == WECHAT_REMINDER)
            .unwrap();
        assert_eq!(reminder.value, Value::from(4));
        let unrelated = validate_json(&settings, r#"{"app_name":"demo"}"#).unwrap();
        assert_eq!(unrelated.len(), 1);
        settings.apply(&unrelated);
        let edit = validate_json(&settings, r#"{"wechat_context_token_send_limit": 8}"#).unwrap();
        assert_eq!(edit[WECHAT_REMINDER], SettingValue::Int(4));
        settings.apply(&edit);
        assert_eq!(
            validate_json(&settings, r#"{"wechat_context_token_send_limit": 9}"#)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn quota_of_one_has_no_valid_reminder() {
        let mut settings = RuntimeSettings::new(None);
        assert!(
            validate_json(
                &settings,
                r#"{"wechat_context_token_send_limit": 1, "wechat_context_token_reminder_at": 1}"#,
            )
            .is_err()
        );
        settings
            .values
            .insert(WECHAT_LIMIT.into(), SettingValue::Int(1));
        settings.normalize_loaded_quota();
        assert_eq!(settings.wechat_context_token_send_limit(), 10);
        assert_eq!(settings.wechat_context_token_reminder_at(), 9);
        let edit = validate_json(&settings, r#"{"wechat_context_token_reminder_at": 1}"#).unwrap();
        assert_eq!(edit[WECHAT_LIMIT], SettingValue::Int(10));
        assert_eq!(edit[WECHAT_REMINDER], SettingValue::Int(1));
    }

    #[test]
    fn wechat_context_quota_settings_default_validate_and_apply() {
        let mut settings = RuntimeSettings::new(None);
        assert_eq!(settings.wechat_context_token_send_limit(), 10);
        assert_eq!(settings.wechat_context_token_reminder_at(), 9);

        let values = validate_json(
            &settings,
            r#"{"wechat_context_token_send_limit": 12, "wechat_context_token_reminder_at": 11}"#,
        )
        .unwrap();
        settings.apply(&values);
        assert_eq!(settings.wechat_context_token_send_limit(), 12);
        assert_eq!(settings.wechat_context_token_reminder_at(), 11);

        assert!(
            validate_json(
                &settings,
                r#"{"wechat_context_token_send_limit": 10, "wechat_context_token_reminder_at": 10}"#
            )
            .is_err()
        );

        // 单字段更新也必须与当前另一字段交叉校验。
        let defaults = RuntimeSettings::new(None);
        assert!(
            validate_json(&defaults, r#"{"wechat_context_token_send_limit": 9}"#).is_err(),
            "只改 send_limit 为 9 会与默认 reminder_at=9 冲突"
        );
        assert!(
            validate_json(&defaults, r#"{"wechat_context_token_reminder_at": 10}"#).is_err(),
            "只改 reminder_at 为 10 会与默认 send_limit=10 冲突"
        );
        assert!(validate_json(&defaults, r#"{"wechat_context_token_send_limit": 11}"#).is_ok());

        let values =
            validate_json(&settings, r#"{"wechat_context_token_send_limit": 15}"#).unwrap();
        let mut forward = settings.clone();
        forward.apply(&values);
        assert!(
            validate_json(&forward, r#"{"wechat_context_token_reminder_at": 15}"#).is_err(),
            "reminder_at 必须严格小于当前 send_limit"
        );
        let values =
            validate_json(&forward, r#"{"wechat_context_token_reminder_at": 14}"#).unwrap();
        forward.apply(&values);
        assert_eq!(forward.wechat_context_token_send_limit(), 15);
        assert_eq!(forward.wechat_context_token_reminder_at(), 14);

        let values = validate_json(&forward, r#"{"wechat_context_token_send_limit": 14}"#);
        assert!(
            values.is_err(),
            "只改 send_limit 为 14 会与当前 reminder_at=14 冲突"
        );
        assert!(validate_json(&forward, r#"{"wechat_context_token_send_limit": 15}"#).is_ok());
    }

    #[test]
    fn boolean_text_accepts_common_truthy_and_falsy_spellings() {
        for raw in ["1", "true", "TRUE", "yes", "on", "y", "t", " true "] {
            assert_eq!(parse_bool_text(raw), Some(true), "{raw}");
        }
        for raw in ["0", "false", "FALSE", "no", "off", "n", "f", " false "] {
            assert_eq!(parse_bool_text(raw), Some(false), "{raw}");
        }
        for raw in ["", "2", "maybe", "enabled"] {
            assert_eq!(parse_bool_text(raw), None, "{raw}");
        }
        let item = spec("passkey_require_uv").unwrap();
        assert!(coerce_text(item, "maybe").is_err());
        assert_eq!(item.default.to_value(), SettingValue::Bool(true));
        assert_eq!(coerce_text(item, "no").unwrap(), SettingValue::Bool(false));
    }

    #[test]
    fn catalog_public_base_url_description_mentions_relative_fallback() {
        let item = spec("public_base_url").unwrap();
        assert!(item.description.contains("相对路径"));
        assert!(!item.description.contains("Host 推导"));
    }

    #[test]
    fn stored_values_stay_lenient() {
        // 老部署库里可能已有带路径的地址；加载只告警，不能因升级被重置成空值。
        let item = spec("public_base_url").unwrap();
        assert!(coerce_text(item, "https://example.com/app").is_ok());
        let item = spec("timezone").unwrap();
        assert!(coerce_text(item, "Mars/Olympus").is_ok());
    }

    #[test]
    fn secrets_keep_surrounding_spaces() {
        let item = spec("smtp_password").unwrap();
        assert_eq!(
            coerce_json(item, &Value::String("  pass  ".to_string()))
                .unwrap()
                .as_str(),
            "  pass  "
        );
        let item = spec("smtp_host").unwrap();
        assert_eq!(
            coerce_json(item, &Value::String(" smtp.example.com ".to_string()))
                .unwrap()
                .as_str(),
            "smtp.example.com"
        );
    }

    #[test]
    fn timezone_aliases_and_unsafe_names() {
        for value in ["UTC", "Etc/UTC", "GMT", "Z"] {
            assert!(is_known_timezone(value), "{value}");
        }
        for value in [
            "../etc/passwd",
            "/etc/passwd",
            "Asia/Shang hai",
            "Asia/..",
            "",
        ] {
            assert!(!is_known_timezone(value), "{value}");
        }
    }

    #[test]
    fn catalog_has_50_unique_keys_and_expected_group_counts() {
        assert_eq!(CATALOG.len(), 50);
        let mut keys = std::collections::BTreeSet::new();
        for item in CATALOG.iter() {
            assert!(keys.insert(item.key), "重复设置键：{}", item.key);
        }
        let expected = [
            (GROUP_SITE, 6usize),
            (GROUP_NETWORK, 2),
            (GROUP_ACCOUNT, 10),
            (GROUP_MAIL, 11),
            (GROUP_QQ, 6),
            (GROUP_WECHAT, 3),
            (GROUP_QUEUE, 2),
            (GROUP_RETENTION, 10),
        ];
        for &(group, count) in &expected {
            assert_eq!(
                CATALOG.iter().filter(|item| item.group == group).count(),
                count,
                "分组数量不匹配：{group}"
            );
        }
        assert_eq!(
            CATALOG
                .iter()
                .map(|item| item.group)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            expected.len()
        );
        // 目录顺序即分组顺序：同一分组的设置必须连续出现。
        let ordered: Vec<&str> =
            CATALOG
                .iter()
                .map(|item| item.group)
                .fold(Vec::new(), |mut groups, group| {
                    if groups.last().copied() != Some(group) {
                        groups.push(group);
                    }
                    groups
                });
        assert_eq!(
            ordered,
            expected.iter().map(|(group, _)| *group).collect::<Vec<_>>()
        );
    }

    #[test]
    fn migrated_catalog_defaults_sections_and_sensitive_items() {
        let settings = RuntimeSettings::new(None);
        assert_eq!(settings.app_name(), DEFAULT_APP_NAME);
        assert_eq!(settings.cookie_name(), DEFAULT_COOKIE_NAME);
        assert!(!settings.trust_proxy());
        assert_eq!(settings.trusted_proxies(), "");
        assert!(settings.trusted_proxy_cidrs().is_empty());
        assert_eq!(settings.push_queue_max(), 200);
        assert_eq!(settings.push_queue_max_per_user(), 20);
        let policy = settings.retention_policy();
        let defaults = RetentionPolicy::default();
        assert_eq!(policy.sessions_days, defaults.sessions_days);
        assert_eq!(policy.email_codes_days, defaults.email_codes_days);
        assert_eq!(policy.email_guards_days, defaults.email_guards_days);
        assert_eq!(policy.audit_days, defaults.audit_days);
        assert_eq!(policy.push_logs_days, defaults.push_logs_days);
        assert_eq!(policy.push_preview_days, defaults.push_preview_days);
        assert_eq!(policy.delivery_notice_days, defaults.delivery_notice_days);
        assert_eq!(policy.system_alert_days, defaults.system_alert_days);
        assert_eq!(policy.wechat_pending_days, defaults.wechat_pending_days);
        assert_eq!(policy.interval_hours, defaults.interval_hours);

        assert_eq!(spec("app_name").unwrap().section, "");
        assert_eq!(spec("smtp_host").unwrap().section, SECTION_SMTP);
        assert_eq!(spec("smtp_timeout").unwrap().section, SECTION_SMTP);
        assert_eq!(
            spec("email_code_ttl_minutes").unwrap().section,
            SECTION_EMAIL_CODES
        );
        assert_eq!(
            spec("email_code_ip_hourly_limit").unwrap().section,
            SECTION_EMAIL_CODES
        );
        assert_eq!(
            spec("retention_interval_hours").unwrap().section,
            SECTION_RETENTION_INTERVAL
        );
        assert_eq!(
            spec("retention_sessions_days").unwrap().section,
            SECTION_RETENTION_DAYS
        );
        assert_eq!(
            spec("retention_wechat_pending_days").unwrap().section,
            SECTION_RETENTION_DAYS
        );

        let secrets: Vec<&str> = CATALOG
            .iter()
            .filter(|item| item.secret)
            .map(|item| item.key)
            .collect();
        assert_eq!(secrets, vec!["smtp_password"]);

        let groups = settings.describe_groups();
        assert_eq!(groups.len(), 8);
        let mail = groups
            .iter()
            .find(|group| group.name == GROUP_MAIL)
            .expect("缺少邮件服务分组");
        assert_eq!(mail.items.len(), 11);
        assert!(mail.items.iter().any(|item| item.section == SECTION_SMTP));
        assert!(
            mail.items
                .iter()
                .any(|item| item.section == SECTION_EMAIL_CODES)
        );
        let retention = groups
            .iter()
            .find(|group| group.name == GROUP_RETENTION)
            .expect("缺少数据保留分组");
        assert_eq!(retention.items.len(), 10);
        assert_eq!(retention.items[0].section, SECTION_RETENTION_INTERVAL);
        assert!(
            retention.items[1..]
                .iter()
                .all(|item| item.section == SECTION_RETENTION_DAYS)
        );
    }

    #[test]
    fn migrated_settings_validate_semantics_and_normalize() {
        let mut settings = RuntimeSettings::new(None);

        for invalid in ["", "   ", &"x".repeat(65)] {
            let body = serde_json::json!({"app_name": invalid});
            assert!(
                settings.validate(body.as_object().unwrap()).is_err(),
                "app_name={invalid:?}"
            );
        }
        let values = validate_json(&settings, r#"{"app_name": "  我的推送台  "}"#).unwrap();
        assert_eq!(values["app_name"].as_str(), "我的推送台");

        for invalid in [
            "",
            "   ",
            "bad name",
            "sid;evil",
            "会话",
            "__Host-sid",
            "__Secure-sid",
            &"x".repeat(65),
        ] {
            let body = serde_json::json!({"cookie_name": invalid});
            assert!(
                settings.validate(body.as_object().unwrap()).is_err(),
                "cookie_name={invalid:?}"
            );
        }
        for valid in ["sid", "qbot_sid", "Abc-_.123", "a!#$%&'*+^`|~"] {
            let body = serde_json::json!({"cookie_name": valid});
            assert!(
                settings.validate(body.as_object().unwrap()).is_ok(),
                "cookie_name={valid}"
            );
        }

        for invalid in ["bad", "127.0.0.1,,10.0.0.0/8", "127.0.0.1/33"] {
            let body = serde_json::json!({"trusted_proxies": invalid});
            assert!(
                settings.validate(body.as_object().unwrap()).is_err(),
                "trusted_proxies={invalid}"
            );
        }
        let values = validate_json(
            &settings,
            r#"{"trust_proxy": false, "trusted_proxies": " 127.0.0.1 , 10.0.0.0/8 "}"#,
        )
        .unwrap();
        assert_eq!(values["trusted_proxies"].as_str(), "127.0.0.1,10.0.0.0/8");
        settings.apply(&values);
        assert!(!settings.trust_proxy());
        assert!(settings.trusted_proxy_cidrs().is_empty());
        assert_eq!(settings.trusted_proxies(), "127.0.0.1,10.0.0.0/8");

        // 启用信任且列表为空时使用回环与常见私网默认列表。
        let values =
            validate_json(&settings, r#"{"trust_proxy": true, "trusted_proxies": ""}"#).unwrap();
        settings.apply(&values);
        let defaults = settings.trusted_proxy_cidrs();
        assert_eq!(defaults.len(), 6);
        assert!(
            defaults
                .iter()
                .any(|cidr| cidr.contains("127.0.0.1".parse().unwrap()))
        );
        assert!(
            settings
                .trusted_proxy_cidrs()
                .iter()
                .any(|cidr| cidr.contains("10.1.2.3".parse().unwrap()))
        );

        let values = validate_json(&settings, r#"{"trusted_proxies": "192.168.1.0/24"}"#).unwrap();
        settings.apply(&values);
        assert_eq!(settings.trusted_proxy_cidrs().len(), 1);
    }

    #[test]
    fn retention_and_queue_ranges_validate_and_apply() {
        let mut settings = RuntimeSettings::new(None);
        for (key, invalid) in [
            ("retention_sessions_days", -1),
            ("retention_audit_days", 36_501),
            ("retention_interval_hours", 0),
            ("retention_interval_hours", 8_761),
        ] {
            let body = serde_json::json!({ key: invalid });
            assert!(
                settings.validate(body.as_object().unwrap()).is_err(),
                "{key}={invalid}"
            );
        }
        assert!(validate_json(&settings, r#"{"retention_sessions_days": 0}"#).is_ok());
        assert!(validate_json(&settings, r#"{"retention_audit_days": 36500}"#).is_ok());
        assert!(validate_json(&settings, r#"{"retention_interval_hours": 8760}"#).is_ok());
        let values = validate_json(
            &settings,
            r#"{"retention_sessions_days": 0, "retention_audit_days": 90, "retention_interval_hours": 1}"#,
        )
        .unwrap();
        settings.apply(&values);
        let policy = settings.retention_policy();
        assert_eq!(policy.sessions_days, 0);
        assert_eq!(policy.audit_days, 90);
        assert_eq!(policy.interval_hours, 1);

        for (total, per_user) in [(0, 1), (1, 0), (10, 11), (1_000_001, 1), (10, 1_000_001)] {
            let body = serde_json::json!({
                "push_queue_max": total,
                "push_queue_max_per_user": per_user,
            });
            assert!(
                settings.validate(body.as_object().unwrap()).is_err(),
                "total={total} per_user={per_user}"
            );
        }
        // 只改一项时与当前缓存值联合校验。
        assert!(
            validate_json(&settings, r#"{"push_queue_max_per_user": 201}"#).is_err(),
            "默认全局上限 200 时单用户 201 非法"
        );
        assert!(
            validate_json(&settings, r#"{"push_queue_max": 10}"#).is_err(),
            "默认单用户上限 20 时全局 10 非法"
        );
        let values = validate_json(
            &settings,
            r#"{"push_queue_max": 10, "push_queue_max_per_user": 5}"#,
        )
        .unwrap();
        settings.apply(&values);
        assert_eq!(settings.push_queue_max(), 10);
        assert_eq!(settings.push_queue_max_per_user(), 5);
        assert!(validate_json(&settings, r#"{"push_queue_max_per_user": 11}"#).is_err());
        assert!(validate_json(&settings, r#"{"push_queue_max": 4}"#).is_err());
        assert!(validate_json(&settings, r#"{"push_queue_max": 5}"#).is_ok());
        assert!(validate_json(&settings, r#"{"push_queue_max_per_user": 10}"#).is_ok());
    }

    #[test]
    fn wechat_settings_catalog_defaults_bounds_and_version_length() {
        let version = spec("wechat_ilink_channel_version").unwrap();
        assert_eq!(version.kind, SettingKind::Str);
        assert_eq!(version.default, SettingDefault::Str("2.4.10"));
        assert_eq!(version.max_length, 32);

        let limit = spec("wechat_context_token_send_limit").unwrap();
        assert_eq!(limit.default, SettingDefault::Int(10));
        assert_eq!(limit.minimum, Some(1.0));
        assert_eq!(limit.maximum, Some(100.0));

        let reminder = spec("wechat_context_token_reminder_at").unwrap();
        assert_eq!(reminder.default, SettingDefault::Int(9));
        assert_eq!(reminder.minimum, Some(1.0));
        assert_eq!(reminder.maximum, Some(100.0));
    }

    #[test]
    fn wechat_channel_version_length_boundary_and_empty_values() {
        let settings = RuntimeSettings::new(None);
        let boundary = "0000000002.0000000004.0000000010";
        assert_eq!(boundary.chars().count(), 32);
        assert!(
            validate_json(
                &settings,
                &format!(r#"{{"wechat_ilink_channel_version":"{boundary}"}}"#)
            )
            .is_ok()
        );

        let too_long = format!("{boundary}0");
        assert_eq!(too_long.chars().count(), 33);
        let err = validate_json(
            &settings,
            &format!(r#"{{"wechat_ilink_channel_version":"{too_long}"}}"#),
        )
        .unwrap_err();
        assert!(err.detail().contains("不能超过 32"), "{}", err.detail());

        for raw in ["", "   "] {
            let values = validate_json(
                &settings,
                &format!(r#"{{"wechat_ilink_channel_version":"{raw}"}}"#),
            )
            .expect("空白或空渠道版本允许清空");
            assert_eq!(
                values.get("wechat_ilink_channel_version").unwrap().as_str(),
                ""
            );
        }
    }
}
