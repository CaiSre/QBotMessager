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
import { ChevronDown } from "lucide-react";
import { api, messageOf } from "@/lib/api";
import {
  MAX_CHANNEL_TARGETS,
  buildChannelTargets,
  channelPatch,
  readChannelTargets,
  unavailableRecipients,
} from "@/lib/channel-form";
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
  type DeliveryAccount,
  type DeliveryProvider,
  type PluginInfo,
  type Recipient,
  type ChannelSecretResult,
} from "@/lib/types";
import type { ChannelResultState } from "./channel-result-dialog";

type ModeSelection = ChannelMode | "";

const MODE_OPTIONS: SelectOption<ModeSelection>[] = [
  { value: "single", label: "单通道" },
  { value: "failover", label: "主备（按接收人切换）" },
];

const MODE_DESCRIPTIONS: Record<ModeSelection, string> = {
  "": "旧并行模式已移除，请选择单通道或主备并确认目标后保存。",
  single: "使用一个投递账号发送消息。QQ 账号支持接收人和群，也可以只发到群。",
  failover:
    "主通道投递失败时，使用备用通道向已绑定两个账号的接收人补发。主备模式不支持 QQ 群。",
};

const MAX_PENDING_TTL_SECONDS = 30 * 24 * 60 * 60;

function sortAccounts(accounts: DeliveryAccount[]): DeliveryAccount[] {
  return [...accounts].sort((left, right) => left.name.localeCompare(right.name, "zh-CN"));
}

