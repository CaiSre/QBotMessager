"use client";

import { useEffect, useState, type FormEvent } from "react";

import { Alert, AlertDescription } from "@/components/ui/alert";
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
  FieldError,
  FieldGroup,
  FieldLabel,
} from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { api, messageOf } from "@/lib/api";
import type { DeliveryAccount, DeliveryProvider } from "@/lib/types";

interface AccountForm {
  name: string;
  appid: string;
  secret: string;
  host: string;
  enabled: boolean;
}

const EMPTY_ACCOUNT: AccountForm = {
  name: "",
  appid: "",
  secret: "",
  host: "https://api.bot.qq.com",
  enabled: true,
};

function formFromAccount(account: DeliveryAccount): AccountForm {
  return {
    name: account.name,
    appid: account.qq_appid ?? "",
    secret: "",
    host: account.qq_host || "https://api.bot.qq.com",
    enabled: account.enabled,
  };
}

export function DeliveryAccountDialog({
  open,
  provider,
  account,
  error,
  onOpenChange,
  onSaved,
  onError,
}: {
  open: boolean;
  provider: DeliveryProvider;
  account: DeliveryAccount | null;
  error: string | null;
  onOpenChange: (open: boolean) => void;
  onSaved: (account: DeliveryAccount) => void | Promise<void>;
  onError: (message: string | null) => void;
}) {
  const effectiveProvider = account?.provider ?? provider;
  const [form, setForm] = useState<AccountForm>(EMPTY_ACCOUNT);
  const [errors, setErrors] = useState<{ name?: string; appid?: string; secret?: string }>(
    {},
  );
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!open) return;
    setForm(account ? formFromAccount(account) : EMPTY_ACCOUNT);
    setErrors({});
  }, [open, account]);

  async function saveAccount(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const nextErrors: { name?: string; appid?: string; secret?: string } = {};
    if (!form.name.trim()) nextErrors.name = "请填写名称";
    if (effectiveProvider === "qq" && !form.appid.trim()) {
      nextErrors.appid = "请填写 QQ AppID";
    }
    if (!account && effectiveProvider === "qq" && !form.secret.trim()) {
      nextErrors.secret = "请填写 AppSecret";
    }
    setErrors(nextErrors);
    if (nextErrors.name || nextErrors.appid || nextErrors.secret) return;

    setSaving(true);
    onError(null);
    try {
      const body: Record<string, unknown> = {
        name: form.name.trim(),
        enabled: form.enabled,
      };
      if (!account) body.provider = effectiveProvider;
      if (effectiveProvider === "qq") {
        body.qq_appid = form.appid.trim();
        body.qq_host = form.host.trim() || "https://api.bot.qq.com";
        if (form.secret.trim()) body.qq_app_secret = form.secret.trim();
      }
      const saved = await api<DeliveryAccount>(
        account ? `/api/delivery-accounts/${account.id}` : "/api/delivery-accounts",
        { method: account ? "PATCH" : "POST", body },
      );
      onOpenChange(false);
      await onSaved(saved);
    } catch (err) {
      onError(messageOf(err));
    } finally {
      setSaving(false);
    }
  }

  const isWechat = effectiveProvider === "wechat_ilink";

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>
            {account ? "编辑" : "新增"}
            {isWechat ? "微信 iLink" : "QQ"}投递账号
          </DialogTitle>
          <DialogDescription>
            {isWechat
              ? "先创建账号，再通过微信扫码完成登录。"
              : "账号凭据加密保存，列表只展示掩码。"}
          </DialogDescription>
        </DialogHeader>
        <form noValidate onSubmit={(event) => void saveAccount(event)}>
          <FieldGroup className="gap-4">
            {isWechat ? (
              <Alert>
                <AlertDescription>
                  二维码登录成功后还需创建接收人并完成绑定，主动发送依赖最近一次私聊产生的上下文。
                </AlertDescription>
              </Alert>
            ) : null}
            <Field data-invalid={Boolean(errors.name)}>
              <FieldLabel htmlFor="delivery-account-name">名称</FieldLabel>
              <Input
                aria-invalid={Boolean(errors.name) || undefined}
                id="delivery-account-name"
                maxLength={128}
                placeholder={isWechat ? "例如：微信告警机器人" : "例如：QQ 生产机器人"}
                value={form.name}
                onChange={(event) => {
                  setForm((previous) => ({ ...previous, name: event.target.value }));
                  if (errors.name) setErrors(({ name, ...rest }) => rest);
                }}
              />
              <FieldError>{errors.name}</FieldError>
            </Field>
            {!isWechat ? (
              <>
                <Field data-invalid={Boolean(errors.appid)}>
                  <FieldLabel htmlFor="delivery-account-appid">QQ AppID</FieldLabel>
                  <Input
                    aria-invalid={Boolean(errors.appid) || undefined}
                    id="delivery-account-appid"
                    maxLength={128}
                    value={form.appid}
                    onChange={(event) => {
                      setForm((previous) => ({ ...previous, appid: event.target.value }));
                      if (errors.appid) setErrors(({ appid, ...rest }) => rest);
                    }}
                  />
                  <FieldError>{errors.appid}</FieldError>
                </Field>
                <Field data-invalid={Boolean(errors.secret)}>
                  <FieldLabel htmlFor="delivery-account-secret">AppSecret</FieldLabel>
                  <Input
                    aria-invalid={Boolean(errors.secret) || undefined}
                    autoComplete="new-password"
                    id="delivery-account-secret"
                    maxLength={512}
                    placeholder={account?.has_secret ? "留空表示不修改" : "QQ 机器人 AppSecret"}
                    type="password"
                    value={form.secret}
                    onChange={(event) => {
                      setForm((previous) => ({ ...previous, secret: event.target.value }));
                      if (errors.secret) setErrors(({ secret, ...rest }) => rest);
                    }}
                  />
                  <FieldDescription>密钥加密后入库，页面只显示掩码。</FieldDescription>
                  <FieldError>{errors.secret}</FieldError>
                </Field>
                <Field>
                  <FieldLabel htmlFor="delivery-account-host">API 域名</FieldLabel>
                  <Input
                    id="delivery-account-host"
                    value={form.host}
                    onChange={(event) =>
                      setForm((previous) => ({ ...previous, host: event.target.value }))
                    }
                  />
                </Field>
              </>
            ) : (
              <Field>
                <FieldLabel>登录状态</FieldLabel>
                <FieldDescription>
                  保存后会自动打开扫码窗口。账号在扫码确认前保持“待登录”，不会接收投递。
                </FieldDescription>
              </Field>
            )}
            <div className="flex items-center gap-2">
              <Switch
                checked={form.enabled}
                id="delivery-account-enabled"
                onCheckedChange={(enabled) =>
                  setForm((previous) => ({ ...previous, enabled }))
                }
              />
              <Label htmlFor="delivery-account-enabled">启用该投递账号</Label>
            </div>
            {error ? (
              <Alert variant="destructive">
                <AlertDescription>{error}</AlertDescription>
              </Alert>
            ) : null}
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                取消
              </Button>
              <Button disabled={saving} type="submit">
                {saving ? "保存中…" : account ? "保存" : isWechat ? "创建并扫码" : "创建"}
              </Button>
            </div>
          </FieldGroup>
        </form>
      </DialogContent>
    </Dialog>
  );
}
