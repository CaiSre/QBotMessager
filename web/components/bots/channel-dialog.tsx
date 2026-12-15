"use client";

import { useEffect, useRef, useState, type FormEvent } from "react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import {
  Field,
  FieldDescription,
  FieldGroup,
  FieldLabel,
} from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { SelectField, type SelectOption } from "@/components/select-field";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { api, messageOf } from "@/lib/api";
import {
  channelDestination,
  isDeliveryAccountUsable,
  recipientHasBinding,
} from "@/lib/delivery";
import {
  CHANNEL_SIDE_LABELS,
  type Channel,
  type ChannelDestination,
  type ChannelMode,
  type ChannelSide,
  type ChannelTarget,
  type DeliveryAccount,
  type DeliveryProvider,
  type PluginInfo,
  type Recipient,
  type ChannelSecretResult,
} from "@/lib/types";
import type { ChannelResultState } from "./channel-result-dialog";

const MODE_OPTIONS: SelectOption<ChannelMode>[] = [
  { value: "single", label: "单通道" },
  { value: "failover", label: "主备（按接收人切换）" },
  { value: "parallel", label: "并行双发" },
];

const MODE_DESCRIPTIONS: Record<ChannelMode, string> = {
  single: "只生成一个 provider leg；目标来自所选投递账号。",
  failover:
    "先投递主 provider，失败且具备另一侧绑定的接收人才进入备用 leg；QQ 群不能参与主备。",
  parallel: "QQ 与微信同时投递，同一共用接收人可能收到两条消息。",
};

const GROUP_OPENID_PATTERN = /^[A-Za-z0-9_-]{1,128}$/;
const MAX_PENDING_TTL_SECONDS = 30 * 24 * 60 * 60;

function sortAccounts(accounts: DeliveryAccount[]): DeliveryAccount[] {
  return [...accounts].sort((left, right) => left.name.localeCompare(right.name, "zh-CN"));
}

function recipientPickerTitle(
  mode: ChannelMode,
  singleProvider: DeliveryProvider | null,
  shared: boolean,
  side?: ChannelSide,
): string {
  if (mode === "single") {
    return singleProvider === "wechat_ilink" ? "选择微信接收人" : "选择 QQ 接收人";
  }
  if (mode === "failover") return "选择双边绑定的接收人";
  if (shared) return "选择双边绑定的共用接收人";
  return side === "qq" ? "选择 QQ 侧接收人" : "选择微信侧接收人";
}

function RecipientPicker({
  title,
  recipients,
  selected,
  onToggle,
  emptyText,
}: {
  title: string;
  recipients: Recipient[];
  selected: number[];
  onToggle: (id: number, checked: boolean) => void;
  emptyText: string;
}) {
  return (
    <div className="flex flex-col gap-2">
      <div className="flex items-center justify-between gap-2">
        <FieldLabel>{title}</FieldLabel>
        <span className="text-sm text-muted-foreground">已选 {selected.length}</span>
      </div>
      {recipients.length === 0 ? (
        <Alert variant="destructive">
          <AlertDescription>{emptyText}</AlertDescription>
        </Alert>
      ) : (
        <div className="grid max-h-56 gap-2 overflow-y-auto rounded-2xl border p-2 sm:grid-cols-2">
          {recipients.map((recipient) => {
            const checked = selected.includes(recipient.id);
            const bindingProviders = [
              ...new Set(
                (Array.isArray(recipient.bindings) ? recipient.bindings : []).map(
                  (binding) => binding.provider,
                ),
              ),
            ];
            return (
              <label
                className={`flex cursor-pointer items-start gap-2 rounded-xl border px-3 py-2 text-sm transition-colors ${
                  checked ? "border-primary/40 bg-primary/5" : "hover:bg-muted/60"
                }`}
                key={recipient.id}
              >
                <input
                  checked={checked}
                  className="mt-0.5 size-4 accent-primary"
                  type="checkbox"
                  onChange={(event) => onToggle(recipient.id, event.target.checked)}
                />
                <span className="min-w-0 flex-1">
                  <span className="block truncate">{recipient.name}</span>
                  <span className="mt-1 flex flex-wrap gap-1">
                    {bindingProviders.map((provider) => (
                      <Badge key={provider} variant="outline">
                        {CHANNEL_SIDE_LABELS[provider]}
                      </Badge>
                    ))}
                  </span>
                </span>
              </label>
            );
          })}
        </div>
      )}
    </div>
  );
}

