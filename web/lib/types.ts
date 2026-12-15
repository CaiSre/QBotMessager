export type Role = "super_admin" | "user";
export type AccountStatus = "active" | "disabled";
/** 后端允许内置插件与自定义插件（`custom-{slug}`），钩子类型是开放字符串。 */
export type HookType = string;
/** 调试页只覆盖内置且支持消息类型选择的平台。 */
export type BuiltinHookType = "dingtalk" | "wecom" | "feishu" | "github" | "rustfs";

export const ROLE_LABELS: Record<Role, string> = {
  super_admin: "超级管理员",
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
  registration_enabled: boolean;
  password_enabled: boolean;
  passkey_enabled: boolean;
  email_code_enabled: boolean;
  rp_id: string;
  oauth_providers: OAuthProviderBrief[];
}

export interface BotProfile {
  id: number;
  owner_user_id: number;
  owner_email: string;
  owner_name: string;
  name: string;
  qq_appid: string;
  qq_app_secret_masked: string;
  has_secret: boolean;
  qq_host: string;
  default_openids: string[];
  default_group_openid: string | null;
  enabled: boolean;
}

/** 扫码绑定码；`url` 为 QQ 官方分享链接，`code` 同时用于单聊兜底。 */
export interface QqBindCode {
  code: string;
  url: string;
  expires_at: string;
}

/** 扫码绑定状态；`openid` 仅在 `bound` 时有值。 */
export interface QqBindStatus {
  status: "pending" | "bound" | "expired";
  openid: string | null;
  expires_at: string;
}

export interface Channel {
  id: number;
  owner_user_id: number;
  owner_email: string;
  owner_name: string;
  hook_type: HookType;
  push_source: string;
  bot_profile_id: number;
  webhook_url: string;
  has_secret: boolean;
  auth_mode: "signature" | "token";
  plugin_available: boolean;
  enabled: boolean;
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

export interface PushLog {
  id: number;
  owner_user_id: number | null;
  owner_email: string | null;
  hook_type: HookType;
  push_source: string;
  source_msgtype: string | null;
  target: string | null;
  qq_msg_type: number | null;
  content_preview: string | null;
  content_len: number | null;
  status: string;
  error_code: string | null;
  error_message: string | null;
  duration_ms: number | null;
  request_id: string | null;
  created_at: string | null;
}

export interface LogPage {
  total: number;
  page: number;
  page_size: number;
  items: PushLog[];
}

export interface UserRow {
  id: number;
  email: string;
  name: string;
  role: Role;
  status: AccountStatus;
  last_login_at: string | null;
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

export type SettingKind = "bool" | "int" | "float" | "string" | "select";

export interface SettingItem {
  key: string;
  label: string;
  description: string;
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

export interface SystemSettings extends SecuritySettings {
  groups: SettingGroup[];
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
  today: { total: number; success: number };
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
