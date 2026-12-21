export type Role = "owner" | "admin" | "user";
export type AccountStatus = "active" | "disabled";
/** 后端允许内置插件与自定义插件（`custom-{slug}`），钩子类型是开放字符串。 */
export type HookType = string;
/** 调试页只覆盖内置且支持消息类型选择的平台。 */
export type BuiltinHookType = "dingtalk" | "wecom" | "feishu" | "github" | "rustfs";

export const ROLE_LABELS: Record<Role, string> = {
  owner: "所有者",
  admin: "管理员",
  user: "普通用户",
};

export const HOOK_TYPE_LABELS: Record<BuiltinHookType, string> = {
  dingtalk: "钉钉",
  wecom: "企业微信",
  feishu: "飞书",
  github: "GitHub",
  rustfs: "RustFS",
};

/** 内置平台显示名；自定义插件（`custom-{slug}`）回退展示原始钩子类型。 */
export function hookTypeLabel(hookType: string): string {
  return (HOOK_TYPE_LABELS as Record<string, string | undefined>)[hookType] ?? hookType;
}

export interface Me {
  id: number;
  email: string;
  name: string;
  role: Role;
  status: AccountStatus;
  passkey_count: number;
  has_password: boolean;
  step_up_valid: boolean;
}

export interface OAuthProviderBrief {
  key: string;
  display_name: string;
}

export interface AuthMeta {
  app_name: string;
  registration_enabled: boolean;
  password_enabled: boolean;
  passkey_enabled: boolean;
  email_code_enabled: boolean;
  rp_id: string;
  oauth_providers: OAuthProviderBrief[];
}

/** 投递账号 provider；微信账号在队列与账号表中使用 `wechat_ilink`。 */
export type DeliveryProvider = "qq" | "wechat_ilink";
/** 接收人绑定与通道目标的 provider 名称使用更短的 `wechat`。 */
export type ChannelSide = "qq" | "wechat";
export type ChannelTargetProvider = ChannelSide | "both";
/** 可新建与可执行的通道模式。 */
export type ChannelMode = "single" | "failover";
/** 存储模式：历史 `parallel` 通道仍需只读展示与迁移提示。 */
export type StoredChannelMode = ChannelMode | "parallel";

export const DELIVERY_PROVIDER_LABELS: Record<DeliveryProvider, string> = {
  qq: "QQ",
  wechat_ilink: "微信 iLink",
};

export const CHANNEL_SIDE_LABELS: Record<ChannelSide, string> = {
  qq: "QQ",
  wechat: "微信",
};

export const CHANNEL_TARGET_PROVIDER_LABELS: Record<ChannelTargetProvider, string> = {
  qq: "QQ",
  wechat: "微信",
  both: "QQ + 微信",
};

export const CHANNEL_MODE_LABELS: Record<ChannelMode, string> = {
  single: "单通道",
  failover: "主备",
};

export const DELIVERY_ACCOUNT_STATE_LABELS = {
  active: "正常",
  disabled: "停用",
  pending_login: "待登录",
  login_expired: "登录失效",
  error: "异常",
} as const;

export type DeliveryAccountState = keyof typeof DELIVERY_ACCOUNT_STATE_LABELS;

/** 投递账号；敏感凭据只返回掩码或存在性。 */
export interface DeliveryAccount {
  id: number;
  owner_user_id: number;
  owner_email: string;
  owner_name: string;
  name: string;
  provider: DeliveryProvider;
  enabled: boolean;
  /** 微信账号由后端维护 active/login_expired/pending_login 等状态。 */
  status?: string | null;
  login_status?: string | null;
  qq_appid?: string | null;
  qq_app_secret_masked?: string | null;
  has_secret?: boolean;
  qq_host?: string | null;
  ilink_bot_id?: string | null;
  ilink_user_id_masked?: string | null;
  base_url?: string | null;
  poller_status?: string | null;
  last_poll_at?: string | null;
  last_success_poll_at?: string | null;
  login_expired_at?: string | null;
  created_at?: string | null;
  updated_at?: string | null;
}