export function ChannelDialog({
  open,
  plugins,
  accounts,
  recipients,
  channel,
  onOpenChange,
  onCreated,
  onSaved,
  onError,
}: {
  open: boolean;
  plugins: PluginInfo[];
  accounts: DeliveryAccount[];
  recipients: Recipient[];
  channel: Channel | null;
  onOpenChange: (open: boolean) => void;
  onCreated: (result: ChannelResultState) => void;
  onSaved: () => void | Promise<void>;
  onError: (message: string | null) => void;
}) {
  const initialized = useRef(false);
  const usableAccounts = sortAccounts(accounts.filter(isDeliveryAccountUsable));
  const qqAccounts = usableAccounts.filter((account) => account.provider === "qq");
  const wechatAccounts = usableAccounts.filter(
    (account) => account.provider === "wechat_ilink",
  );
  const selectablePlugins = plugins.filter(
    (plugin) =>
      (plugin.available && plugin.installed && plugin.enabled) ||
      plugin.id === channel?.hook_type,
  );

  const [hookType, setHookType] = useState("");
  const [authMode, setAuthMode] = useState<"signature" | "token">("signature");
  const [pushSource, setPushSource] = useState("");
  const [enabled, setEnabled] = useState(true);
  const [mode, setMode] = useState<ChannelMode>("single");
  const [singleAccountId, setSingleAccountId] = useState("");
  const [qqAccountId, setQqAccountId] = useState("");
  const [wechatAccountId, setWechatAccountId] = useState("");
  const [primaryProvider, setPrimaryProvider] = useState<ChannelSide>("qq");
  const [parallelShared, setParallelShared] = useState(true);
  const [selectedRecipientIds, setSelectedRecipientIds] = useState<number[]>([]);
  const [qqRecipientIds, setQqRecipientIds] = useState<number[]>([]);
  const [wechatRecipientIds, setWechatRecipientIds] = useState<number[]>([]);
  const [singleGroupOpenid, setSingleGroupOpenid] = useState("");
  const [qqGroupOpenid, setQqGroupOpenid] = useState("");
  const [pendingTtl, setPendingTtl] = useState("3600");
  const [fieldValues, setFieldValues] = useState<Record<string, string>>({});
  const [saving, setSaving] = useState(false);
  const [validationError, setValidationError] = useState<string | null>(null);

  useEffect(() => {
    if (!open) {
      initialized.current = false;
      return;
    }
    if (initialized.current) return;
    initialized.current = true;

    const nextMode = channel?.mode ?? "single";
    const singleDestination =
      channel?.destinations?.length === 1 ? channel.destinations[0] : undefined;
    const qqDestination = channelDestination(channel ?? {}, "qq");
    const wechatDestination = channelDestination(channel ?? {}, "wechat_ilink");
    const targetList = channel?.targets ?? [];
    const splitTargets = targetList.some(
      (target) => target.provider === "qq" || target.provider === "wechat",
    );
    const groupTarget = targetList.find((target) => target.target_kind === "qq_group");
    const nextParallelShared = nextMode !== "parallel" ? true : !splitTargets;

    setHookType(channel?.hook_type ?? selectablePlugins[0]?.id ?? "");
    setAuthMode(channel?.auth_mode ?? "signature");
    setPushSource(channel?.push_source ?? "");
    setEnabled(channel?.enabled ?? true);
    setMode(nextMode);
    setSingleAccountId(
      String(
        singleDestination?.delivery_account_id ??
          qqAccounts[0]?.id ??
          wechatAccounts[0]?.id ??
          "",
      ),
    );
    setQqAccountId(
      String(qqDestination?.delivery_account_id ?? qqAccounts[0]?.id ?? ""),
    );
    setWechatAccountId(
      String(
        wechatDestination?.delivery_account_id ?? wechatAccounts[0]?.id ?? "",
      ),
    );
    setPrimaryProvider(channel?.primary_provider ?? "qq");
    setParallelShared(nextParallelShared);
    setSingleGroupOpenid(groupTarget?.group_openid ?? groupTarget?.qq_group_openid ?? "");
    setQqGroupOpenid(groupTarget?.group_openid ?? groupTarget?.qq_group_openid ?? "");
    setPendingTtl(String(channel?.wechat_pending_ttl_seconds ?? 3600));
    setFieldValues({});
    setValidationError(null);

    if (nextMode === "parallel" && !nextParallelShared) {
      setQqRecipientIds(
        targetList
          .filter((target) => target.provider === "qq" && target.recipient_id)
          .map((target) => target.recipient_id as number),
      );
      setWechatRecipientIds(
        targetList
          .filter((target) => target.provider === "wechat" && target.recipient_id)
          .map((target) => target.recipient_id as number),
      );
      setSelectedRecipientIds([]);
    } else {
      setSelectedRecipientIds(
        targetList
          .filter(
            (target) =>
              target.target_kind === "recipient" && target.recipient_id != null,
          )
          .map((target) => target.recipient_id as number),
      );
      setQqRecipientIds([]);
      setWechatRecipientIds([]);
    }
  }, [open, channel, selectablePlugins, qqAccounts, wechatAccounts]);

  const selectedPlugin = plugins.find((plugin) => plugin.id === hookType);
  const channelFields = selectedPlugin?.channel_fields ?? [];
  const supportsTokenOnly = selectedPlugin?.supports_token_only ?? false;
  const singleAccount =
    usableAccounts.find((account) => String(account.id) === singleAccountId) ?? null;
  const qqAccount =
    qqAccounts.find((account) => String(account.id) === qqAccountId) ?? null;
  const wechatAccount =
    wechatAccounts.find((account) => String(account.id) === wechatAccountId) ?? null;
  const singleSide: ChannelSide | null =
    singleAccount?.provider === "wechat_ilink"
      ? "wechat"
      : singleAccount?.provider === "qq"
        ? "qq"
        : null;
  const includesWechat =
    mode !== "single" || singleAccount?.provider === "wechat_ilink";
  const singleTargetProvider: ChannelTarget["provider"] =
    singleSide === "wechat" ? "wechat" : "qq";
  const parsedPendingTtl = Number(pendingTtl);
  const pendingTtlValue =
    includesWechat &&
    Number.isInteger(parsedPendingTtl) &&
    parsedPendingTtl >= 0 &&
    parsedPendingTtl <= MAX_PENDING_TTL_SECONDS
      ? parsedPendingTtl
      : (channel?.wechat_pending_ttl_seconds ?? 3600);

  const singleEligible = recipients.filter(
    (recipient) =>
      recipient.enabled &&
      singleAccount &&
      singleSide &&
      recipientHasBinding(recipient, singleSide, singleAccount.id),
  );
  const qqEligible = recipients.filter(
    (recipient) =>
      recipient.enabled &&
      qqAccount &&
      recipientHasBinding(recipient, "qq", qqAccount.id),
  );
  const wechatEligible = recipients.filter(
    (recipient) =>
      recipient.enabled &&
      wechatAccount &&
      recipientHasBinding(recipient, "wechat", wechatAccount.id),
  );
  const bothEligible = recipients.filter(
    (recipient) =>
      recipient.enabled &&
      qqAccount &&
      wechatAccount &&
      recipientHasBinding(recipient, "qq", qqAccount.id) &&
      recipientHasBinding(recipient, "wechat", wechatAccount.id),
  );

  const currentEligible =
    mode === "single"
      ? singleEligible
      : mode === "failover" || parallelShared
        ? bothEligible
        : [];
  const currentSelected =
    mode === "single" || mode === "failover" || parallelShared
      ? selectedRecipientIds
      : [];
  const unavailableSelection =
    currentSelected.some(
      (id) => !currentEligible.some((recipient) => recipient.id === id),
    ) ||
    (mode === "parallel" &&
      !parallelShared &&
      (qqRecipientIds.some(
        (id) => !qqEligible.some((recipient) => recipient.id === id),
      ) ||
        wechatRecipientIds.some(
          (id) => !wechatEligible.some((recipient) => recipient.id === id),
        )));

  const hookTypeItems: SelectOption[] = selectablePlugins.map((plugin) => ({
    value: plugin.id,
    label: plugin.name,
  }));
  const authItems: SelectOption<"signature" | "token">[] = [
    { value: "signature", label: "签名校验（推荐）" },
    { value: "token", label: "仅 Token" },
  ];
  const accountItems: SelectOption[] = usableAccounts.map((account) => ({
    value: String(account.id),
    label: `${account.name} · ${
      account.provider === "wechat_ilink" ? "微信 iLink" : "QQ"
    }`,
  }));
  const qqAccountItems: SelectOption[] = qqAccounts.map((account) => ({
    value: String(account.id),
    label: `${account.name} · ${account.qq_appid || "QQ"}`,
  }));
  const wechatAccountItems: SelectOption[] = wechatAccounts.map((account) => ({
    value: String(account.id),
    label: `${account.name} · ${account.ilink_bot_id || "微信"}`,
  }));
  const primaryItems: SelectOption<ChannelSide>[] = [
    { value: "qq", label: "QQ 为主" },
    { value: "wechat", label: "微信为主" },
  ];

  function clearTargets() {
    setSelectedRecipientIds([]);
    setQqRecipientIds([]);
    setWechatRecipientIds([]);
    setSingleGroupOpenid("");
    setQqGroupOpenid("");
    setValidationError(null);
  }

  function changeMode(next: ChannelMode) {
    setMode(next);
    setPrimaryProvider("qq");
    setParallelShared(true);
    clearTargets();
  }

  function toggleRecipient(
    setValues: (updater: (current: number[]) => number[]) => void,
    id: number,
    checked: boolean,
  ) {
    setValues((current) =>
      checked
        ? current.includes(id)
          ? current
          : [...current, id]
        : current.filter((value) => value !== id),
    );
  }

  function buildTargets(): ChannelTarget[] {
    const targets: ChannelTarget[] = [];
    if (mode === "single") {
      const provider: ChannelTarget["provider"] =
        singleSide === "wechat" ? "wechat" : "qq";
      for (const recipientId of selectedRecipientIds) {
        targets.push({
          provider,
          target_kind: "recipient",
          recipient_id: recipientId,
        });
      }
      if (singleSide === "qq" && singleGroupOpenid.trim()) {
        targets.push({
          provider: "qq",
          target_kind: "qq_group",
          group_openid: singleGroupOpenid.trim(),
        });
      }
      return targets;
    }
    if (mode === "failover" || parallelShared) {
      return selectedRecipientIds.map((recipientId) => ({
        provider: "both" as const,
        target_kind: "recipient" as const,
        recipient_id: recipientId,
      }));
    }
    for (const recipientId of qqRecipientIds) {
      targets.push({ provider: "qq", target_kind: "recipient", recipient_id: recipientId });
    }
    if (qqGroupOpenid.trim()) {
      targets.push({
        provider: "qq",
        target_kind: "qq_group",
        group_openid: qqGroupOpenid.trim(),
      });
    }
    for (const recipientId of wechatRecipientIds) {
      targets.push({
        provider: "wechat",
        target_kind: "recipient",
        recipient_id: recipientId,
      });
    }
    return targets;
  }

  function validate(): string | null {
    if (!hookType) return "请选择钩子类型";
    if (
      includesWechat &&
      (!Number.isInteger(parsedPendingTtl) ||
        parsedPendingTtl < 0 ||
        parsedPendingTtl > MAX_PENDING_TTL_SECONDS)
    ) {
      return `微信待补发窗口需在 0 到 ${MAX_PENDING_TTL_SECONDS} 秒之间`;
    }
    if (mode === "single") {
      if (!singleAccount) return "请选择投递账号";
      if (
        singleSide === "qq" &&
        singleGroupOpenid.trim() &&
        !GROUP_OPENID_PATTERN.test(singleGroupOpenid.trim())
      ) {
        return "QQ 群 group_openid 只能包含字母、数字、下划线与连字符，且不超过 128 字符";
      }
      if (selectedRecipientIds.length === 0 && !(singleSide === "qq" && singleGroupOpenid.trim())) {
        return "单通道至少需要一个接收人或 QQ 群目标";
      }
    } else {
      if (!qqAccount) return "请选择 QQ 投递账号";
      if (!wechatAccount) return "请选择微信投递账号";
      if (mode === "failover" && selectedRecipientIds.length === 0) {
        return "主备通道至少需要一个具备 QQ 与微信双边绑定的接收人";
      }
      if (mode === "parallel" && parallelShared && selectedRecipientIds.length === 0) {
        return "并行共用目标至少需要一个双边绑定接收人";
      }
      if (mode === "parallel" && !parallelShared) {
        if (qqGroupOpenid.trim() && !GROUP_OPENID_PATTERN.test(qqGroupOpenid.trim())) {
          return "QQ 群 group_openid 只能包含字母、数字、下划线与连字符，且不超过 128 字符";
        }
        if (qqRecipientIds.length === 0 && !qqGroupOpenid.trim()) {
          return "并行分侧配置需要至少一个 QQ 目标";
        }
        if (wechatRecipientIds.length === 0) {
          return "并行分侧配置需要至少一个微信接收人";
        }
      }
    }
    if (unavailableSelection) {
      return "部分已选目标不再具备当前账号绑定，请重新选择目标";
    }
    if (buildTargets().length > 50) return "单条通道最多配置 50 个目标";
    return null;
  }

  async function saveChannel(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const invalid = validate();
    setValidationError(invalid);
    onError(null);
    if (invalid) return;

    const destinations: ChannelDestination[] = [];
    if (mode === "single" && singleAccount) {
      destinations.push({
        provider: singleAccount.provider,
        delivery_account_id: singleAccount.id,
      });
    } else {
      if (qqAccount) {
        destinations.push({ provider: "qq", delivery_account_id: qqAccount.id });
      }
      if (wechatAccount) {
        destinations.push({
          provider: "wechat_ilink",
          delivery_account_id: wechatAccount.id,
        });
      }
    }
    const targets = buildTargets();
    const commonBody = {
      enabled,
      mode,
      primary_provider: mode === "failover" ? primaryProvider : null,
      wechat_pending_ttl_seconds: pendingTtlValue,
      destinations,
      targets,
    };

    setSaving(true);
    try {
      if (channel) {
        await api(`/api/channels/${channel.id}`, {
          method: "PATCH",
          body: commonBody,
        });
        onOpenChange(false);
        await onSaved();
      } else {
        const extraFields: Record<string, string> = {};
        for (const field of channelFields) {
          const value = (fieldValues[field.key] ?? "").trim();
          if (value) extraFields[field.key] = value;
        }
        const result = await api<ChannelSecretResult>("/api/channels", {
          method: "POST",
          body: {
            hook_type: hookType,
            push_source: pushSource.trim(),
            auth_mode: authMode,
            ...commonBody,
            ...extraFields,
          },
        });
        onOpenChange(false);
        setFieldValues({});
        onCreated({
          webhookUrl: result.webhook_url ?? "",
          token: result.webhook_token ?? "",
          authMode: result.auth_mode,
          secret: result.secret,
          hookType,
          rotated: false,
        });
      }
    } catch (err) {
      onError(messageOf(err));
    } finally {
      setSaving(false);
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="grid-cols-[minmax(0,1fr)] max-h-[90dvh] overflow-y-auto sm:max-w-3xl">
        <DialogHeader>
          <DialogTitle className="flex flex-wrap items-center gap-2">
            {channel ? "编辑 Webhook 通道" : "新增 Webhook 通道"}
            {includesWechat ? <Badge variant="outline">微信实验性</Badge> : null}
          </DialogTitle>
          <DialogDescription>
            模式、投递账号和目标共同决定每次 Webhook 的投递路径；保存后只影响新 delivery。
          </DialogDescription>
        </DialogHeader>
        <form onSubmit={(event) => void saveChannel(event)}>
          <FieldGroup className="gap-6">
            <section className="flex flex-col gap-4">
              <div>
                <p className="font-heading text-base font-medium">1. Webhook 与认证</p>
                <p className="text-sm text-muted-foreground">
                  插件决定接入地址与签名方式，通道凭据只在创建或轮换时展示。
                </p>
              </div>
              <SelectField
                disabled={Boolean(channel)}
                id="channel-hook-type"
                label="钩子类型"
                options={hookTypeItems}
                value={hookType}
                onChange={(value) => {
                  setHookType(value);
                  setAuthMode("signature");
                  setFieldValues({});
                }}
              />
              {supportsTokenOnly && !channel ? (
                <SelectField
                  description={
                    authMode === "signature"
                      ? "请求需携带 X-QBot-Timestamp、X-QBot-Nonce 与 X-QBot-Signature。"
                      : "只校验 Webhook Token；建议配置投递 ID 请求头以启用防重放。"
                  }
                  id="channel-auth-mode"
                  label="认证方式"
                  options={authItems}
                  value={authMode}
                  onChange={setAuthMode}
                />
              ) : null}
              {!channel ? (
                <Field>
                  <FieldLabel htmlFor="channel-push-source">推送来源</FieldLabel>
                  <Input
                    id="channel-push-source"
                    maxLength={64}
                    placeholder="例如：订单系统 / 监控告警"
                    value={pushSource}
                    onChange={(event) => setPushSource(event.target.value)}
                  />
                  <FieldDescription>用于区分该 Webhook 的使用位置，可留空。</FieldDescription>
                </Field>
              ) : null}
            </section>

            <section className="flex flex-col gap-4 border-t pt-5">
              <div>
                <p className="font-heading text-base font-medium">2. 投递模式</p>
                <p className="text-sm text-muted-foreground">{MODE_DESCRIPTIONS[mode]}</p>
              </div>
              <SelectField
                id="channel-mode"
                label="模式"
                options={MODE_OPTIONS}
                value={mode}
                onChange={changeMode}
              />
              {mode === "failover" ? (
                <SelectField
                  id="channel-primary-provider"
                  label="主 provider"
                  options={primaryItems}
                  value={primaryProvider}
                  onChange={setPrimaryProvider}
                />
              ) : null}
              {mode === "parallel" ? (
                <div className="flex flex-col gap-2">
                  <Label>并行目标组织方式</Label>
                  <div className="flex flex-wrap gap-2">
                    <Button
                      size="sm"
                      type="button"
                      variant={parallelShared ? "default" : "outline"}
                      onClick={() => {
                        setParallelShared(true);
                        clearTargets();
                      }}
                    >
                      共用接收人
                    </Button>
                    <Button
                      size="sm"
                      type="button"
                      variant={!parallelShared ? "default" : "outline"}
                      onClick={() => {
                        setParallelShared(false);
                        clearTargets();
                      }}
                    >
                      分侧目标
                    </Button>
                  </div>
                  <FieldDescription>
                    共用接收人要求双边绑定；分侧目标可分别选择 QQ/微信接收人，QQ 侧还可加入群。
                  </FieldDescription>
                </div>
              ) : null}
              {includesWechat ? (
                <Field>
                  <FieldLabel htmlFor="channel-wechat-ttl">微信待补发窗口（秒）</FieldLabel>
                  <Input
                    id="channel-wechat-ttl"
                    max={MAX_PENDING_TTL_SECONDS}
                    min={0}
                    type="number"
                    value={pendingTtl}
                    onChange={(event) => setPendingTtl(event.target.value)}
                  />
                  <FieldDescription>
                    微信上下文过期后，在窗口内等待用户私聊恢复；默认 3600 秒，填
                    0 表示不保留待补发窗口。
                  </FieldDescription>
                </Field>
              ) : null}
            </section>

            <section className="flex flex-col gap-4 border-t pt-5">
              <div>
                <p className="font-heading text-base font-medium">3. 投递账号</p>
                <p className="text-sm text-muted-foreground">
                  主备与并行必须分别选择 QQ、微信账号；只有正常登录且启用的账号会出现在这里。
                </p>
              </div>
              {mode === "single" ? (
                <SelectField
                  id="channel-single-account"
                  label="投递账号"
                  options={accountItems}
                  placeholder="选择投递账号"
                  value={singleAccountId}
                  onChange={(value) => {
                    setSingleAccountId(value);
                    clearTargets();
                  }}
                  {...(accountItems.length === 0
                    ? {
                        description:
                          "还没有可用投递账号，请先到投递账号 Tab 创建并启用。",
                      }
                    : {})}
                />
              ) : (
                <div className="grid gap-4 sm:grid-cols-2">
                  <SelectField
                    id="channel-qq-account"
                    label="QQ 投递账号"
                    options={qqAccountItems}
                    placeholder="选择 QQ 账号"
                    value={qqAccountId}
                    onChange={(value) => {
                      setQqAccountId(value);
                      clearTargets();
                    }}
                  />
                  <SelectField
                    id="channel-wechat-account"
                    label="微信 iLink 投递账号"
                    options={wechatAccountItems}
                    placeholder="选择微信账号"
                    value={wechatAccountId}
                    onChange={(value) => {
                      setWechatAccountId(value);
                      clearTargets();
                    }}
                  />
                </div>
              )}
            </section>

            <section className="flex flex-col gap-4 border-t pt-5">
              <div>
                <p className="font-heading text-base font-medium">4. 目标</p>
                <p className="text-sm text-muted-foreground">
                  请求体中的平台目标字段已停用，投递始终读取这里保存的通道目标。
                </p>
              </div>

              {mode === "single" ? (
                <>
                  <RecipientPicker
                    emptyText={
                      singleAccount
                        ? `没有已绑定该账号的${CHANNEL_SIDE_LABELS[singleTargetProvider === "wechat" ? "wechat" : "qq"]}接收人`
                        : "请先选择投递账号"
                    }
                    recipients={singleEligible}
                    selected={selectedRecipientIds}
                    title={recipientPickerTitle(mode, singleAccount?.provider ?? null, true)}
                    onToggle={(id, checked) =>
                      toggleRecipient(setSelectedRecipientIds, id, checked)
                    }
                  />
                  {singleSide === "qq" ? (
                    <Field>
                      <FieldLabel htmlFor="channel-single-group">
                        QQ 群 group_openid（可选）
                      </FieldLabel>
                      <Input
                        id="channel-single-group"
                        placeholder="群 OpenID；只允许字母、数字、下划线与连字符"
                        value={singleGroupOpenid}
                        onChange={(event) => setSingleGroupOpenid(event.target.value)}
                      />
                    </Field>
                  ) : null}
                </>
              ) : null}

              {mode === "failover" ? (
                <RecipientPicker
                  emptyText="没有同时绑定所选 QQ 与微信账号的接收人；请先在接收人页完成双边绑定。"
                  recipients={bothEligible}
                  selected={selectedRecipientIds}
                  title="选择双边绑定的主备接收人"
                  onToggle={(id, checked) =>
                    toggleRecipient(setSelectedRecipientIds, id, checked)
                  }
                />
              ) : null}

              {mode === "parallel" && parallelShared ? (
                <RecipientPicker
                  emptyText="没有同时绑定所选 QQ 与微信账号的接收人；请先完成双边绑定。"
                  recipients={bothEligible}
                  selected={selectedRecipientIds}
                  title="选择并行共用接收人"
                  onToggle={(id, checked) =>
                    toggleRecipient(setSelectedRecipientIds, id, checked)
                  }
                />
              ) : null}

              {mode === "parallel" && !parallelShared ? (
                <div className="grid gap-4 lg:grid-cols-2">
                  <div className="flex flex-col gap-4">
                    <RecipientPicker
                      emptyText="没有绑定所选 QQ 账号的接收人"
                      recipients={qqEligible}
                      selected={qqRecipientIds}
                      title="QQ 侧接收人"
                      onToggle={(id, checked) =>
                        toggleRecipient(setQqRecipientIds, id, checked)
                      }
                    />
                    <Field>
                      <FieldLabel htmlFor="channel-parallel-group">
                        QQ 侧群 group_openid（可选）
                      </FieldLabel>
                      <Input
                        id="channel-parallel-group"
                        value={qqGroupOpenid}
                        onChange={(event) => setQqGroupOpenid(event.target.value)}
                      />
                    </Field>
                  </div>
                  <RecipientPicker
                    emptyText="没有绑定所选微信账号的接收人"
                    recipients={wechatEligible}
                    selected={wechatRecipientIds}
                    title="微信侧接收人"
                    onToggle={(id, checked) =>
                      toggleRecipient(setWechatRecipientIds, id, checked)
                    }
                  />
                </div>
              ) : null}

              {unavailableSelection ? (
                <Alert variant="destructive">
                  <AlertDescription>
                    部分已保存目标在当前账号下已无绑定，请重新勾选后再保存。
                  </AlertDescription>
                </Alert>
              ) : null}
              {mode === "failover" ? (
                <Alert>
                  <AlertTitle>主备约束</AlertTitle>
                  <AlertDescription>
                    主 leg 只会在失败后把具备另一侧绑定的接收人交给备用 leg；QQ 群目标不能进入主备通道。
                  </AlertDescription>
                </Alert>
              ) : null}
              {mode === "parallel" ? (
                <Alert>
                  <AlertTitle>并行提醒</AlertTitle>
                  <AlertDescription>
                    共用接收人会同时收到 QQ 与微信消息；某一侧失败不会阻止另一侧继续投递。
                  </AlertDescription>
                </Alert>
              ) : null}
            </section>

            {!channel && channelFields.length > 0 ? (
              <section className="flex flex-col gap-4 border-t pt-5">
                <div>
                  <p className="font-heading text-base font-medium">5. 插件字段</p>
                  <p className="text-sm text-muted-foreground">
                    这些字段属于入站插件配置，创建通道时一并保存。
                  </p>
                </div>
                {channelFields.map((field) => (
                  <Field key={field.key}>
                    <FieldLabel htmlFor={`channel-${field.key}`}>{field.label}</FieldLabel>
                    {field.kind === "textarea" ? (
                      <Textarea
                        id={`channel-${field.key}`}
                        value={fieldValues[field.key] ?? ""}
                        onChange={(event) =>
                          setFieldValues((previous) => ({
                            ...previous,
                            [field.key]: event.target.value,
                          }))
                        }
                      />
                    ) : (
                      <Input
                        autoComplete={field.kind === "secret" ? "new-password" : undefined}
                        id={`channel-${field.key}`}
                        placeholder={field.required ? "" : "留空时自动生成"}
                        type={field.kind === "secret" ? "password" : "text"}
                        value={fieldValues[field.key] ?? ""}
                        onChange={(event) =>
                          setFieldValues((previous) => ({
                            ...previous,
                            [field.key]: event.target.value,
                          }))
                        }
                      />
                    )}
                    {field.help ? <FieldDescription>{field.help}</FieldDescription> : null}
                  </Field>
                ))}
              </section>
            ) : null}

            {includesWechat ? (
              <Alert>
                <AlertTitle>微信 iLink 为实验性能力</AlertTitle>
                <AlertDescription>
                  上线前请用真实微信完成扫码、私聊绑定、测试消息与上下文失效恢复；微信 target
                  返回成功但无消息 ID 时会记录为黄色“已送达（未确认）”。
                </AlertDescription>
              </Alert>
            ) : null}

            <div className="flex items-center gap-2 border-t pt-5">
              <Switch checked={enabled} id="channel-enabled" onCheckedChange={setEnabled} />
              <Label htmlFor="channel-enabled">
                {channel ? "保存后保持启用" : "创建后立即启用"}
              </Label>
            </div>

            {validationError ? (
              <Alert variant="destructive">
                <AlertDescription>{validationError}</AlertDescription>
              </Alert>
            ) : null}

            <div className="flex flex-wrap justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                取消
              </Button>
              <Button disabled={saving} type="submit">
                {saving ? "保存中…" : channel ? "保存配置" : "创建通道"}
              </Button>
            </div>
          </FieldGroup>
        </form>
      </DialogContent>
    </Dialog>
  );
}
