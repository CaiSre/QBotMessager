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

/// 投递账号 provider。
pub const ACCOUNT_PROVIDER_QQ: &str = "qq";
pub const ACCOUNT_PROVIDER_WECHAT_ILINK: &str = "wechat_ilink";

/// 通道目标 provider。
pub const TARGET_PROVIDER_QQ: &str = "qq";
pub const TARGET_PROVIDER_WECHAT: &str = "wechat";
pub const TARGET_PROVIDER_BOTH: &str = "both";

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

/// 通用投递账号；QQ 与微信私有字段分别落在 provider 子表。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeliveryAccount {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub owner_user_id: i64,
    /// 同一所有者内唯一的账号名称。
    pub name: String,
    /// `qq` / `wechat_ilink`。
    pub provider: String,
    /// 是否启用。
    pub enabled: bool,
    /// legacy 机器人映射；新账号为空。
    pub legacy_bot_profile_id: Option<i64>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// QQ 投递账号私有配置。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct QqAccount {
    /// 投递账号主键。
    pub delivery_account_id: i64,
    /// QQ AppID。
    pub qq_appid: String,
    /// QQ AppSecret（密文，可能带 `enc1:` / `plain1:` 前缀）。
    pub qq_app_secret: String,
    /// QQ 接口主机。
    pub qq_host: String,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 微信 iLink 投递账号私有配置。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WechatIlinkAccount {
    /// 投递账号主键。
    pub delivery_account_id: i64,
    /// iLink 机器人标识（唯一）。
    pub ilink_bot_id: String,
    /// 扫码者 `ilink_user_id`（密文）。
    pub ilink_user_id: Option<String>,
    /// 机器人 token（密文）。
    pub bot_token: String,
    /// iLink API 基地址。
    pub base_url: String,
    /// 长轮询游标。
    pub get_updates_buf: Option<String>,
    /// poller 运行状态。
    pub poller_state: String,
    /// 登录状态；`-14` 后为 `login_expired`。
    pub login_state: String,
    /// 最近一次成功轮询时间。
    pub last_success_poll_at: Option<NaiveDateTime>,
    /// 最近错误码。
    pub last_error_code: Option<String>,
    /// 最近错误信息。
    pub last_error_message: Option<String>,
    /// context_token 估算 TTL（秒）。
    pub context_token_ttl_seconds: i32,
    /// 临近失效提醒提前量（秒）。
    pub context_token_remind_before_seconds: i32,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 逻辑接收人。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Recipient {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub owner_user_id: i64,
    /// 同一所有者内唯一的名称。
    pub name: String,
    /// 是否启用。
    pub enabled: bool,
    /// 微信定时保活提醒间隔（秒）；0 表示关闭。
    pub keepalive_interval_seconds: i32,
    /// legacy openid 查找哈希；新接收人为空。
    pub legacy_identity_hash: Option<String>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 逻辑接收人在某个投递账号上的平台绑定与微信上下文。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RecipientBinding {
    /// 主键。
    pub id: i64,
    /// 逻辑接收人。
    pub recipient_id: i64,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// `qq` / `wechat_ilink`。
    pub provider: String,
    /// 平台用户 ID（密文）。
    pub platform_user_id: String,
    /// 平台用户 ID 的 SHA-256 查找哈希。
    pub platform_user_hash: String,
    /// 微信 context_token（密文）。
    pub context_token: Option<String>,
    /// context_token 的 SHA-256 哈希。
    pub context_token_hash: Option<String>,
    /// token 捕获时间。
    pub context_token_captured_at: Option<NaiveDateTime>,
    /// token 被重新登录标记 stale 的时间。
    pub context_token_stale_at: Option<NaiveDateTime>,
    /// 当前 token 已成功出站次数。
    pub context_token_send_count: i32,
    /// 是否允许临近失效时主动发送保活提醒。
    pub keepalive_enabled: bool,
    /// 当前 token 是否等待恢复确认结算。
    pub context_recovery_pending: bool,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 通道到投递账号的 provider 映射。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ChannelDestination {
    /// 主键。
    pub id: i64,
    /// 通道。
    pub channel_id: i64,
    /// `qq` / `wechat_ilink`。
    pub provider: String,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 通道目标；逻辑接收人或 QQ 群。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ChannelTarget {
    /// 主键。
    pub id: i64,
    /// 通道。
    pub channel_id: i64,
    /// `qq` / `wechat` / `both`。
    pub provider: String,
    /// `recipient` / `qq_group`。
    pub target_kind: String,
    /// 逻辑接收人；群目标为空。
    pub recipient_id: Option<i64>,
    /// QQ 群 openid；接收人目标为空。
    pub qq_group_openid: Option<String>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 通道新增的投递模式配置。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ChannelDeliveryConfig {
    /// 通道主键。
    pub id: i64,
    /// `single` / `failover` / `parallel`。
    pub mode: String,
    /// 主备模式的主 provider；其他模式为空。
    pub primary_provider: Option<String>,
    /// 微信 `context_expired` 待补发窗口（秒）。
    pub wechat_pending_ttl_seconds: i32,
}

/// 一次逻辑投递及创建时快照。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Delivery {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub owner_user_id: i64,
    /// 通道（删除后置空）。
    pub channel_id: Option<i64>,
    /// 请求幂等标识（唯一）。
    pub request_id: String,
    /// 插件返回的平台投递 ID 原文。
    pub provider_delivery_id: Option<String>,
    /// 平台投递 ID 的 SHA-256 规范化键。
    pub provider_delivery_hash: Option<String>,
    /// 手动重试来源。
    pub retry_of_delivery_id: Option<i64>,
    /// `single` / `failover` / `parallel`。
    pub mode: String,
    /// 主备模式的主 provider。
    pub primary_provider: Option<String>,
    /// 钩子类型快照。
    pub hook_type: String,
    /// 推送来源快照。
    pub push_source: String,
    /// 来源消息类型快照。
    pub source_msgtype: String,
    /// 原始消息快照。
    pub payload: Option<Value>,
    /// 渲染后的正文；保留期到期后清空。
    pub content_text: Option<String>,
    /// 渲染格式：0 纯文本 / 2 Markdown。
    pub content_msg_type: i32,
    /// Markdown 正文；纯文本消息为空。
    pub content_markdown: Option<String>,
    /// 完整正文字符数。
    pub content_len: i32,
    /// 投递汇总状态。
    pub status: String,
    /// 必需 target 总数。
    pub total_targets: i32,
    /// 已送达 target 数。
    pub delivered_targets: i32,
    /// 送达但未确认 target 数。
    pub unconfirmed_targets: i32,
    /// 失败 target 数。
    pub failed_targets: i32,
    /// 待完成 target 数。
    pub pending_targets: i32,
    /// 已取消 target 数。
    pub cancelled_targets: i32,
    /// 已过期 target 数。
    pub expired_targets: i32,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
    /// 终态时间。
    pub completed_at: Option<NaiveDateTime>,
}

/// 单个 provider/账号的一次投递尝试。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeliveryLeg {
    /// 主键。
    pub id: i64,
    /// 所属 delivery。
    pub delivery_id: i64,
    /// 所属用户；派发任务显式携带，队列按用户统计积压时无需再联表。
    pub owner_user_id: i64,
    /// `qq` / `wechat_ilink`。
    pub provider: String,
    /// 投递账号（删除后置空）。
    pub delivery_account_id: Option<i64>,
    /// `primary` / `fallback` / `parallel`。
    pub leg_role: String,
    /// leg 投递状态。
    pub status: String,
    /// `ready` / `queued` / `failed`。
    pub dispatch_state: String,
    /// 已尝试派发次数。
    pub dispatch_attempts: i32,
    /// 队列任务尝试次数。
    pub attempt_count: i32,
    /// target 总数。
    pub target_count: i32,
    /// 已送达 target 数。
    pub delivered_targets: i32,
    /// 未确认送达 target 数。
    pub unconfirmed_targets: i32,
    /// 失败 target 数。
    pub failed_targets: i32,
    /// 待完成 target 数。
    pub pending_targets: i32,
    /// 最近错误码。
    pub error_code: Option<String>,
    /// 最近错误信息。
    pub error_message: Option<String>,
    /// 最近派发时间。
    pub last_dispatched_at: Option<NaiveDateTime>,
    /// 开始执行时间。
    pub started_at: Option<NaiveDateTime>,
    /// 终态时间。
    pub completed_at: Option<NaiveDateTime>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 单个接收人或 QQ 群的最终投递结果。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeliveryLegTarget {
    /// 主键。
    pub id: i64,
    /// 所属 delivery。
    pub delivery_id: i64,
    /// 所属 leg。
    pub delivery_leg_id: i64,
    /// 通道目标 ID，同一 delivery 内的逻辑 target 键。
    pub channel_target_id: Option<i64>,
    /// 逻辑接收人（删除后置空）。
    pub recipient_id: Option<i64>,
    /// 创建时绑定（删除后置空）。
    pub recipient_binding_id: Option<i64>,
    /// `recipient` / `qq_group`。
    pub target_kind: String,
    /// 平台目标快照（密文；去标识化后清空）。
    pub platform_target: Option<String>,
    /// 平台目标 SHA-256 快照哈希。
    pub target_hash: String,
    /// 去标识化展示文本。
    pub target_label: String,
    /// target 状态；`binding_missing` / `binding_changed` 用 `failed` + error_code 表达。
    pub status: String,
    /// 已尝试次数。
    pub attempts: i32,
    /// 错误码。
    pub error_code: Option<String>,
    /// 错误信息。
    pub error_message: Option<String>,
    /// 被其他 provider 接管时的取消原因。
    pub cancel_reason: Option<String>,
    /// 耗时（毫秒）。
    pub duration_ms: f64,
    /// provider 请求标识。
    pub provider_request_id: Option<String>,
    /// 发送时间。
    pub sent_at: Option<NaiveDateTime>,
    /// 终态时间。
    pub completed_at: Option<NaiveDateTime>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 站内/邮件提醒与恢复确认。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeliveryNotice {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub owner_user_id: i64,
    /// 相关逻辑接收人。
    pub recipient_id: Option<i64>,
    /// 相关 delivery；纯提醒可为空。
    pub delivery_id: Option<i64>,
    /// 相关通道。
    pub channel_id: Option<i64>,
    /// 相关绑定。
    pub recipient_binding_id: Option<i64>,
    /// 提醒类型。
    pub notice_type: String,
    /// 去重键（唯一）。
    pub dedupe_key: String,
    /// 产生提醒的 token 版本哈希。
    pub token_hash: Option<String>,
    /// 提醒状态。
    pub status: String,
    /// 当前领取租约截止时间。
    pub lease_until: Option<NaiveDateTime>,
    /// 已尝试领取次数。
    pub attempts: i32,
    /// 标题。
    pub title: String,
    /// 正文。
    pub body: Option<String>,
    /// 失败信息。
    pub error_message: Option<String>,
    /// 发送时间。
    pub sent_at: Option<NaiveDateTime>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 微信 `context_expired` 待补发记录。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WechatPendingOutbox {
    /// 主键。
    pub id: i64,
    /// 所属 delivery。
    pub delivery_id: i64,
    /// 所属 leg。
    pub delivery_leg_id: i64,
    /// 所属 target（唯一）。
    pub delivery_leg_target_id: i64,
    /// 通道（删除后置空）。
    pub channel_id: Option<i64>,
    /// 逻辑接收人（删除后置空）。
    pub recipient_id: Option<i64>,
    /// 微信绑定（删除后置空）。
    pub recipient_binding_id: Option<i64>,
    /// 待补发正文（密文）。
    pub content: String,
    /// 原始消息创建时间。
    pub original_created_at: NaiveDateTime,
    /// 待补发窗口结束时间。
    pub expires_at: NaiveDateTime,
    /// `pending` / `replaying` / `delivered` / `expired` / `cancelled`。
    pub status: String,
    /// 取消原因。
    pub cancel_reason: Option<String>,
    /// 终态时间。
    pub completed_at: Option<NaiveDateTime>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// `context_expired` 暂存待补发所需的投递快照。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WechatPendingStageContext {
    /// 所属 delivery。
    pub delivery_id: i64,
    /// 所属 leg。
    pub delivery_leg_id: i64,
    /// 通道（删除后置空）。
    pub channel_id: Option<i64>,
    /// 逻辑接收人。
    pub recipient_id: Option<i64>,
    /// 微信绑定。
    pub recipient_binding_id: Option<i64>,
    /// 原始消息时间，取 delivery 创建时间。
    pub original_created_at: NaiveDateTime,
    /// 通道配置的待补发窗口（秒）。
    pub pending_ttl_seconds: i32,
}

/// 微信临近失效提醒所需的投递目标快照。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WechatReminderContext {
    /// 所属用户。
    pub owner_user_id: i64,
    /// 所属 delivery。
    pub delivery_id: i64,
    /// 通道（删除后置空）。
    pub channel_id: Option<i64>,
    /// 逻辑接收人。
    pub recipient_id: i64,
    /// 用于判断上下文的微信绑定。
    pub recipient_binding_id: i64,
    /// 当前 leg 的 provider。
    pub target_provider: String,
}

/// 到期待发送的微信保活提醒候选。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WechatKeepaliveCandidate {
    /// 所属用户。
    pub owner_user_id: i64,
    /// 逻辑接收人。
    pub recipient_id: i64,
    /// 微信绑定。
    pub recipient_binding_id: i64,
    /// 投递账号。
    pub delivery_account_id: i64,
    /// 当前 token 版本哈希。
    pub context_token_hash: String,
}

/// QQ/微信接收人一次性绑定会话；只保存绑定码哈希。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RecipientBindSession {
    /// 主键。
    pub id: i64,
    /// 绑定码 SHA-256 哈希（唯一）。
    pub code_hash: String,
    /// 发起人。
    pub created_by: i64,
    /// 目标逻辑接收人。
    pub recipient_id: i64,
    /// 目标投递账号。
    pub delivery_account_id: i64,
    /// `qq` / `wechat_ilink`。
    pub provider: String,
    /// 会话状态。
    pub status: String,
    /// 失败次数。
    pub attempts: i32,
    /// 成功绑定结果。
    pub binding_id: Option<i64>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
    /// 过期时间。
    pub expires_at: NaiveDateTime,
    /// 完成或取消时间。
    pub completed_at: Option<NaiveDateTime>,
}

/// 微信 iLink 二维码登录会话。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WechatLoginSession {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub owner_user_id: i64,
    /// 已关联的微信账号；首次登录时为空。
    pub delivery_account_id: Option<i64>,
    /// 二维码内容/标识。
    pub qrcode: String,
    /// 二维码展示地址。
    pub qrcode_url: Option<String>,
    /// 登录状态。
    pub status: String,
    /// 当前需使用的 iLink 基地址。
    pub base_url: Option<String>,
    /// 重定向后待确认的基地址。
    pub pending_base_url: Option<String>,
    /// 二维码刷新次数。
    pub refresh_count: i32,
    /// 登录成功后返回的机器人标识。
    pub ilink_bot_id: Option<String>,
    /// 扫码者 `ilink_user_id`（密文）。
    pub ilink_user_id: Option<String>,
    /// 登录成功后返回的机器人 token（密文）。
    pub bot_token: Option<String>,
    /// 最近错误码。
    pub last_error_code: Option<String>,
    /// 最近错误信息。
    pub last_error_message: Option<String>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
    /// 会话过期时间。
    pub expires_at: NaiveDateTime,
    /// 登录确认时间。
    pub confirmed_at: Option<NaiveDateTime>,
}

/// 站内告警状态与邮件去重记录。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SystemAlert {
    /// 主键。
    pub id: i64,
    /// `P0` / `P1` / `P2`。
    pub severity: String,
    /// 告警类型。
    pub alert_type: String,
    /// 去重键（唯一）。
    pub dedupe_key: String,
    /// `firing` / `resolved` 等状态。
    pub status: String,
    /// 标题。
    pub title: String,
    /// 正文。
    pub body: String,
    /// 结构化上下文。
    pub detail: Option<Value>,
    /// 首次发生时间。
    pub first_seen_at: NaiveDateTime,
    /// 最近发生时间。
    pub last_seen_at: NaiveDateTime,
    /// 恢复时间。
    pub resolved_at: Option<NaiveDateTime>,
    /// 最近邮件通知时间。
    pub last_notified_at: Option<NaiveDateTime>,
    /// 创建时间。
    pub created_at: NaiveDateTime,
    /// 最近更新时间。
    pub updated_at: NaiveDateTime,
}

/// 钩子类型接入通道；webhook_token_hash 用于反查所属机器人。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Channel {
    /// 主键。
    pub id: i64,
    /// 所属用户。
    pub owner_user_id: i64,
    /// legacy 机器人；回滚窗口内保留，新通道可为空。
    pub bot_profile_id: Option<i64>,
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
    /// `single` / `failover` / `parallel`。
    pub mode: String,
    /// 主备模式的主 provider。
    pub primary_provider: Option<String>,
    /// 微信 `context_expired` 待补发窗口（秒）。
    pub wechat_pending_ttl_seconds: i32,
    /// 创建时间。
    pub created_at: NaiveDateTime,
}

