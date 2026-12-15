import type {
  BindingProvider,
  ChannelDestination,
  DeliveryAccount,
  DeliveryAccountState,
  DeliveryProvider,
  Recipient,
  RecipientBinding,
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
