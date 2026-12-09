//! 数据库行结构体（`sqlx::FromRow`）。
//!
//! 时间列统一用 `chrono::NaiveDateTime`：MySQL `DATETIME` 无时区，按 UTC 解释。

use chrono::NaiveDateTime;
use serde_json::Value;

/// 角色与状态取值（数据库枚举字符串）。
pub const ROLE_SUPER_ADMIN: &str = "super_admin";
pub const ROLE_USER: &str = "user";
/// 全部合法角色。
pub const ROLES: [&str; 2] = [ROLE_SUPER_ADMIN, ROLE_USER];

pub const STATUS_ACTIVE: &str = "active";
pub const STATUS_DISABLED: &str = "disabled";

/// 扫码绑定会话状态。
pub const BIND_STATUS_PENDING: &str = "pending";
pub const BIND_STATUS_BOUND: &str = "bound";

/// 账号。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct User {
    /// 主键。
    pub id: i64,
    /// 邮箱（唯一）。
    pub email: String,
    /// 用户名（忽略大小写唯一）。
    pub name: String,
    /// 密码哈希。
    pub password_hash: Option<String>,
    /// 角色。
    pub role: String,
    /// 状态。
    pub status: String,
    /// 最后登录时间。
    pub last_login_at: Option<NaiveDateTime>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// OAuth2 提供方与用户的绑定关系。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AuthIdentity {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub user_id: i64,
    /// 提供方标识。
    pub provider: String,
    /// 提供方侧的用户 ID。
    pub provider_user_id: String,
    /// 提供方侧的登录名。
    pub provider_login: Option<String>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// Passkey（WebAuthn）凭据。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WebauthnCredential {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub user_id: i64,
    /// 凭据 ID（`VARBINARY(255)`）。
    pub credential_id: Vec<u8>,
    /// COSE 公钥原始字节。
    pub public_key: Vec<u8>,
    /// 签名计数。
    pub sign_count: i64,
    /// AAGUID。
    pub aaguid: Option<String>,
    /// 传输方式（JSON）。
    pub transports: Option<Value>,
    /// 设备类型。
    pub device_type: Option<String>,
    /// 是否已备份。
    pub backed_up: bool,
    /// 注册时是否完成用户验证。
    pub user_verified: bool,
    /// 注册时使用的 UV 策略。
    pub registration_policy: String,
    /// 标签。
    pub label: String,
    /// 最后使用时间。
    pub last_used_at: Option<NaiveDateTime>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 服务端会话；Cookie 只保存 token，库里只存哈希。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Session {
    /// 主键。
    pub id: i64,
    /// token 的 SHA-256 十六进制（唯一）。
    pub token_hash: String,
    /// 所属用户。
    pub user_id: i64,
    /// 客户端 IP。
    pub ip: Option<String>,
    /// 客户端 UA（截断 255 字符）。
    pub user_agent: Option<String>,
    /// 最近一次身份验证时间；敏感操作要求其在窗口内。
    pub verified_at: Option<NaiveDateTime>,
    /// 过期时间。
    pub expires_at: NaiveDateTime,
    /// 撤销时间。
    pub revoked_at: Option<NaiveDateTime>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 超级管理员邀请码；注册用户一律为普通用户。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct InviteCode {
    /// 主键。
    pub id: i64,
    /// 邀请码（唯一）。
    pub code: String,
    /// 限定邮箱。
    pub email: Option<String>,
    /// 最大可用次数。
    pub max_uses: i32,
    /// 已用次数。
    pub used_count: i32,
    /// 过期时间。
    pub expires_at: Option<NaiveDateTime>,
    /// 撤销时间。
    pub revoked_at: Option<NaiveDateTime>,
    /// 创建者。
    pub created_by: Option<i64>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 用户的 QQ 机器人配置。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BotProfile {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub owner_user_id: i64,
    /// 名称。
    pub name: String,
    /// QQ AppID。
    pub qq_appid: String,
    /// QQ AppSecret（密文，可能带 `enc1:` 前缀）。
    pub qq_app_secret: String,
    /// QQ 接口主机。
    pub qq_host: String,
    /// 默认推送目标 openid 列表（JSON）。
    pub default_openids: Value,
    /// 默认群 openid。
    pub default_group_openid: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 用户 openid 扫码绑定会话。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct QqBindSession {
    /// 主键。
    pub id: i64,
    /// 一次性绑定码（同时作为分享链接的 `callback_data`）。
    pub code: String,
    /// 发起绑定的机器人配置。
    pub bot_profile_id: i64,
    /// 发起绑定的用户。
    pub created_by: i64,
    /// `pending` / `bound`。
    pub status: String,
    /// 绑定完成后的用户 openid。
    pub bound_openid: Option<String>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 过期时间。
    pub expires_at: NaiveDateTime,
}

/// 钩子类型接入通道；webhook_token_hash 用于反查所属机器人。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Channel {
    /// 主键。
    pub id: i64,
    /// 所属机器人。
    pub bot_profile_id: i64,
    /// 钩子类型。
    pub hook_type: String,
    /// 推送来源（用户自填）。
    pub push_source: String,
    /// Webhook 凭据哈希（唯一）；明文只在创建/轮换时交付一次。
    pub webhook_token_hash: String,
    /// 是否启用。
    pub enabled: bool,
    /// 钩子附加配置（JSON）。
    pub extra: Option<Value>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 入站插件安装状态。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PluginRow {
    /// 插件 ID，与代码注册表一致。
    pub id: String,
    /// 来源：目前只有 `builtin`。
    pub source: String,
    /// 是否启用。
    pub enabled: bool,
    /// 安装时间。
    pub installed_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 用户自定义入站插件定义。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CustomPluginRow {
    /// 主键。
    pub id: i64,
    /// URL 片段；插件 ID 为 `custom-{slug}`。
    pub slug: String,
    /// 展示名称。
    pub name: String,
    /// 说明。
    pub description: String,
    /// 是否启用。
    pub enabled: bool,
    /// 覆盖全局请求体上限（字节）；`None` 表示使用运行设置。
    pub body_limit: Option<i32>,
    /// 用于提取投递 ID 的请求头（JSON 字符串数组，按顺序取第一个非空值）。
    pub delivery_headers: Value,
    /// 字段映射（JSON 对象，`$.path` 形式的取值路径）。
    pub message_rules: Value,
    /// 创建者。
    pub created_by: i64,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 推送日志（审计）。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PushLog {
    /// 主键。
    pub id: i64,
    /// 归属用户。
    pub owner_user_id: i64,
    /// 通道（删除通道后置空）。
    pub channel_id: Option<i64>,
    /// 机器人（删除机器人后置空）。
    pub bot_profile_id: Option<i64>,
    /// 钩子类型。
    pub hook_type: String,
    /// 推送来源（用户自填）。
    pub push_source: String,
    /// 钩子原始消息类型。
    pub source_msgtype: String,
    /// 推送目标。
    pub target: String,
    /// QQ 消息类型。
    pub qq_msg_type: Option<i32>,
    /// 内容预览。
    pub content_preview: String,
    /// 内容长度。
    pub content_len: i32,
    /// 推送状态。
    pub status: String,
    /// 错误码。
    pub error_code: Option<String>,
    /// 错误信息。
    pub error_message: Option<String>,
    /// 耗时（毫秒）；列类型是 DOUBLE，读取侧同样用 f64，避免截断成单精度。
    pub duration_ms: f64,
    /// 请求 ID。
    pub request_id: String,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 后台写操作审计。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AdminAuditLog {
    /// 主键。
    pub id: i64,
    /// 操作者。
    pub actor_user_id: Option<i64>,
    /// 动作。
    pub action: String,
    /// 目标类型。
    pub target_type: Option<String>,
    /// 目标 ID。
    pub target_id: Option<String>,
    /// 详情（JSON）。
    pub detail: Option<Value>,
    /// 客户端 IP。
    pub ip: Option<String>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 通用 OAuth2 提供方配置；client_secret 加密入库。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OAuthProvider {
    /// 主键。
    pub id: i64,
    /// 提供方标识（唯一）。
    pub key: String,
    /// 展示名。
    pub display_name: String,
    /// 客户端 ID。
    pub client_id: String,
    /// 客户端密钥（密文，可能带 `enc1:` 前缀）。
    pub client_secret: String,
    /// 授权地址。
    pub authorization_url: String,
    /// 令牌地址。
    pub token_url: String,
    /// 用户信息地址。
    pub userinfo_url: String,
    /// 授权范围。
    pub scopes: String,
    /// 邮箱字段名。
    pub email_field: String,
    /// ID 字段名。
    pub id_field: String,
    /// 昵称字段名。
    pub name_field: String,
    /// 是否启用。
    pub enabled: bool,
    /// 提供方是否已验证邮箱所有权。
    pub email_verified: bool,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_are_stable() {
        assert_eq!(ROLE_SUPER_ADMIN, "super_admin");
        assert_eq!(ROLE_USER, "user");
        assert_eq!(STATUS_ACTIVE, "active");
        assert_eq!(STATUS_DISABLED, "disabled");
        assert_eq!(ROLES.len(), 2);
    }
}