/** 二维码登录状态机；未知状态保留原字符串，避免升级期白屏。 */
export type WechatLoginStatus =
  | "wait"
  | "scaned"
  | "need_verifycode"
  | "scaned_but_redirect"
  | "confirmed"
  | "expired"
  | "verify_code_blocked"
  | "binded_redirect"
  | "need_owner_confirm"
  | "login_expired"
  | "error";

export interface WechatLoginSession {
  id: number;
  delivery_account_id?: number;
  status: WechatLoginStatus | string;
  /** 上游返回的登录二维码 URL 或 data URL；`qrcode` 仅供状态轮询使用。 */
  qrcode_url?: string | null;
  qrcode?: string | null;
  redirect_host?: string | null;
  message?: string | null;
  expires_at?: string | null;
  account?: DeliveryAccount | null;
}

export type BindingProvider = ChannelSide;
export type BindingStatus = "pending" | "bound" | "expired" | "conflict" | "blocked" | string;

export interface RecipientBinding {
  id: number;
  provider: BindingProvider;
  delivery_account_id: number;
  delivery_account_name?: string | null;
  platform_user_id_masked?: string | null;
  user_id_masked?: string | null;
  openid_masked?: string | null;
  status?: string | null;
  token_state?: string | null;
  context_captured_at?: string | null;
  context_expires_at?: string | null;
  keepalive_enabled?: boolean | null;
  bound_at?: string | null;
  created_at?: string | null;
}

export interface Recipient {
  id: number;
  owner_user_id: number;
  owner_email: string;
  owner_name: string;
  name: string;
  enabled: boolean;
  bindings: RecipientBinding[];
  created_at?: string | null;
  updated_at?: string | null;
}

/** 接收人一次性绑定会话；码和 QQ 分享链接只在创建响应中出现。 */
export interface RecipientBindingSession {
  id: number;
  recipient_id?: number;
  provider: BindingProvider;
  delivery_account_id?: number;
  status: BindingStatus;
  code?: string | null;
  url?: string | null;
  expires_at?: string | null;
  failure_count?: number | null;
  binding?: RecipientBinding | null;
  platform_user_id_masked?: string | null;
  message?: string | null;
}

export interface ChannelDestination {
  provider: DeliveryProvider;
  delivery_account_id: number;
  delivery_account_name?: string | null;
}

export interface ChannelTarget {
  id?: number;
  provider: ChannelTargetProvider;
  target_kind: "recipient" | "qq_group";
  recipient_id?: number | null;
  recipient_name?: string | null;
  group_openid?: string | null;
  qq_group_openid?: string | null;
  enabled?: boolean;
}

export interface Channel {
  id: number;
  owner_user_id: number;
  owner_email: string;
  owner_name: string;
  hook_type: HookType;
  push_source: string;
  webhook_url: string;
  has_secret: boolean;
  auth_mode: "signature" | "token";
  plugin_available: boolean;
  enabled: boolean;
  mode?: StoredChannelMode;
  migration_required?: boolean;
  primary_provider?: ChannelSide | null;
  wechat_pending_ttl_seconds?: number;
  destinations?: ChannelDestination[];
  targets?: ChannelTarget[];
}

/** 创建/轮换通道时一次性返回的凭据（令牌与签名密钥只展示这一次）。 */
export interface ChannelSecretResult {
  webhook_url?: string;
  webhook_token?: string;
  auth_mode?: "signature" | "token";
  secret?: string | undefined;
}

/** 新建邀请码响应。 */
export interface InviteCreated {
  code: string;
}

export type PluginFieldKind = "text" | "secret" | "textarea";

export interface PluginChannelField {
  key: string;
  label: string;
  kind: PluginFieldKind;
  required: boolean;
  help: string;
}

