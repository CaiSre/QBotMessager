import type {
  BindingProvider,
  ChannelDestination,
  DeliveryAccount,
  DeliveryAccountState,
  DeliveryProvider,
  Recipient,
  RecipientBinding,
  RecipientBindingSession,
} from "./types";

export function deliveryAccountState(account: DeliveryAccount): DeliveryAccountState {
  if (!account.enabled) return "disabled";
  const raw = (account.status ?? account.login_status ?? "").toLowerCase();
  if (raw.includes("login_expired") || account.login_expired_at) return "login_expired";
  if (raw.includes("error") || raw.includes("failed")) return "error";
  if (account.provider === "wechat_ilink" && !account.ilink_bot_id) return "pending_login";
  return "active";
}

export function isDeliveryAccountUsable(account: DeliveryAccount): boolean {
  return deliveryAccountState(account) === "active";
}

export function deliveryAccountIdentifier(account: DeliveryAccount): string {
  if (account.provider === "qq") return account.qq_appid || "未设置 AppID";
  return account.ilink_bot_id || "尚未扫码登录";
}

export function bindingFor(
  recipient: Recipient,
  provider: BindingProvider,
  deliveryAccountId: number,
): RecipientBinding | undefined {
  return recipient.bindings.find(
    (binding) =>
      binding.provider === provider &&
      binding.delivery_account_id === deliveryAccountId,
  );
}

export function recipientHasBinding(
  recipient: Recipient,
  provider: BindingProvider,
  deliveryAccountId: number | null,
): boolean {
  if (!deliveryAccountId) return false;
  return Boolean(bindingFor(recipient, provider, deliveryAccountId));
}

export function bindingMask(binding: RecipientBinding): string {
  return (
    binding.platform_user_id_masked ??
    binding.user_id_masked ??
    binding.openid_masked ??
    "已脱敏"
  );
}

export function bindingAccountName(
  binding: RecipientBinding,
  accounts: readonly DeliveryAccount[],
): string {
  return (
    binding.delivery_account_name ??
    accounts.find((account) => account.id === binding.delivery_account_id)?.name ??
    `账号 #${binding.delivery_account_id}`
  );
}

export function channelDestination(
  channel: { destinations?: ChannelDestination[] | undefined },
  provider: DeliveryProvider,
): ChannelDestination | undefined {
  return channel.destinations?.find((destination) => destination.provider === provider);
}

export function tokenStateLabel(binding: {
  provider: string;
  token_state?: string | null;
  status?: string | null;
}): string | null {
  if (binding.provider !== "wechat") return null;
  const state = (binding.token_state ?? binding.status ?? "").toLowerCase();
  if (state.includes("stale") || state.includes("expired")) return "上下文失效";
  if (state.includes("missing") || state.includes("pending")) return "待激活";
  if (state.includes("near")) return "临近失效";
  return null;
}

export function bindingStatusText(session: RecipientBindingSession): string {
  switch (session.status) {
    case "pending":
      return session.provider === "qq"
        ? "等待扫码并添加机器人，或在 QQ 单聊中发送绑定码。"
        : "等待目标微信私聊机器人并发送绑定码。";
    case "bound":
      return "绑定成功。";
    case "expired":
      return "绑定会话已过期，请重新生成。";
    case "conflict":
      return session.message || "该平台账号已绑定其他接收人，请先解除原绑定。";
    case "blocked":
      return session.message || "绑定错误次数过多，会话已失效，请重新生成。";
    case "invalidated":
      return session.message || "绑定失败次数过多，绑定码已失效，请重新生成。";
    default:
      return session.message || `绑定状态：${session.status}`;
  }
}
