"use client";

import { useState } from "react";

import { ConfirmDialog, ErrorAlert, PageHeader } from "@/components/ui";
import { BotDialog } from "@/components/bots/bot-dialog";
import { BotsCard } from "@/components/bots/bots-card";
import { ChannelDialog } from "@/components/bots/channel-dialog";
import {
  ChannelResultDialog,
  type ChannelResultState,
} from "@/components/bots/channel-result-dialog";
import { ChannelsCard } from "@/components/bots/channels-card";
import { api, messageOf } from "@/lib/api";
import { useApi } from "@/lib/hooks";
import { isSuperAdmin, useMe } from "@/lib/me";
import type { BotProfile, Channel, ChannelSecretResult, PluginInfo } from "@/lib/types";

interface ConfirmState {
  title: string;
  description: string;
  confirmLabel?: string;
  action: () => Promise<void>;
}

export default function BotsPage() {
  const me = useMe();
  const superAdmin = isSuperAdmin(me.role);
  const bots = useApi<BotProfile[]>("/api/bot-profiles");
  const channels = useApi<Channel[]>("/api/channels");
  const plugins = useApi<PluginInfo[]>("/api/admin/plugins");

  const [error, setError] = useState<string | null>(null);

  const [botOpen, setBotOpen] = useState(false);
  const [editingBot, setEditingBot] = useState<BotProfile | null>(null);

  const [channelOpen, setChannelOpen] = useState(false);
  const [channelResult, setChannelResult] = useState<ChannelResultState | null>(null);

  const [confirm, setConfirm] = useState<ConfirmState | null>(null);

  const botList = bots.data ?? [];
  const channelList = channels.data ?? [];
  const pluginList = plugins.data ?? [];
  const availablePlugins = pluginList.filter(
    (plugin) => plugin.available && plugin.installed && plugin.enabled,
  );

  function openCreateBot() {
    setEditingBot(null);
    setError(null);
    setBotOpen(true);
  }

  function openEditBot(bot: BotProfile) {
    setEditingBot(bot);
    setError(null);
    setBotOpen(true);
  }

  async function toggleBot(bot: BotProfile) {
    try {
      await api(`/api/bot-profiles/${bot.id}`, {
        method: "PATCH",
        body: { enabled: !bot.enabled },
      });
      await bots.reload();
    } catch (err) {
      setError(messageOf(err));
    }
  }

  function confirmDeleteBot(bot: BotProfile) {
    setConfirm({
      title: "删除机器人",
      description: `将同时删除「${bot.name}」关联的所有通道，操作不可恢复。`,
      action: async () => {
        await api(`/api/bot-profiles/${bot.id}`, { method: "DELETE" });
        await Promise.all([bots.reload(), channels.reload()]);
      },
    });
  }

  async function toggleChannel(channel: Channel) {
    try {
      await api(`/api/channels/${channel.id}`, {
        method: "PATCH",
        body: { enabled: !channel.enabled },
      });
      await channels.reload();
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
      await channels.reload();
      // 轮换后的新令牌同样只返回一次。
      setChannelResult({
        webhookUrl: result.webhook_url ?? "",
        token: result.webhook_token ?? "",
        secret: result.secret,
        hookType: channel.hook_type,
        rotated: true,
      });
    } catch (err) {
      setError(messageOf(err));
    }
  }

  function confirmDeleteChannel(channel: Channel) {
    setConfirm({
      title: "删除通道",
      description: "删除后该钩子类型的推送会立即失败。",
      action: async () => {
        await api(`/api/channels/${channel.id}`, { method: "DELETE" });
        await channels.reload();
      },
    });
  }

  function openCreateChannel() {
    setError(null);
    setChannelOpen(true);
  }

  return (
    <div>
      <PageHeader title="机器人" description="配置 QQ 机器人凭据与对外 Webhook 通道" />
      <ErrorAlert message={error ?? bots.error ?? channels.error ?? plugins.error} />

      <div className="flex flex-col gap-6">
        <BotsCard
          bots={botList}
          loading={bots.loading}
          superAdmin={superAdmin}
          onCreate={openCreateBot}
          onEdit={openEditBot}
          onToggle={(bot) => void toggleBot(bot)}
          onDelete={confirmDeleteBot}
        />

        <ChannelsCard
          channels={channelList}
          loading={channels.loading}
          bots={botList}
          plugins={pluginList}
          superAdmin={superAdmin}
          canCreate={botList.length > 0 && availablePlugins.length > 0}
          onCreate={openCreateChannel}
          onRotate={(channel) =>
            setConfirm({
              title: "轮换通道凭据",
              confirmLabel: "轮换",
              description:
                "轮换会使原 Webhook 地址中的令牌以及该插件的签名密钥立即失效，需要同步更新推送方的配置。确定继续吗？",
              action: async () => {
                await rotateChannel(channel);
              },
            })
          }
          onToggle={(channel) => void toggleChannel(channel)}
          onDelete={confirmDeleteChannel}
        />
      </div>

      <BotDialog
        open={botOpen}
        bot={editingBot}
        onOpenChange={setBotOpen}
        onSaved={async () => {
          await bots.reload();
        }}
        onError={setError}
      />

      <ChannelDialog
        open={channelOpen}
        plugins={availablePlugins}
        bots={botList}
        onOpenChange={setChannelOpen}
        onCreated={async (result) => {
          await channels.reload();
          setChannelResult(result);
        }}
        onError={setError}
      />

      <ChannelResultDialog
        result={channelResult}
        plugins={pluginList}
        onClose={() => setChannelResult(null)}
      />

      <ConfirmDialog
        confirmLabel={confirm?.confirmLabel ?? "确认删除"}
        description={confirm?.description ?? ""}
        onConfirm={async () => {
          if (!confirm) return;
          const action = confirm.action;
          setConfirm(null);
          setError(null);
          try {
            await action();
          } catch (err) {
            setError(messageOf(err));
          }
        }}
        onOpenChange={(open) => {
          if (!open) setConfirm(null);
        }}
        open={confirm !== null}
        title={confirm?.title ?? ""}
      />
    </div>
  );
}
