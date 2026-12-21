"use client";

import Link from "next/link";
import { useEffect, useState, type FormEvent } from "react";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldError, FieldGroup, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { CopyButton } from "@/components/ui";
import { api, messageOf } from "@/lib/api";
import {
  oauthCallbackUrl,
  validateOAuthKey,
  type OAuthCallbackBase,
} from "@/lib/oauth";
import type { OAuthProvider } from "@/lib/types";

interface OAuthForm {
  key: string;
  displayName: string;
  clientId: string;
  clientSecret: string;
  authorizationUrl: string;
  tokenUrl: string;
  userinfoUrl: string;
  scopes: string;
  emailField: string;
  idField: string;
  nameField: string;
  enabled: boolean;
  emailVerified: boolean;
  useGithubPreset: boolean;
}

const EMPTY_OAUTH: OAuthForm = {
  key: "",
  displayName: "",
  clientId: "",
  clientSecret: "",
  authorizationUrl: "",
  tokenUrl: "",
  userinfoUrl: "",
  scopes: "",
  emailField: "email",
  idField: "id",
  nameField: "name",
  enabled: true,
  emailVerified: false,
  useGithubPreset: false,
};

function formFromProvider(provider: OAuthProvider): OAuthForm {
  return {
    key: provider.key,
    displayName: provider.display_name,
    clientId: provider.client_id,
    clientSecret: "",
    authorizationUrl: provider.authorization_url,
    tokenUrl: provider.token_url,
    userinfoUrl: provider.userinfo_url,
    scopes: provider.scopes,
    emailField: provider.email_field,
    idField: provider.id_field,
    nameField: provider.name_field,
    enabled: provider.enabled,
    emailVerified: provider.email_verified,
    useGithubPreset: false,
  };
}

function CallbackPreview({
  callbackBase,
  providerKey,
  keyFormatError,
}: {
  callbackBase: OAuthCallbackBase;
  providerKey: string;
  keyFormatError: string | null;
}) {
  if (callbackBase.status === "unconfigured") {
    return (
      <div className="text-sm text-muted-foreground">
        尚未配置对外访问地址，请先在「系统设置 → 站点与访问」中填写「对外访问地址」
        <Link className="mt-1 block underline underline-offset-2" href="/settings#site">
          前往系统设置
        </Link>
      </div>
    );
  }
  if (callbackBase.status === "error") {
    return <p className="text-sm text-muted-foreground">无法读取对外访问地址配置</p>;
  }
  if (callbackBase.status === "loading") {
    return <p className="text-sm text-muted-foreground">正在读取对外访问地址…</p>;
  }
  if (!providerKey) {
    return <p className="text-sm text-muted-foreground">填写标识后生成回调地址</p>;
  }
  if (keyFormatError) {
    return <p className="text-sm text-muted-foreground">无法生成回调地址</p>;
  }
  const callbackUrl = oauthCallbackUrl(callbackBase.origin, providerKey);
  return (
    <div className="flex items-center gap-1">
      <code className="min-w-0 flex-1 break-all text-sm">{callbackUrl}</code>
      <CopyButton value={callbackUrl} />
    </div>
  );
}