/// 投递执行所需的通道状态；不读取 legacy 机器人必填列。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ChannelRuntimeState {
    /// 主键。
    pub id: i64,
    /// legacy 机器人；新通道可以为空。
    pub bot_profile_id: Option<i64>,
    /// 钩子类型。
    pub hook_type: String,
    /// 推送来源。
    pub push_source: String,
    /// 是否启用。
    pub enabled: bool,
}

/// 兼容推送日志到新投递聚合的关联。
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PushLogDeliveryLinks {
    /// 推送日志主键。
    pub id: i64,
    /// 逻辑 delivery（历史日志可为空）。
    pub delivery_id: Option<i64>,
    /// delivery leg（历史日志可为空）。
    pub delivery_leg_id: Option<i64>,
    /// delivery target（历史日志可为空）。
    pub delivery_leg_target_id: Option<i64>,
    /// 投递账号（历史日志可为空）。
    pub delivery_account_id: Option<i64>,
}

/// 新推送日志可同时写入的 delivery 关联。
#[derive(Debug, Clone, Default)]
pub struct PushLogDeliveryLinksUpdate {
    /// 逻辑 delivery。
    pub delivery_id: Option<i64>,
    /// delivery leg。
    pub delivery_leg_id: Option<i64>,
    /// delivery target。
    pub delivery_leg_target_id: Option<i64>,
    /// 投递账号。
    pub delivery_account_id: Option<i64>,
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
    /// 逻辑 delivery（历史日志可为空）。
    pub delivery_id: Option<i64>,
    /// delivery leg（历史日志可为空）。
    pub delivery_leg_id: Option<i64>,
    /// delivery target（历史日志可为空）。
    pub delivery_leg_target_id: Option<i64>,
    /// 投递账号（删除账号后置空）。
    pub delivery_account_id: Option<i64>,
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
        assert_eq!(ACCOUNT_PROVIDER_QQ, "qq");
        assert_eq!(ACCOUNT_PROVIDER_WECHAT_ILINK, "wechat_ilink");
        assert_eq!(TARGET_PROVIDER_QQ, "qq");
        assert_eq!(TARGET_PROVIDER_WECHAT, "wechat");
        assert_eq!(TARGET_PROVIDER_BOTH, "both");
        assert_eq!(ROLES.len(), 2);
    }
}
