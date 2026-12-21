"use client";

import { useRouter, useSearchParams } from "next/navigation";
import { Suspense, useEffect, useRef, useState } from "react";

import { ConfirmDialog, ErrorAlert, PageHeader, SuccessAlert } from "@/components/ui";
import { IdentitiesCard } from "@/components/security/identities-card";
import { OAuthProviderDialog } from "@/components/security/oauth-provider-dialog";
import { OAuthProvidersCard } from "@/components/security/oauth-providers-card";
import { PasskeysCard } from "@/components/security/passkeys-card";
import { RegistrationCard } from "@/components/security/registration-card";
import { StepUpDialog } from "@/components/security/step-up-dialog";
import { useConfirm } from "@/hooks/use-confirm";
import { useStepUp } from "@/hooks/use-step-up";
import { api, messageOf } from "@/lib/api";
import { useApi } from "@/lib/hooks";
import { isOwner, useMe } from "@/lib/me";
import { resolveOAuthCallbackBase } from "@/lib/oauth";
import { createPasskey, passkeySupported } from "@/lib/passkey";
import type {
  AuthMeta,
  OAuthIdentity,
  OAuthProvider,
  Passkey,
  SystemSettings,
} from "@/lib/types";

interface OAuthNotice {
  ok: boolean;
  message: string;
}

/** OAuth 回跳只认固定结果码，不渲染 URL 中的任意 message 文本。 */
const OAUTH_NOTICES: Record<"ok" | "fail", OAuthNotice> = {
  ok: { ok: true, message: "第三方账号绑定成功" },
  fail: { ok: false, message: "第三方账号绑定失败，请重新验证身份或稍后重试" },
};

// 只识别后端固定下发的提示文案；URL 中其它 message 一律忽略。
const OAUTH_WHITELIST_NOTICES: Record<string, OAuthNotice> = {
  "该账号已绑定，无需重复操作": {
    ok: true,
    message: "该账号已绑定，无需重复操作",
  },
  "请重新验证身份后再绑定第三方账号": {
    ok: false,
    message: "请重新验证身份后再绑定第三方账号",
  },
};

function readOAuthNotice(params: { get(key: string): string | null }): OAuthNotice | null {
  const result = params.get("oauth");
  if (result === "ok") return OAUTH_NOTICES.ok;
  if (result === "fail") {
    const message = params.get("message");
    if (message && Object.prototype.hasOwnProperty.call(OAUTH_WHITELIST_NOTICES, message)) {
      return OAUTH_WHITELIST_NOTICES[message] ?? OAUTH_NOTICES.fail;
    }
    return OAUTH_NOTICES.fail;
  }
  return null;
}

export default function SecurityPage() {
  return (
    <Suspense>
      <SecurityPageInner />
    </Suspense>
  );
}