export interface PluginInfo {
  id: string;
  name: string;
  description: string;
  version: string;
  source: "builtin" | "third_party" | "custom";
  available: boolean;
  installed: boolean;
  enabled: boolean;
  channel_count: number;
  webhook_url: string;
  channel_fields: PluginChannelField[];
  supports_token_only: boolean;
  installed_at: string | null;
  updated_at: string | null;
}

/** 管理台创建的自定义入站插件（`/api/admin/custom-plugins`）。 */
export interface CustomPlugin {
  id: number;
  slug: string;
  name: string;
  description: string;
  enabled: boolean;
  body_limit: number | null;
  delivery_headers: string[];
  message_rules: Record<string, string>;
  hook_type: string;
  webhook_url: string;
  created_at: string;
  updated_at: string;
}

export type DeliveryStatus =
  | "pending"
  | "running"
  | "delivered"
  | "partial"
  | "failed"
  | "waiting_token"
  | "expired"
  | "cancelled";

export type DeliveryLegStatus =
  | "pending"
  | "running"
  | "succeeded"
  | "failed"
  | "skipped"
  | "cancelled"
  | "not_needed";

export type DeliveryTargetStatus =
  | "pending"
  | "running"
  | "delivered"
  | "delivered_unconfirmed"
  | "failed"
  | "cancelled"
  | "expired";

export interface DeliveryTarget {
  id: number;
  delivery_leg_id?: number;
  recipient_id?: number | null;
  recipient_name?: string | null;
  target_kind?: "recipient" | "qq_group" | string;
  target_label?: string | null;
  provider?: ChannelSide | null;
  status: DeliveryTargetStatus | string;
  error_code?: string | null;
  error_message?: string | null;
  cancel_reason?: string | null;
  pending_expires_at?: string | null;
  created_at?: string | null;
  finished_at?: string | null;
}

export interface DeliveryLeg {
  id: number;
  provider: DeliveryProvider;
  role: "primary" | "fallback" | "single" | "parallel" | string;
  delivery_account_id?: number | null;
  delivery_account_name?: string | null;
  status: DeliveryLegStatus | string;
  dispatch_state?: string | null;
  error_code?: string | null;
  error_message?: string | null;
  duration_ms?: number | null;
  created_at?: string | null;
  finished_at?: string | null;
  targets?: DeliveryTarget[];
}

export interface DeliverySummary {
  id: number;
  request_id: string;
  owner_user_id?: number | null;
  owner_email?: string | null;
  owner_name?: string | null;
  hook_type: HookType;
  push_source: string;
  mode?: StoredChannelMode;
  status: DeliveryStatus | string;
  primary_provider?: ChannelSide | null;
  targets_total?: number;
  delivered_count?: number;
  unconfirmed_count?: number;
  failed_count?: number;
  content_preview?: string | null;
  content_len?: number | null;
  retry_of_delivery_id?: number | null;
  created_at: string | null;
  finished_at?: string | null;
}

export interface DeliveryDetail extends DeliverySummary {
  legs?: DeliveryLeg[];
  targets?: DeliveryTarget[];
  content?: string | null;
  rendered_content?: string | null;
}

export interface DeliveryPage {
  total: number;
  page: number;
  page_size: number;
  items: DeliverySummary[];
}

export interface UserRow {
  id: number;
  email: string;
  name: string;
  role: Role;
  status: AccountStatus;
  last_login_at: string | null;
}

export interface UserPage {
  total: number;
  page: number;
  page_size: number;
  items: UserRow[];
}

export interface Invite {
  id: number;
  code: string;
  email: string | null;
  max_uses: number;
  used_count: number;
  expires_at: string | null;
  revoked: boolean;
  created_at: string | null;
}

export interface InvitePage {
  total: number;
  page: number;
  page_size: number;
  items: Invite[];
}

export interface OAuthProvider {
  id: number;
  key: string;
  display_name: string;
  client_id: string;
  client_secret_masked: string;
  authorization_url: string;
  token_url: string;
  userinfo_url: string;
  scopes: string;
  email_field: string;
  id_field: string;
  name_field: string;
  enabled: boolean;
  email_verified: boolean;
}