export function OAuthProviderDialog({
  open,
  provider,
  callbackBase,
  onOpenChange,
  onSaved,
  onError,
  withStepUp,
}: {
  open: boolean;
  provider: OAuthProvider | null;
  callbackBase: OAuthCallbackBase;
  onOpenChange: (open: boolean) => void;
  onSaved: () => Promise<void>;
  onError: (message: string | null) => void;
  withStepUp: <T>(run: () => Promise<T>) => Promise<T>;
}) {
  const [form, setForm] = useState<OAuthForm>(EMPTY_OAUTH);
  const [errors, setErrors] = useState<{
    key?: string;
    displayName?: string;
    clientId?: string;
    clientSecret?: string;
  }>({});
  const [saving, setSaving] = useState(false);
  const [showClientSecret, setShowClientSecret] = useState(false);

  // 打开时按当前提供方重置表单；关闭期间的编辑不保留。
  useEffect(() => {
    if (!open) return;
    setForm(provider ? formFromProvider(provider) : EMPTY_OAUTH);
    setErrors({});
  }, [open, provider]);

  // 标识校验与回调地址预览均基于提交时的 trim 结果，但不回写输入框。
  const trimmedKey = form.key.trim();
  const keyFormatError = validateOAuthKey(trimmedKey);

  async function saveProvider(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const next: {
      key?: string;
      displayName?: string;
      clientId?: string;
      clientSecret?: string;
    } = {};
    if (!provider) {
      const key = form.key.trim();
      if (!key) {
        next.key = "请填写标识";
      } else {
        const keyError = validateOAuthKey(key);
        if (keyError) next.key = keyError;
      }
    }
    if (!form.displayName.trim()) next.displayName = "请填写显示名称";
    if (!form.clientId.trim()) next.clientId = "请填写 Client ID";
    if (!provider && !form.clientSecret.trim()) next.clientSecret = "请填写 Client Secret";
    setErrors(next);
    if (next.key || next.displayName || next.clientId || next.clientSecret) return;
    setSaving(true);
    onError(null);
    try {
      const body: Record<string, unknown> = {
        display_name: form.displayName.trim(),
        client_id: form.clientId.trim(),
        authorization_url: form.authorizationUrl.trim(),
        token_url: form.tokenUrl.trim(),
        userinfo_url: form.userinfoUrl.trim(),
        scopes: form.scopes.trim(),
        email_field: form.emailField.trim() || "email",
        id_field: form.idField.trim() || "id",
        name_field: form.nameField.trim() || "name",
        enabled: form.enabled,
        email_verified: form.emailVerified,
      };
      if (form.clientSecret.trim()) body.client_secret = form.clientSecret.trim();
      if (provider) {
        await withStepUp(() =>
          api(`/api/admin/oauth-providers/${provider.id}`, { method: "PATCH", body }),
        );
      } else {
        body.key = form.key.trim();
        body.use_github_preset = form.useGithubPreset;
        await withStepUp(() =>
          api("/api/admin/oauth-providers", { method: "POST", body }),
        );
      }
      onOpenChange(false);
      await onSaved();
    } catch (err) {
      onError(messageOf(err));
    } finally {
      setSaving(false);
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[85vh] overflow-y-auto sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>{provider ? "编辑提供方" : "新增提供方"}</DialogTitle>
        </DialogHeader>
        <form noValidate onSubmit={saveProvider}>
          <FieldGroup className="gap-4">
            <Field data-invalid={Boolean(errors.key) || Boolean(keyFormatError)}>
              <FieldLabel htmlFor="oauth-key">标识</FieldLabel>
              <Input
                aria-invalid={
                  Boolean(errors.key) || Boolean(keyFormatError) || undefined
                }
                disabled={provider !== null}
                id="oauth-key"
                placeholder="例如：github"
                value={form.key}
                onChange={(event) => {
                  setForm((prev) => ({ ...prev, key: event.target.value }));
                  if (errors.key) setErrors(({ key, ...rest }) => rest);
                }}
              />
              <FieldError>{errors.key ?? keyFormatError}</FieldError>
            </Field>
            <div className="rounded-lg border bg-muted/40 p-3">
              <p className="text-sm font-medium">回调地址</p>
              <div className="mt-1">
                <CallbackPreview
                  callbackBase={callbackBase}
                  keyFormatError={keyFormatError}
                  providerKey={trimmedKey}
                />
              </div>
              <p className="mt-2 text-xs text-muted-foreground">
                请先将回调地址填入提供方后台，再回填 Client ID 与 Client Secret
              </p>
            </div>
            <Field data-invalid={Boolean(errors.displayName)}>
              <FieldLabel htmlFor="oauth-display-name">显示名称</FieldLabel>
              <Input
                aria-invalid={Boolean(errors.displayName) || undefined}
                id="oauth-display-name"
                placeholder="例如：GitHub"
                value={form.displayName}
                onChange={(event) => {
                  setForm((prev) => ({ ...prev, displayName: event.target.value }));
                  if (errors.displayName) {
                    setErrors(({ displayName, ...rest }) => rest);
                  }
                }}
              />
              <FieldError>{errors.displayName}</FieldError>
            </Field>
            <Field data-invalid={Boolean(errors.clientId)}>
              <FieldLabel htmlFor="oauth-client-id">Client ID</FieldLabel>
              <Input
                aria-invalid={Boolean(errors.clientId) || undefined}
                id="oauth-client-id"
                value={form.clientId}
                onChange={(event) => {
                  setForm((prev) => ({ ...prev, clientId: event.target.value }));
                  if (errors.clientId) {
                    setErrors(({ clientId, ...rest }) => rest);
                  }
                }}
              />
              <FieldError>{errors.clientId}</FieldError>
            </Field>
            <Field data-invalid={Boolean(errors.clientSecret)}>
              <FieldLabel htmlFor="oauth-client-secret">Client Secret</FieldLabel>
              <Input
                aria-invalid={Boolean(errors.clientSecret) || undefined}
                autoComplete="new-password"
                id="oauth-client-secret"
                type={showClientSecret ? "text" : "password"}
                placeholder={provider ? "留空表示不修改" : ""}
                value={form.clientSecret}
                onChange={(event) => {
                  setForm((prev) => ({ ...prev, clientSecret: event.target.value }));
                  if (errors.clientSecret) {
                    setErrors(({ clientSecret, ...rest }) => rest);
                  }
                }}
              />
              <Button
                aria-label={showClientSecret ? "隐藏 Client Secret" : "显示 Client Secret"}
                className="mt-1"
                size="sm"
                type="button"
                variant="ghost"
                onClick={() => setShowClientSecret((value) => !value)}
              >
                {showClientSecret ? "隐藏" : "显示"}
              </Button>
              <FieldError>{errors.clientSecret}</FieldError>
            </Field>
            {provider ? null : (
              <div className="flex items-start gap-2">
                <Switch
                  checked={form.useGithubPreset}
                  id="oauth-github-preset"
                  onCheckedChange={(value) =>
                    setForm((prev) => ({ ...prev, useGithubPreset: value }))
                  }
                />
                <Label className="leading-snug" htmlFor="oauth-github-preset">
                  使用 GitHub 预设（标识须为 github，留空的地址自动补齐）
                </Label>
              </div>
            )}
            <Field>
              <FieldLabel htmlFor="oauth-authorization-url">授权地址</FieldLabel>
              <Input
                id="oauth-authorization-url"
                placeholder="https://..."
                value={form.authorizationUrl}
                onChange={(event) =>
                  setForm((prev) => ({ ...prev, authorizationUrl: event.target.value }))
                }
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="oauth-token-url">Token 地址</FieldLabel>
              <Input
                id="oauth-token-url"
                placeholder="https://..."
                value={form.tokenUrl}
                onChange={(event) =>
                  setForm((prev) => ({ ...prev, tokenUrl: event.target.value }))
                }
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="oauth-userinfo-url">用户信息地址</FieldLabel>
              <Input
                id="oauth-userinfo-url"
                placeholder="https://..."
                value={form.userinfoUrl}
                onChange={(event) =>
                  setForm((prev) => ({ ...prev, userinfoUrl: event.target.value }))
                }
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="oauth-scopes">Scopes</FieldLabel>
              <Input
                id="oauth-scopes"
                placeholder="以空格分隔，例如：read:user user:email"
                value={form.scopes}
                onChange={(event) =>
                  setForm((prev) => ({ ...prev, scopes: event.target.value }))
                }
              />
            </Field>
            <div className="grid grid-cols-3 gap-3">
              <Field>
                <FieldLabel htmlFor="oauth-email-field">邮箱字段</FieldLabel>
                <Input
                  id="oauth-email-field"
                  value={form.emailField}
                  onChange={(event) =>
                    setForm((prev) => ({ ...prev, emailField: event.target.value }))
                  }
                />
              </Field>
              <Field>
                <FieldLabel htmlFor="oauth-id-field">ID 字段</FieldLabel>
                <Input
                  id="oauth-id-field"
                  value={form.idField}
                  onChange={(event) =>
                    setForm((prev) => ({ ...prev, idField: event.target.value }))
                  }
                />
              </Field>
              <Field>
                <FieldLabel htmlFor="oauth-name-field">名称字段</FieldLabel>
                <Input
                  id="oauth-name-field"
                  value={form.nameField}
                  onChange={(event) =>
                    setForm((prev) => ({ ...prev, nameField: event.target.value }))
                  }
                />
              </Field>
            </div>
            <div className="flex items-center gap-2">
              <Switch
                checked={form.enabled}
                id="oauth-enabled"
                onCheckedChange={(value) =>
                  setForm((prev) => ({ ...prev, enabled: value }))
                }
              />
              <Label htmlFor="oauth-enabled">在登录页展示</Label>
            </div>
            <div className="flex items-start gap-2">
              <Switch
                checked={form.emailVerified}
                id="oauth-email-verified"
                onCheckedChange={(value) =>
                  setForm((prev) => ({ ...prev, emailVerified: value }))
                }
              />
              <Label className="leading-snug" htmlFor="oauth-email-verified">
                信任该提供方的邮箱（开启后，允许用同邮箱自动关联本地账号；仅在提供方确实验证过邮箱归属时开启）
              </Label>
            </div>
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                取消
              </Button>
              <Button disabled={saving} type="submit">
                {saving ? "保存中…" : "保存"}
              </Button>
            </div>
          </FieldGroup>
        </form>
      </DialogContent>
    </Dialog>
  );
}
