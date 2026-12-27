"use client";

import { useState } from "react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { ConfirmDialog, ErrorAlert, PageHeader } from "@/components/ui";
import { ChannelDialog } from "@/components/bots/channel-dialog";
import {
  ChannelResultDialog,
  type ChannelResultState,
} from "@/components/bots/channel-result-dialog";
import { ChannelsCard } from "@/components/bots/channels-card";
import { DeliveryAccountDialog } from "@/components/bots/delivery-account-dialog";
import { DeliveryAccountsCard } from "@/components/bots/delivery-accounts-card";
import { RecipientBindDialog } from "@/components/bots/recipient-bind-dialog";
import { RecipientDialog } from "@/components/bots/recipient-dialog";
import { RecipientsCard } from "@/components/bots/recipients-card";
import { WechatGuideDialog } from "@/components/bots/wechat-guide-dialog";
import { WechatLoginDialog } from "@/components/bots/wechat-login-dialog";
import { useConfirm } from "@/hooks/use-confirm";
import { api, messageOf } from "@/lib/api";
import { canCreateChannel } from "@/lib/channel-form";
import {
  useApi,
  useChannels,
  useDeliveryAccounts,
  useRecipients,
} from "@/lib/hooks";
import { isAdminOrOwner, useMe } from "@/lib/me";
import { invalidateDeliveryCenterCache } from "@/lib/swr";
import type {
  Channel,
  ChannelSecretResult,
  DeliveryAccount,
  DeliveryProvider,
  PluginInfo,
  Recipient,
} from "@/lib/types";

const HEALTH_REFRESH_MS = 60_000;

