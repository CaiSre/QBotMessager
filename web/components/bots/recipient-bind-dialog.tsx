"use client";

import { useEffect, useMemo, useRef, useState } from "react";
import QRCode from "qrcode";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { ConfirmDialog } from "@/components/ui";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { useConfirm } from "@/hooks/use-confirm";
import { api, isConflict, messageOf } from "@/lib/api";
import {
  bindingAccountName,
  bindingFor,
  bindingMask,
  deliveryAccountState,
  isDeliveryAccountUsable,
} from "@/lib/delivery";
import { formatDateTime } from "@/lib/format";
import { useApi } from "@/lib/hooks";
import {
  CHANNEL_SIDE_LABELS,
  type BindingProvider,
  type DeliveryAccount,
  type Recipient,
  type RecipientBinding,
  type RecipientBindingSession,
} from "@/lib/types";

const BIND_POLL_MS = 2000;

function bindingTerminal(status: string): boolean {
  return ["bound", "expired", "conflict", "blocked", "invalidated", "error"].includes(status);
}

function bindingStatusText(session: RecipientBindingSession): string {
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

function mergeBindingSession(
  initial: RecipientBindingSession | null,
  latest: RecipientBindingSession | null,
): RecipientBindingSession | null {
  if (!initial) return latest;
  if (!latest) return initial;
  return {
    ...initial,
    ...latest,
    // 查询接口按安全契约不返回一次性凭据；轮询时继续展示创建响应中的码和链接。
    code: latest.code ?? initial.code ?? null,
    url: latest.url ?? initial.url ?? null,
    message: latest.message ?? initial.message ?? null,
  };
}

export function RecipientBindDialog({
  open,
  recipient,
  accounts,
  onOpenChange,
  onChanged,
}: {
  open: boolean;
  recipient: Recipient | null;
  accounts: DeliveryAccount[];
  onOpenChange: (open: boolean) => void;
  onChanged: () => void | Promise<void>;
}) {
  const eligibleByProvider: Record<BindingProvider, DeliveryAccount[]> = {
    qq: accounts.filter(
      (account) => account.provider === "qq" && isDeliveryAccountUsable(account),
    ),
    wechat: accounts.filter(
      (account) =>
        account.provider === "wechat_ilink" && isDeliveryAccountUsable(account),
    ),
  };
  const defaultProvider: BindingProvider =
    eligibleByProvider.qq.length > 0 || eligibleByProvider.wechat.length === 0
      ? "qq"
      : "wechat";

  const [provider, setProvider] = useState<BindingProvider>(defaultProvider);
  const [accountId, setAccountId] = useState("");
  const [session, setSession] = useState<RecipientBindingSession | null>(null);
  const [creating, setCreating] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [conflict, setConflict] = useState(false);
  const [qrImage, setQrImage] = useState<string | null>(null);
  const [polling, setPolling] = useState(false);
  const [keepaliveValues, setKeepaliveValues] = useState<Record<string, boolean>>({});
  const [keepaliveSaving, setKeepaliveSaving] = useState<string | null>(null);
  const [keepaliveMessage, setKeepaliveMessage] = useState<{
    kind: "success" | "error";
    text: string;
  } | null>(null);
  const boundRef = useRef(false);
  const confirm = useConfirm(setError);

  const eligible = eligibleByProvider[provider];
  const selectedAccount =
    eligible.find((account) => String(account.id) === accountId) ?? null;
  const existingBinding =
    recipient && selectedAccount
      ? bindingFor(recipient, provider, selectedAccount.id)
      : undefined;

  const sessionPath =
    open && recipient && session
      ? `/api/recipients/${recipient.id}/binding-sessions/${session.id}`
      : null;
  const live = useApi<RecipientBindingSession>(sessionPath, {
    refreshInterval: sessionPath && polling ? BIND_POLL_MS : 0,
    keepPreviousData: false,
  });
  const latest = useMemo(
    () => mergeBindingSession(session, live.data),
    [session, live.data],
  );

  useEffect(() => {
    if (!open) return;
    setProvider(defaultProvider);
    setAccountId("");
    setSession(null);
    setCreating(false);
    setError(null);
    setConflict(false);
    setQrImage(null);
    setPolling(false);
    setKeepaliveValues({});
    setKeepaliveSaving(null);
    setKeepaliveMessage(null);
    boundRef.current = false;
  }, [open, recipient, defaultProvider]);

  useEffect(() => {
    if (!open || eligible.length === 0) {
      setAccountId("");
      return;
    }
    if (!eligible.some((account) => String(account.id) === accountId)) {
      setAccountId(String(eligible[0]?.id ?? ""));
    }
  }, [open, eligible, accountId]);

  useEffect(() => {
    if (!open || !latest) return;
    if (bindingTerminal(latest.status)) setPolling(false);
  }, [open, latest]);

  useEffect(() => {
    if (!latest?.url) {
      setQrImage(null);
      return;
    }
    let cancelled = false;
    void QRCode.toDataURL(latest.url, { width: 240, margin: 1 })
      .then((image) => {
        if (!cancelled) setQrImage(image);
      })
      .catch(() => {
        if (!cancelled) setError("QQ 绑定二维码生成失败");
      });
    return () => {
      cancelled = true;
    };
  }, [latest?.url]);

  useEffect(() => {
    if (!open || latest?.status !== "bound" || boundRef.current) return;
    boundRef.current = true;
    void Promise.resolve(onChanged()).catch((err: unknown) => {
      setError(messageOf(err));
    });
  }, [open, latest, onChanged]);

  async function beginSession() {
    if (!recipient || !selectedAccount) {
      setError("请选择已启用且登录正常的投递账号");
      return;
    }
    setCreating(true);
    setError(null);
    setConflict(false);
    setSession(null);
    setQrImage(null);
    try {
      const created = await api<RecipientBindingSession>(
        `/api/recipients/${recipient.id}/bindings/${provider}`,
        {
          method: "POST",
          body: { delivery_account_id: selectedAccount.id },
        },
      );
      setSession(created);
      setPolling(!bindingTerminal(created.status));
    } catch (err) {
      setConflict(isConflict(err));
      setError(messageOf(err));
    } finally {
      setCreating(false);
    }
  }

  function startBinding() {
    if (!recipient || !selectedAccount) {
      setError("请选择投递账号");
      return;
    }
    if (existingBinding) {
      confirm.ask({
        title: "重新绑定平台账号",
        confirmLabel: "解绑并继续",
        description: `「${recipient.name}」已在「${bindingAccountName(existingBinding, accounts)}」绑定 ${CHANNEL_SIDE_LABELS[provider]}。继续会先解除旧绑定，再生成新的绑定会话。`,
        action: async () => {
          await api(
            `/api/recipients/${recipient.id}/bindings/${provider}/${selectedAccount.id}`,
            { method: "DELETE" },
          );
          await onChanged();
          await beginSession();
        },
      });
      return;
    }
    void beginSession();
  }

  function unbind(deliveryAccountId: number, bindingProvider: BindingProvider) {
    if (!recipient) return;
    const bindingAccount = accounts.find((account) => account.id === deliveryAccountId);
    confirm.ask({
      title: "解除平台绑定",
      description: `解除「${recipient.name}」在「${bindingAccount?.name ?? `账号 #${deliveryAccountId}`}」的 ${CHANNEL_SIDE_LABELS[bindingProvider]} 绑定？微信上下文与待激活状态会一并清理。`,
      action: async () => {
        await api(
          `/api/recipients/${recipient.id}/bindings/${bindingProvider}/${deliveryAccountId}`,
          { method: "DELETE" },
        );
        await onChanged();
      },
    });
  }

  async function updateKeepalive(binding: RecipientBinding, enabled: boolean) {
    if (!recipient || binding.provider !== "wechat") return;
    const bindingKey = `${binding.provider}-${binding.delivery_account_id}`;
    const previous =
      keepaliveValues[bindingKey] ?? binding.keepalive_enabled === true;
    setKeepaliveSaving(bindingKey);
    setKeepaliveMessage(null);
    setKeepaliveValues((current) => ({ ...current, [bindingKey]: enabled }));
    try {
      await api(
        `/api/recipients/${recipient.id}/bindings/wechat/${binding.delivery_account_id}`,
        {
          method: "PATCH",
          body: { keepalive_enabled: enabled },
        },
      );
      setKeepaliveMessage({
        kind: "success",
        text: enabled ? "保活提醒已开启" : "保活提醒已关闭",
      });
      void Promise.resolve(onChanged()).catch(() => undefined);
    } catch (err) {
      setKeepaliveValues((current) => ({
        ...current,
        [bindingKey]: previous,
      }));
      setKeepaliveMessage({ kind: "error", text: messageOf(err) });
    } finally {
      setKeepaliveSaving(null);
    }
  }

  const providerItems = (["qq", "wechat"] as BindingProvider[]).map((value) => ({
    value,
    label: `${CHANNEL_SIDE_LABELS[value]}（${eligibleByProvider[value].length} 个可用账号）`,
  }));
  const accountItems = eligible.map((account) => ({
    value: String(account.id),
    label: `${account.name} · ${deliveryAccountState(account) === "active" ? "正常" : "不可用"}`,
  }));
  const bindings = recipient && Array.isArray(recipient.bindings) ? recipient.bindings : [];

  return (
    <>
      <Dialog open={open} onOpenChange={onOpenChange}>
        <DialogContent className="grid-cols-[minmax(0,1fr)] sm:max-w-xl">
          <DialogHeader>
            <DialogTitle>绑定平台账号 · {recipient?.name ?? ""}</DialogTitle>
            <DialogDescription>
              先选择投递账号，再生成一次性绑定码。QQ 需扫码或单聊发送绑定码；微信需用目标微信私聊机器人发送绑定码。
            </DialogDescription>
          </DialogHeader>

          {bindings.length > 0 ? (
            <div className="flex flex-col gap-2">
              <p className="text-sm font-medium">当前绑定</p>
              {bindings.map((binding) => {
                const bindingKey = `${binding.provider}-${binding.delivery_account_id}`;
                const keepaliveChecked =
                  keepaliveValues[bindingKey] ??
                  binding.keepalive_enabled === true;
                return (
                  <div
                    className="flex flex-wrap items-center gap-2 rounded-2xl border px-3 py-2 text-sm"
                    key={bindingKey}
                  >
                    <Badge variant="outline">
                      {CHANNEL_SIDE_LABELS[binding.provider]}
                    </Badge>
                    <span>{bindingAccountName(binding, accounts)}</span>
                    <code className="text-muted-foreground">{bindingMask(binding)}</code>
                    {binding.provider === "wechat" ? (
                      <div className="ml-auto flex items-center gap-2">
                        <Switch
                          checked={keepaliveChecked}
                          disabled={keepaliveSaving !== null}
                          id={`keepalive-${bindingKey}`}
                          onCheckedChange={(checked) =>
                            void updateKeepalive(binding, checked)
                          }
                        />
                        <FieldLabel
                          className="text-xs font-normal"
                          htmlFor={`keepalive-${bindingKey}`}
                        >
                          保活提醒
                        </FieldLabel>
                      </div>
                    ) : null}
                    <Button
                      className={binding.provider === "wechat" ? undefined : "ml-auto"}
                      size="xs"
                      variant="ghost"
                      onClick={() =>
                        unbind(binding.delivery_account_id, binding.provider)
                      }
                    >
                      解绑
                    </Button>
                  </div>
                );
              })}
            </div>
          ) : null}
          {keepaliveMessage ? (
            <Alert
              variant={keepaliveMessage.kind === "error" ? "destructive" : "default"}
            >
              <AlertDescription>{keepaliveMessage.text}</AlertDescription>
            </Alert>
          ) : null}

          <FieldGroup className="gap-4">
            <div className="grid gap-4 sm:grid-cols-2">
              <div className="flex flex-col gap-2">
                <FieldLabel htmlFor="binding-provider">平台</FieldLabel>
                <Select
                  items={providerItems}
                  value={provider}
                  onValueChange={(value) => {
                    if (value !== "qq" && value !== "wechat") return;
                    setProvider(value);
                    setSession(null);
                    setQrImage(null);
                    setError(null);
                    setConflict(false);
                    setAccountId(
                      eligibleByProvider[value][0]
                        ? String(eligibleByProvider[value][0]?.id)
                        : "",
                    );
                  }}
                >
                  <SelectTrigger className="w-full" id="binding-provider">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent alignItemWithTrigger={false}>
                    <SelectGroup>
                      {providerItems.map((item) => (
                        <SelectItem key={item.value} value={item.value}>
                          {item.label}
                        </SelectItem>
                      ))}
                    </SelectGroup>
                  </SelectContent>
                </Select>
              </div>
              <div className="flex flex-col gap-2">
                <FieldLabel htmlFor="binding-account">投递账号</FieldLabel>
                <Select
                  items={accountItems}
                  value={accountId}
                  onValueChange={(value) => {
                    setAccountId(String(value));
                    setSession(null);
                    setQrImage(null);
                    setError(null);
                    setConflict(false);
                  }}
                >
                  <SelectTrigger className="w-full" id="binding-account">
                    <SelectValue placeholder="选择账号" />
                  </SelectTrigger>
                  <SelectContent alignItemWithTrigger={false}>
                    <SelectGroup>
                      {accountItems.map((item) => (
                        <SelectItem key={item.value} value={item.value}>
                          {item.label}
                        </SelectItem>
                      ))}
                    </SelectGroup>
                  </SelectContent>
                </Select>
              </div>
            </div>
            {eligible.length === 0 ? (
              <Alert variant="destructive">
                <AlertDescription>
                  没有可用的{CHANNEL_SIDE_LABELS[provider]}账号。请先在投递账号中创建、启用并完成微信扫码登录。
                </AlertDescription>
              </Alert>
            ) : null}
            {existingBinding ? (
              <Alert>
                <AlertDescription>
                  当前接收人已在此账号绑定{CHANNEL_SIDE_LABELS[provider]}。重新绑定会先解除旧绑定，系统会再次请求确认。
                </AlertDescription>
              </Alert>
            ) : null}

            {latest ? (
              <div className="flex flex-col items-center gap-3">
                {latest.provider === "qq" && qrImage ? (
                  <img
                    alt="QQ 绑定二维码"
                    className="rounded-2xl border bg-white p-2"
                    height={240}
                    src={qrImage}
                    width={240}
                  />
                ) : null}
                {latest.code ? (
                  <div className="rounded-2xl bg-muted px-4 py-3 text-center">
                    <p className="text-sm text-muted-foreground">
                      {latest.provider === "qq"
                        ? "已添加机器人时，在 QQ 单聊发送："
                        : "用目标微信私聊机器人，直接发送绑定码："}
                    </p>
                    <code className="mt-1 block font-mono text-xl tracking-[0.2em]">
                      {latest.provider === "qq" ? `绑定 ${latest.code}` : latest.code}
                    </code>
                  </div>
                ) : null}
                <Alert
                  variant={
                    latest.status === "bound"
                      ? "default"
                      : bindingTerminal(latest.status)
                        ? "destructive"
                        : "default"
                  }
                >
                  <AlertTitle>
                    {latest.status === "bound"
                      ? "绑定成功"
                      : bindingTerminal(latest.status)
                        ? "绑定未完成"
                        : "等待绑定"}
                  </AlertTitle>
                  <AlertDescription>{bindingStatusText(latest)}</AlertDescription>
                </Alert>
                <div className="flex flex-wrap items-center justify-center gap-2 text-sm text-muted-foreground">
                  <span>
                    状态：<code>{latest.status}</code>
                  </span>
                  {latest.expires_at ? (
                    <span>有效期至 {formatDateTime(latest.expires_at)}</span>
                  ) : null}
                  {latest.failure_count ? (
                    <span>错误次数 {latest.failure_count}/5</span>
                  ) : null}
                </div>
                {latest.status === "bound" ? (
                  <p className="text-sm">
                    已绑定：
                    <code>
                      {latest.binding
                        ? bindingMask(latest.binding)
                        : latest.platform_user_id_masked || "已脱敏"}
                    </code>
                  </p>
                ) : null}
              </div>
            ) : null}

            {error ? (
              <Alert variant="destructive">
                <AlertDescription>
                  {error}
                  {conflict
                    ? " 如果该平台账号已绑定其他接收人，请到原接收人处解绑后再试。"
                    : ""}
                </AlertDescription>
              </Alert>
            ) : null}
            {live.error ? (
              <FieldDescription className="text-destructive">
                状态轮询暂时失败：{live.error}
              </FieldDescription>
            ) : null}
          </FieldGroup>

          <DialogFooter>
            {latest?.status !== "bound" ? (
              <Button
                disabled={creating || !selectedAccount}
                onClick={startBinding}
              >
                {creating
                  ? "生成中…"
                  : latest && !bindingTerminal(latest.status)
                    ? "重新生成绑定码"
                    : "生成绑定码"}
              </Button>
            ) : null}
            <Button variant="outline" onClick={() => onOpenChange(false)}>
              关闭
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
      <ConfirmDialog {...confirm.dialogProps} />
    </>
  );
}