function SecurityPageInner() {
  const me = useMe();
  const manage = isOwner(me.role);
  const router = useRouter();

  const settings = useApi<SystemSettings>(
    manage ? "/api/admin/settings" : null,
  );
  const providers = useApi<OAuthProvider[]>(
    manage ? "/api/admin/oauth-providers" : null,
  );
  const passkeys = useApi<Passkey[]>("/api/auth/passkey");
  const identities = useApi<OAuthIdentity[]>("/api/auth/oauth/identities");
  const providerMeta = useApi<AuthMeta>("/api/auth/providers");

  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const [passkeyBusy, setPasskeyBusy] = useState(false);
  const [supported, setSupported] = useState(false);
  useEffect(() => setSupported(passkeySupported()), []);

  const [oauthOpen, setOauthOpen] = useState(false);
  const [editingProvider, setEditingProvider] = useState<OAuthProvider | null>(null);

  const confirmDialog = useConfirm(setError);

  // 回调结果先落到 state，再清理查询串：清理后的重渲染不会丢提示，
  // 且只接受 ok/fail 固定码，URL 里的 message 不直接展示。
  const searchParams = useSearchParams();
  const [oauthNotice, setOauthNotice] = useState<OAuthNotice | null>(() =>
    readOAuthNotice(searchParams),
  );
  const handledOauth = useRef(false);
  useEffect(() => {
    if (handledOauth.current) return;
    const resolved = oauthNotice ?? readOAuthNotice(searchParams);
    if (!resolved) return;
    handledOauth.current = true;
    setOauthNotice(resolved);
    if (resolved.ok) void identities.reload();
    router.replace("/security", { scroll: false });
  }, [oauthNotice, router, searchParams, identities]);

  const stepUp = useStepUp();

  const providerList = providers.data ?? [];
  const passkeyList = passkeys.data ?? [];
  const identityList = identities.data ?? [];
  const providerOptions = providerMeta.data?.oauth_providers ?? [];
  const oauthCallbackBase = resolveOAuthCallbackBase(settings);

  async function toggleRegistration(value: boolean) {
    setError(null);
    setNotice(null);
    try {
      await stepUp.withStepUp(() =>
        api("/api/admin/settings", {
          method: "PATCH",
          body: { register_enabled: value },
        }),
      );
      await settings.reload();
    } catch (err) {
      setError(messageOf(err));
    }
  }

  function openCreateProvider() {
    setEditingProvider(null);
    setError(null);
    setOauthOpen(true);
  }

  function openEditProvider(provider: OAuthProvider) {
    setEditingProvider(provider);
    setError(null);
    setOauthOpen(true);
  }

  function confirmDeleteProvider(provider: OAuthProvider) {
    confirmDialog.ask({
      title: "删除提供方",
      description: `删除「${provider.display_name}」后，该方式将无法登录。`,
      action: async () => {
        await stepUp.withStepUp(() =>
          api(`/api/admin/oauth-providers/${provider.id}`, { method: "DELETE" }),
        );
        await providers.reload();
      },
    });
  }

  async function addPasskey() {
    setPasskeyBusy(true);
    setError(null);
    setNotice(null);
    try {
      await stepUp.withStepUp(async () => {
        const options = await api<Record<string, unknown>>(
          "/api/auth/passkey/register/begin",
          { method: "POST" },
        );
        const credential = await createPasskey(JSON.stringify(options));
        // flow 由后端在 begin 响应下发，finish 需原样带回以关联流程
        await api("/api/auth/passkey/register/finish", {
          method: "POST",
          body: { credential, flow: options["flow"] as string },
        });
      });
      await passkeys.reload();
      setNotice("通行密钥已添加");
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setPasskeyBusy(false);
    }
  }

  function confirmDeletePasskey(item: Passkey) {
    confirmDialog.ask({
      title: "删除通行密钥",
      description: `删除「${item.label}」后将无法再用它登录。`,
      action: async () => {
        await stepUp.withStepUp(() =>
          api(`/api/auth/passkey/${item.id}`, { method: "DELETE" }),
        );
        await passkeys.reload();
      },
    });
  }

  async function bindProvider(providerKey: string) {
    setError(null);
    setNotice(null);
    try {
      // 绑定是整页跳转，拿不到重定向响应里的 403，必须在跳转前真正完成
      // step-up；服务端在 step-up 失效时仍会回跳 ?oauth=fail 兜底。
      if (!me.step_up_valid) {
        await stepUp.verify();
      }
      window.location.href = `/api/auth/oauth/${providerKey}/start`;
    } catch (err) {
      setError(messageOf(err));
    }
  }

  function confirmUnlinkIdentity(item: OAuthIdentity) {
    const providerName =
      providerOptions.find((provider) => provider.key === item.provider)?.display_name ??
      item.provider;
    confirmDialog.ask({
      title: "解绑第三方账号",
      description: `解绑「${providerName}」后将无法再用该第三方账号登录本站。`,
      action: async () => {
        await stepUp.withStepUp(() =>
          api(`/api/auth/oauth/identities/${item.id}`, { method: "DELETE" }),
        );
        await identities.reload();
      },
    });
  }

  return (
    <div>
      <PageHeader title="安全设置" description="注册开关、OAuth2 登录与通行密钥" />
      <ErrorAlert
        message={
          error ??
          settings.error ??
          providers.error ??
          // 接口失败与功能被关闭外观相同，必须单独提示，否则用户会以为入口不存在
          (providerMeta.error
            ? `读取登录方式配置失败（${providerMeta.error}），第三方登录与通行密钥入口可能暂时不显示`
            : null) ??
          passkeys.error ??
          identities.error
        }
      />
      <SuccessAlert message={notice} />
      {oauthNotice ? (
        oauthNotice.ok ? (
          <SuccessAlert message={oauthNotice.message} />
        ) : (
          <ErrorAlert message={oauthNotice.message} />
        )
      ) : null}

      <div className="flex flex-col gap-6">
        {manage ? (
          <RegistrationCard
            settings={settings.data}
            loading={settings.loading}
            onToggle={(value) => void toggleRegistration(value)}
          />
        ) : null}

        {manage ? (
          <OAuthProvidersCard
            providers={providerList}
            loading={providers.loading}
            callbackBase={oauthCallbackBase}
            onCreate={openCreateProvider}
            onEdit={openEditProvider}
            onDelete={confirmDeleteProvider}
          />
        ) : null}

        <PasskeysCard
          passkeys={passkeyList}
          loading={passkeys.loading}
          supported={supported}
          busy={passkeyBusy}
          onAdd={() => void addPasskey()}
          onDelete={confirmDeletePasskey}
        />

        <IdentitiesCard
          providerOptions={providerOptions}
          providerLoading={providerMeta.loading}
          identities={identityList}
          identitiesLoading={identities.loading}
          onBind={(providerKey) => void bindProvider(providerKey)}
          onUnbind={confirmUnlinkIdentity}
        />
      </div>

      <OAuthProviderDialog
        open={oauthOpen}
        provider={editingProvider}
        callbackBase={oauthCallbackBase}
        onOpenChange={setOauthOpen}
        onSaved={async () => {
          await providers.reload();
          setNotice("OAuth2 提供方已保存");
        }}
        onError={setError}
        withStepUp={stepUp.withStepUp}
      />

      <StepUpDialog {...stepUp.dialogProps} />

      <ConfirmDialog {...confirmDialog.dialogProps} />
    </div>
  );
}