function recipientPickerTitle(
  mode: ChannelMode,
  singleProvider: DeliveryProvider | null,
): string {
  if (mode === "single") {
    return singleProvider === "wechat_ilink" ? "选择微信接收人" : "选择 QQ 接收人";
  }
  return "选择双边绑定的接收人";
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
        <p className="text-sm text-muted-foreground">{emptyText}</p>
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
  error,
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
  error: string | null;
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
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [pushSource, setPushSource] = useState("");
  const [enabled, setEnabled] = useState(true);
  const [mode, setMode] = useState<ModeSelection>("single");
  const [legacyParallel, setLegacyParallel] = useState(false);
  const [singleAccountId, setSingleAccountId] = useState("");
  const [qqAccountId, setQqAccountId] = useState("");
  const [wechatAccountId, setWechatAccountId] = useState("");
  const [primaryProvider, setPrimaryProvider] = useState<ChannelSide>("qq");
  const [selectedRecipientIds, setSelectedRecipientIds] = useState<number[]>([]);
  const [groups, setGroups] = useState<string[]>([]);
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

    const isLegacyParallel =
      channel?.mode === "parallel" || channel?.migration_required === true;
    const nextMode: ModeSelection = isLegacyParallel
      ? ""
      : channel?.mode === "failover"
        ? "failover"
        : "single";
    const singleDestination =
      channel?.destinations?.length === 1 ? channel.destinations[0] : undefined;
    const qqDestination = channelDestination(channel ?? {}, "qq");
    const wechatDestination = channelDestination(channel ?? {}, "wechat_ilink");
    const targets = readChannelTargets(channel?.targets ?? []);

    const initialHookType = channel?.hook_type ?? selectablePlugins[0]?.id ?? "";
    const initialPlugin = selectablePlugins.find((plugin) => plugin.id === initialHookType);
    setHookType(initialHookType);
    setAuthMode(
      channel?.auth_mode ?? (initialPlugin?.supports_token_only ? "token" : "signature"),
    );
    setAdvancedOpen(false);
    setPushSource(channel?.push_source ?? "");
    setEnabled(channel?.enabled ?? true);
    setMode(nextMode);
    setLegacyParallel(isLegacyParallel);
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
    setGroups(targets.groups);
    setPendingTtl(String(channel?.wechat_pending_ttl_seconds ?? 3600));
    setFieldValues({});
    setValidationError(null);

    setSelectedRecipientIds(targets.recipientIds);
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
    mode === "failover" ||
    (mode === "single"
      ? singleAccount?.provider === "wechat_ilink"
      : wechatAccount !== null);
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
      : mode === "failover"
        ? bothEligible
        : [];
  const unavailable = unavailableRecipients(
    mode ? selectedRecipientIds : [],
    currentEligible,
    recipients,
  );

  const hookTypeItems: SelectOption[] = selectablePlugins.map((plugin) => ({
    value: plugin.id,
    label: plugin.name,
  }));
  const authItems: SelectOption<"signature" | "token">[] = [
    { value: "token", label: "仅 Token（默认）" },
    { value: "signature", label: "签名校验（高级）" },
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
    setGroups([]);
    setValidationError(null);
  }

  function changeMode(next: ModeSelection) {
    if (!next) return;
    setMode(next);
    setPrimaryProvider("qq");
    setLegacyParallel(false);
    clearTargets();
  }

  function toggleRecipient(id: number, checked: boolean) {
    setValidationError(null);
    setSelectedRecipientIds((current) =>
      checked
        ? current.includes(id) ? current : [...current, id]
        : current.filter((value) => value !== id),
    );
  }

  function validate(): string | null {
    if (!hookType) return "请选择钩子类型";
    if (!mode) return "旧并行模式已移除，请选择单通道或主备后再保存";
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
    } else {
      if (!qqAccount) return "请选择 QQ 投递账号";
      if (!wechatAccount) return "请选择微信投递账号";
    }
    if (unavailable.length) return "请先移除不可用的接收人，或恢复其绑定后再保存";
    return null;
  }

  async function saveChannel(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const invalid = validate();
    setValidationError(invalid);
    onError(null);
    if (invalid) return;
    if (!mode) return;
    const selectedMode = mode;
    const provider = mode === "failover" ? "both" : singleSide;
    if (!provider) return;
    const targets = buildChannelTargets(provider, selectedRecipientIds, groups);
    if (typeof targets === "string") {
      setValidationError(targets);
      return;
    }

    const destinations: ChannelDestination[] = [];
    if (selectedMode === "single" && singleAccount) {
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
    const commonBody = {
      enabled,
      mode: selectedMode,
      primary_provider: selectedMode === "failover" ? primaryProvider : null,
      wechat_pending_ttl_seconds: pendingTtlValue,
      destinations,
      targets,
    };

    setSaving(true);
    try {
      if (channel) {
        await api(`/api/channels/${channel.id}`, {
          method: "PATCH",
          body: channelPatch(channel, commonBody),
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
      <DialogContent className="flex max-h-[90dvh] flex-col gap-0 overflow-hidden p-0 sm:max-w-3xl">
        <DialogHeader className="min-w-0 shrink-0 border-b pt-6 pr-14 pb-4 pl-6">
          <DialogTitle>
            {channel ? "编辑 Webhook 通道" : "新增 Webhook 通道"}
          </DialogTitle>
          <DialogDescription>
            模式、投递账号和目标共同决定每次 Webhook 的投递路径；保存后只影响新消息。
          </DialogDescription>
        </DialogHeader>
        <form
          className="min-h-0 min-w-0 flex-1 overflow-y-auto overscroll-contain px-6 pt-5 pb-6"
          onSubmit={(event) => void saveChannel(event)}
        >
          {legacyParallel ? (
            <Alert className="mb-5" variant="destructive">
              <AlertTitle>旧并行模式，需迁移</AlertTitle>
              <AlertDescription>
                并行模式已移除，该通道已停止接收新投递。请明确选择“单通道”或“主备”，确认账号与目标后再保存；系统不会自动映射旧并行语义。
              </AlertDescription>
            </Alert>
          ) : null}
          <FieldGroup className="gap-6">
            <section className="flex flex-col gap-4">
              <div>
                <p className="font-heading text-base font-medium">1. Webhook 与认证</p>
                <p className="text-sm text-muted-foreground">
                  插件决定接入地址与认证方式，通道凭据只在创建或轮换时展示。
                </p>
              </div>
              <SelectField
                disabled={Boolean(channel)}
                id="channel-hook-type"
                label="钩子类型"
                options={hookTypeItems}
                value={hookType}
                onChange={(value) => {
                  const nextPlugin = plugins.find((plugin) => plugin.id === value);
                  setHookType(value);
                  setAuthMode(
                    nextPlugin?.supports_token_only ? "token" : "signature",
                  );
                  setFieldValues({});
                }}
              />
              {supportsTokenOnly && !channel ? (
                <div className="rounded-xl border">
                  <button
                    aria-expanded={advancedOpen}
                    className="flex w-full items-center justify-between gap-2 px-3 py-2 text-sm font-medium"
                    type="button"
                    onClick={() => setAdvancedOpen((open) => !open)}
                  >
                    高级选项
                    <ChevronDown
                      aria-hidden="true"
                      className={`size-4 transition-transform ${
                        advancedOpen ? "rotate-180" : ""
                      }`}
                    />
                  </button>
                  {advancedOpen ? (
                    <div className="border-t px-3 py-3">
                      <SelectField
                        description={
                          authMode === "signature"
                            ? "请求需携带 X-QBot-Timestamp、X-QBot-Nonce 与 X-QBot-Signature。"
                            : "只校验 Webhook Token（X-Webhook-Token 或 Authorization: Bearer），无需签名头或投递 ID 请求头；如携带投递 ID 请求头或 X-QBot-Nonce，将用于防重放去重。"
                        }
                        id="channel-auth-mode"
                        label="认证方式"
                        options={authItems}
                        value={authMode}
                        onChange={setAuthMode}
                      />
                    </div>
                  ) : null}
                </div>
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
                {...(legacyParallel
                  ? { placeholder: "请选择迁移后的模式" }
                  : {})}
              />
              {mode === "failover" ? (
                <SelectField
                  id="channel-primary-provider"
                  label="主通道"
                  options={primaryItems}
                  value={primaryProvider}
                  onChange={setPrimaryProvider}
                />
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
                  主备必须分别选择 QQ、微信账号；只有正常登录且启用的账号会出现在这里。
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

              {mode ? (
                <RecipientPicker
                  emptyText={
                    mode === "failover"
                      ? "请先为接收人绑定所选的 QQ 和微信账号。"
                      : singleSide === "qq"
                        ? "暂无已绑定的 QQ 接收人，可直接在下方填写群 OpenID。"
                        : singleSide === "wechat"
                          ? "请先为接收人绑定所选微信账号。"
                          : "请先选择投递账号"
                  }
                  recipients={currentEligible}
                  selected={selectedRecipientIds}
                  title={recipientPickerTitle(mode, singleAccount?.provider ?? null)}
                  onToggle={toggleRecipient}
                />
              ) : null}
              {unavailable.length > 0 ? (
                <Alert variant="destructive">
                  <AlertTitle>以下接收人不可用，请移除或恢复绑定</AlertTitle>
                  <AlertDescription>
                    {unavailable.map(({ id, name, reason }) => (
                      <div key={id} className="flex items-center justify-between gap-2">
                        <span className="min-w-0 break-all">{name}（{reason}）</span>
                        <Button
                          aria-label={`移除接收人 ${name}`}
                          size="sm"
                          type="button"
                          variant="outline"
                          onClick={() => toggleRecipient(id, false)}
                        >
                          移除
                        </Button>
                      </div>
                    ))}
                  </AlertDescription>
                </Alert>
              ) : null}
              {mode === "single" && singleSide === "qq" ? (
                <Field>
                  <FieldLabel htmlFor="channel-single-group">QQ 群 OpenID（可选）</FieldLabel>
                  {(groups.length ? groups : [""]).map((value, index, rows) => (
                    <div key={index} className="flex items-center gap-2">
                      <Input
                        aria-label={`第 ${index + 1} 个 QQ 群 OpenID`}
                        id={index === 0 ? "channel-single-group" : `channel-group-${index}`}
                        placeholder="输入群 OpenID"
                        value={value}
                        onChange={(event) => {
                          const next = event.target.value;
                          setValidationError(null);
                          setGroups(rows.map((item, i) => i === index ? next : item));
                        }}
                      />
                      {groups.length > 0 ? (
                        <Button
                          aria-label={`移除第 ${index + 1} 个 QQ 群`}
                          size="sm"
                          type="button"
                          variant="outline"
                          onClick={() => {
                            setValidationError(null);
                            setGroups(groups.filter((_, i) => i !== index));
                          }}
                        >
                          移除
                        </Button>
                      ) : null}
                    </div>
                  ))}
                  <FieldDescription>可只填写群 OpenID，无需创建接收人。</FieldDescription>
                  <Button
                    className="self-start"
                    disabled={
                      groups.length === 0 || groups.some((group) => !group.trim()) ||
                      groups.length + selectedRecipientIds.length >= MAX_CHANNEL_TARGETS
                    }
                    size="sm"
                    type="button"
                    variant="outline"
                    onClick={() => setGroups([...groups, ""])}
                  >
                    添加 QQ 群
                  </Button>
                </Field>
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
                <AlertTitle>微信 iLink 说明</AlertTitle>
                <AlertDescription>
                  微信返回成功但无消息 ID 时会记录为“已送达（未确认）”。
                </AlertDescription>
              </Alert>
            ) : null}

            <div className="flex items-center gap-2 border-t pt-5">
              <Switch checked={enabled} id="channel-enabled" onCheckedChange={setEnabled} />
              <Label htmlFor="channel-enabled">
                {channel ? "保存后保持启用" : "创建后立即启用"}
              </Label>
            </div>

            {validationError || error ? (
              <Alert variant="destructive">
                <AlertDescription>{validationError ?? error}</AlertDescription>
              </Alert>
            ) : null}

            <div className="flex flex-wrap justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                取消
              </Button>
              <Button disabled={saving || !mode} type="submit">
                {saving ? "保存中…" : channel ? "保存配置" : "创建通道"}
              </Button>
            </div>
          </FieldGroup>
        </form>
      </DialogContent>
    </Dialog>
  );
}
