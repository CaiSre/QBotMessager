import { isDeliveryAccountUsable } from "./delivery";
import type {
  Channel,
  ChannelDestination,
  ChannelMode,
  ChannelSide,
  ChannelTarget,
  ChannelTargetProvider,
  DeliveryAccount,
  PluginInfo,
  Recipient,
} from "./types";

export const MAX_CHANNEL_TARGETS = 50;
const GROUP_OPENID_PATTERN = /^[A-Za-z0-9_-]{1,128}$/;

export function canCreateChannel(
  ownerId: number,
  accounts: readonly DeliveryAccount[],
  plugins: readonly PluginInfo[],
): boolean {
  // QQ 允许仅配置群目标，接收人的绑定要求在选定模式和账号后校验。
  return (
    accounts.some(
      (account) => account.owner_user_id === ownerId && isDeliveryAccountUsable(account),
    ) && plugins.some((plugin) => plugin.available && plugin.installed && plugin.enabled)
  );
}

export function readChannelTargets(targets: readonly ChannelTarget[]) {
  const recipientIds = new Set<number>();
  const groups: string[] = [];
  for (const target of targets) {
    if (target.target_kind === "qq_group") {
      groups.push(target.group_openid ?? target.qq_group_openid ?? "");
    } else if (target.recipient_id != null) {
      recipientIds.add(target.recipient_id);
    }
  }
  return { recipientIds: [...recipientIds], groups };
}

export function unavailableRecipients(
  selected: readonly number[],
  eligible: readonly Recipient[],
  recipients: readonly Recipient[],
) {
  const eligibleIds = new Set(eligible.map((recipient) => recipient.id));
  return selected.filter((id) => !eligibleIds.has(id)).map((id) => {
    const recipient = recipients.find((item) => item.id === id);
    return {
      id,
      name: recipient?.name ?? `接收人 #${id}`,
      reason: !recipient ? "不可用" : !recipient.enabled ? "已停用" : "缺少所选账号的绑定",
    };
  });
}

export function buildChannelTargets(
  provider: ChannelTargetProvider,
  recipientIds: readonly number[],
  groups: readonly string[],
): ChannelTarget[] | string {
  const targets: ChannelTarget[] = recipientIds.map((recipient_id) => ({
    provider,
    target_kind: "recipient",
    recipient_id,
  }));
  if (provider === "qq") {
    const seen = new Set<string>();
    for (const [index, value] of groups.entries()) {
      const group = value.trim();
      if (!group) return `请填写或移除第 ${index + 1} 个 QQ 群`;
      if (!GROUP_OPENID_PATTERN.test(group)) {
        return `第 ${index + 1} 个群 OpenID 只能包含字母、数字、下划线与连字符，且不超过 128 字符`;
      }
      // 唯一索引使用不区分大小写的排序规则，提交时保留原始拼写。
      const key = group.toLowerCase();
      if (seen.has(key)) return `第 ${index + 1} 个 QQ 群与已有目标重复`;
      seen.add(key);
      targets.push({ provider, target_kind: "qq_group", group_openid: group });
    }
  }
  if (targets.length === 0) {
    if (provider === "both") return "主备通道至少需要一个同时绑定 QQ 和微信的接收人";
    if (provider === "wechat") return "请至少选择一个微信接收人";
    return "请至少选择一个 QQ 接收人或填写一个 QQ 群";
  }
  if (targets.length > MAX_CHANNEL_TARGETS) {
    return `单条通道最多配置 ${MAX_CHANNEL_TARGETS} 个目标`;
  }
  return targets;
}

interface ChannelConfiguration {
  enabled: boolean;
  mode: ChannelMode;
  primary_provider: ChannelSide | null;
  wechat_pending_ttl_seconds: number;
  destinations: ChannelDestination[];
  targets: ChannelTarget[];
}

// 后端在收到配置字段时会整体重建投递账号与目标，单独启停应保留原记录。
export function channelPatch(channel: Channel, config: ChannelConfiguration) {
  const previous = channel.targets ?? [];
  const sameTargets =
    previous.length === config.targets.length &&
    previous.every((old) =>
      config.targets.some(
        (target) =>
          target.provider === old.provider &&
          target.target_kind === old.target_kind &&
          (target.target_kind === "recipient"
            ? target.recipient_id === old.recipient_id
            : target.group_openid === (old.group_openid ?? old.qq_group_openid)),
      ),
    );
  const sameAccounts =
    channel.destinations?.length === config.destinations.length &&
    channel.destinations.every((old) =>
      config.destinations.some(
        (item) =>
          item.provider === old.provider && item.delivery_account_id === old.delivery_account_id,
      ),
    );
  if (
    sameTargets &&
    sameAccounts &&
    (channel.mode ?? "single") === config.mode &&
    (channel.primary_provider ?? null) === config.primary_provider &&
    (channel.wechat_pending_ttl_seconds ?? 3600) === config.wechat_pending_ttl_seconds
  ) {
    return { enabled: config.enabled };
  }
  return { ...config, targets: sameTargets ? undefined : config.targets };
}