/** 已绑定的第三方账号（auth_identities 一行）。 */
export interface OAuthIdentity {
  id: number;
  provider: string;
  provider_login: string | null;
  created_at: string | null;
}

export interface SecuritySettings {
  register_enabled: boolean;
  register_enabled_source: "database" | "env";
}

export type SettingKind = "bool" | "int" | "float" | "str" | "select";

export interface SettingItem {
  key: string;
  label: string;
  description: string;
  /** 小节标识；空串表示无小节。 */
  section: string;
  kind: SettingKind;
  value: boolean | number | string;
  default: boolean | number | string;
  minimum: number | null;
  maximum: number | null;
  options: string[];
  source: "default" | "environment" | "database";
  secret: boolean;
  has_value: boolean | null;
}

export interface SettingGroup {
  name: string;
  items: SettingItem[];
}

/** 只读启动与部署信息：包含非敏感运行值与布尔配置状态，不含密钥原文。 */
export interface DeploymentInfo {
  app_mode: "all" | "web" | "worker";
  worker_shards: number;
  worker_shard_indices: number[];
  http_port: number;
  worker_health_bind: string | null;
  actix_workers: number;
  static_dir: string;
  db_pool_size: number;
  db_max_overflow: number;
  db_pool_timeout: number;
  qq_allowed_hosts: string[];
  mysql_configured: boolean;
  app_secret_key_configured: boolean;
  plaintext_secrets: boolean;
  bootstrap_owner_configured: boolean;
}

export interface SystemSettings extends SecuritySettings {
  groups: SettingGroup[];
  deployment: DeploymentInfo;
}

export interface Passkey {
  id: number;
  label: string;
  device_type: string | null;
  backed_up: boolean;
  created_at: string | null;
  last_used_at: string | null;
}

export interface Stats {
  scope: "mine" | "all";
  /** 与 business 今日 delivery 口径一致：今日 delivery 总数与完全送达数。 */
  today: { total: number; success: number };
  /** 与 business.success_rate 一致，分母只含 delivered/partial/failed/expired。 */
  success_rate: number;
  by_source: { source: string; count: number }[];
  trend: { date: string; count: number }[];
  recent_failures: {
    id: number;
    hook_type: HookType;
    push_source: string;
    target: string | null;
    error_code: string | null;
    error_message: string | null;
    created_at: string | null;
  }[];
  /** 消息投递统计；概览页业务指标的权威来源。 */
  business?: {
    total?: number;
    today_total?: number;
    delivered?: number;
    success?: number;
    partial?: number;
    failed?: number;
    waiting_token?: number;
    expired?: number;
    cancelled?: number;
    success_rate?: number;
  };
  /** 运维统计按 leg/target 分层，不混入业务成功率；概览页运维指标的权威来源。 */
  operations?: {
    legs_total?: number;
    legs_succeeded?: number;
    legs_failed?: number;
    legs_skipped?: number;
    targets_total?: number;
    targets_delivered?: number;
    targets_delivered_unconfirmed?: number;
    targets_failed?: number;
    targets_expired?: number;
    legs_success_rate?: number;
    targets_success_rate?: number;
    fallback_count?: number;
    fallback_succeeded?: number;
    fallback_rate?: number;
    unconfirmed_count?: number;
    unconfirmed_rate?: number;
  };
}

/** 后台审计记录（`admin_audit_logs` 一行）。 */
export interface AuditLog {
  id: number;
  actor_user_id: number | null;
  /** 操作者用户名；系统操作为 null。 */
  actor_name: string | null;
  action: string;
  target_type: string | null;
  target_id: string | null;
  /** 目标的可读描述，例如「机器人 MyBot（#3）」。 */
  target_label: string;
  detail: unknown;
  ip: string | null;
  created_at: string;
}

export interface AuditPage {
  total: number;
  page: number;
  page_size: number;
  items: AuditLog[];
}