export default function DeliveryCenterPage() {
  const me = useMe();
  const adminOrOwner = isAdminOrOwner(me.role);
  const accounts = useDeliveryAccounts({
    revalidateOnFocus: true,
    refreshInterval: HEALTH_REFRESH_MS,
  });
  const hasWechat = accounts.data?.some(
    (account) => account.enabled && account.provider === "wechat_ilink",
  );
  const recipients = useRecipients({
    revalidateOnFocus: true,
    refreshInterval: hasWechat ? HEALTH_REFRESH_MS : 0,
  });
  const channels = useChannels();
  const plugins = useApi<PluginInfo[]>("/api/plugins");

  const [error, setError] = useState<string | null>(null);

  const [accountDialogOpen, setAccountDialogOpen] = useState(false);
  const [accountProvider, setAccountProvider] = useState<DeliveryProvider>("qq");
  const [editingAccount, setEditingAccount] = useState<DeliveryAccount | null>(null);
  const [loginAccount, setLoginAccount] = useState<DeliveryAccount | null>(null);
  const [guideAccount, setGuideAccount] = useState<DeliveryAccount | null>(null);
  const [guideOpen, setGuideOpen] = useState(false);

  const [recipientDialogOpen, setRecipientDialogOpen] = useState(false);
  const [editingRecipient, setEditingRecipient] = useState<Recipient | null>(null);
  const [bindingRecipientId, setBindingRecipientId] = useState<number | null>(null);

  const [channelOpen, setChannelOpen] = useState(false);
  const [editingChannel, setEditingChannel] = useState<Channel | null>(null);
  const [channelResult, setChannelResult] = useState<ChannelResultState | null>(null);
  const confirmDialog = useConfirm(setError);

  const accountList = accounts.data ?? [];
  const recipientList = recipients.data ?? [];
  const channelList = channels.data ?? [];
  const pluginList = plugins.data ?? [];
  const bindingRecipient =
    bindingRecipientId === null
      ? null
      : (recipientList.find((recipient) => recipient.id === bindingRecipientId) ?? null);

  async function refreshCenter() {
    await invalidateDeliveryCenterCache();
  }

  function openCreateAccount(provider: DeliveryProvider) {
    setEditingAccount(null);
    setAccountProvider(provider);
    setError(null);
    setAccountDialogOpen(true);
  }

  function openEditAccount(account: DeliveryAccount) {
    setEditingAccount(account);
    setAccountProvider(account.provider);
    setError(null);
    setAccountDialogOpen(true);
  }

  async function handleAccountSaved(saved: DeliveryAccount) {
    const wasNew = editingAccount === null;
    if (
      wasNew &&
      (saved.provider === "wechat_ilink" || accountProvider === "wechat_ilink")
    ) {
      setLoginAccount(saved);
    }
    try {
      await refreshCenter();
    } catch (err) {
      setError(messageOf(err));
    }
  }

  async function toggleAccount(account: DeliveryAccount) {
    try {
      await api(`/api/delivery-accounts/${account.id}`, {
        method: "PATCH",
        body: { enabled: !account.enabled },
      });
      await refreshCenter();
    } catch (err) {
      setError(messageOf(err));
    }
  }

  function confirmDeleteAccount(account: DeliveryAccount) {
    confirmDialog.ask({
      title: "删除投递账号",
      description: `删除「${account.name}」会移除凭据、绑定与微信上下文；若仍被通道引用会返回 409，请先解除引用。`,
      action: async () => {
        await api(`/api/delivery-accounts/${account.id}`, { method: "DELETE" });
        await refreshCenter();
      },
    });
  }

  function openCreateRecipient() {
    setEditingRecipient(null);
    setError(null);
    setRecipientDialogOpen(true);
  }

  function openEditRecipient(recipient: Recipient) {
    setEditingRecipient(recipient);
    setError(null);
    setRecipientDialogOpen(true);
  }

  async function toggleRecipient(recipient: Recipient) {
    try {
      await api(`/api/recipients/${recipient.id}`, {
        method: "PATCH",
        body: { enabled: !recipient.enabled },
      });
      await refreshCenter();
    } catch (err) {
      setError(messageOf(err));
    }
  }

  function confirmDeleteRecipient(recipient: Recipient) {
    confirmDialog.ask({
      title: "删除接收人",
      description: `删除「${recipient.name}」会移除全部平台绑定与微信上下文；若仍被通道引用会返回 409，请先解除引用。`,
      action: async () => {
        await api(`/api/recipients/${recipient.id}`, { method: "DELETE" });
        await refreshCenter();
      },
    });
  }

  async function toggleChannel(channel: Channel) {
    try {
      await api(`/api/channels/${channel.id}`, {
        method: "PATCH",
        body: { enabled: !channel.enabled },
      });
      await refreshCenter();
    } catch (err) {
      setError(messageOf(err));
    }
  }

  async function rotateChannel(channel: Channel) {
    setError(null);
    try {
      const result = await api<ChannelSecretResult>(
        `/api/channels/${channel.id}/rotate`,
        { method: "POST" },
      );
      await refreshCenter();
      setChannelResult({
        webhookUrl: result.webhook_url ?? "",
        token: result.webhook_token ?? "",
        authMode: result.auth_mode,
        secret: result.secret,
        hookType: channel.hook_type,
        rotated: true,
      });
    } catch (err) {
      setError(messageOf(err));
    }
  }

  function confirmDeleteChannel(channel: Channel) {
    confirmDialog.ask({
      title: "删除通道",
      description: "删除后该钩子类型的推送会立即失败，历史 delivery 保留。",
      action: async () => {
        await api(`/api/channels/${channel.id}`, { method: "DELETE" });
        await refreshCenter();
      },
    });
  }

  function openCreateChannel() {
    setEditingChannel(null);
    setError(null);
    setChannelOpen(true);
  }

  function openEditChannel(channel: Channel) {
    setEditingChannel(channel);
    setError(null);
    setChannelOpen(true);
  }

  // 管理员可以查看全站账号，通道只能引用同一所有者的投递账号。
  const ownerId = editingChannel?.owner_user_id ?? me.id;

  return (
    <div>
      <PageHeader
        action={
          <Button
            size="sm"
            variant="outline"
            onClick={() => {
              setGuideAccount(null);
              setGuideOpen(true);
            }}
          >
            微信使用指引
          </Button>
        }
        description="统一管理 QQ / 微信 iLink 投递账号、逻辑接收人与 Webhook 通道"
        title="投递中心"
      />
      <ErrorAlert
        message={
          error ??
          accounts.error ??
          recipients.error ??
          channels.error ??
          plugins.error
        }
      />

      <Tabs defaultValue="accounts" className="gap-4">
        <TabsList className="max-w-full overflow-x-auto">
          <TabsTrigger value="accounts">投递账号 ({accountList.length})</TabsTrigger>
          <TabsTrigger value="recipients">接收人 ({recipientList.length})</TabsTrigger>
          <TabsTrigger value="channels">Webhook 通道 ({channelList.length})</TabsTrigger>
        </TabsList>

        <TabsContent value="accounts">
          <div className="flex flex-col gap-4">
            <Alert>
              <AlertTitle>微信 iLink</AlertTitle>
              <AlertDescription>
                轮询中表示机器人正在接收消息。每位接收人都有独立的微信上下文，失效时请该接收人私聊机器人，无需重新扫码。登录失效时才需要重新登录。
              </AlertDescription>
            </Alert>
            <DeliveryAccountsCard
              accounts={accountList}
              recipients={recipients.error ? null : recipients.data}
              checkingContexts={recipients.loading}
              refreshing={accounts.validating || recipients.validating}
              onRefresh={() => {
                void accounts.reload();
                void recipients.reload();
              }}
              loading={accounts.loading}
              adminOrOwner={adminOrOwner}
              onCreateQQ={() => openCreateAccount("qq")}
              onCreateWechat={() => openCreateAccount("wechat_ilink")}
              onDelete={confirmDeleteAccount}
              onEdit={openEditAccount}
              onToggle={(account) => void toggleAccount(account)}
              onWechatGuide={(account) => {
                setGuideAccount(account);
                setGuideOpen(true);
              }}
              onWechatLogin={setLoginAccount}
            />
          </div>
        </TabsContent>

        <TabsContent value="recipients">
          <RecipientsCard
            accounts={accountList}
            loading={recipients.loading}
            recipients={recipientList}
            adminOrOwner={adminOrOwner}
            onBind={(recipient) => setBindingRecipientId(recipient.id)}
            onCreate={openCreateRecipient}
            onDelete={confirmDeleteRecipient}
            onEdit={openEditRecipient}
            onToggle={(recipient) => void toggleRecipient(recipient)}
          />
        </TabsContent>

        <TabsContent value="channels">
          <ChannelsCard
            accounts={accountList}
            canCreate={canCreateChannel(me.id, accountList, pluginList)}
            channels={channelList}
            loading={channels.loading}
            plugins={pluginList}
            recipients={recipientList}
            adminOrOwner={adminOrOwner}
            onCreate={openCreateChannel}
            onDelete={confirmDeleteChannel}
            onEdit={openEditChannel}
            onRotate={(channel) =>
              confirmDialog.ask({
                title: "轮换通道凭据",
                confirmLabel: "轮换",
                description:
                  channel.auth_mode === "token"
                    ? "轮换会使原 Webhook Token 立即失效，需要同步更新推送方的配置；token-only 模式不会生成签名密钥。确定继续吗？"
                    : "轮换会使原 Webhook 地址中的令牌以及该插件的签名密钥立即失效，需要同步更新推送方的配置。确定继续吗？",
                action: async () => {
                  await rotateChannel(channel);
                },
              })
            }
            onToggle={(channel) => void toggleChannel(channel)}
          />
        </TabsContent>
      </Tabs>

      <DeliveryAccountDialog
        account={editingAccount}
        error={error}
        onError={setError}
        onOpenChange={setAccountDialogOpen}
        onSaved={handleAccountSaved}
        open={accountDialogOpen}
        provider={accountProvider}
      />

      <WechatLoginDialog
        account={loginAccount}
        onLoggedIn={() => refreshCenter()}
        onOpenChange={(open) => {
          if (!open) setLoginAccount(null);
        }}
        open={loginAccount !== null}
      />

      <WechatGuideDialog
        account={guideAccount}
        onOpenChange={setGuideOpen}
        open={guideOpen}
      />

      <RecipientDialog
        error={error}
        onError={setError}
        onOpenChange={setRecipientDialogOpen}
        onSaved={async () => {
          await refreshCenter();
        }}
        open={recipientDialogOpen}
        recipient={editingRecipient}
      />

      <RecipientBindDialog
        accounts={accountList}
        onChanged={refreshCenter}
        onOpenChange={(open) => {
          if (!open) setBindingRecipientId(null);
        }}
        open={bindingRecipient !== null}
        recipient={bindingRecipient}
      />

      <ChannelDialog
        accounts={accountList.filter((account) => account.owner_user_id === ownerId)}
        channel={editingChannel}
        error={error}
        onCreated={(result) => {
          setChannelResult(result);
          void refreshCenter().catch((err: unknown) => setError(messageOf(err)));
        }}
        onError={setError}
        onOpenChange={setChannelOpen}
        onSaved={refreshCenter}
        open={channelOpen}
        plugins={pluginList}
        recipients={recipientList}
      />

      <ChannelResultDialog
        onClose={() => setChannelResult(null)}
        plugins={pluginList}
        result={channelResult}
      />

      <ConfirmDialog {...confirmDialog.dialogProps} />
    </div>
  );
}
