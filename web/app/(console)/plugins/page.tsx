"use client";

import { useState } from "react";
import { PuzzleIcon } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Switch } from "@/components/ui/switch";
import { ConfirmDialog, CopyButton, EmptyHint, ErrorAlert, PageHeader } from "@/components/ui";
import { api, messageOf } from "@/lib/api";
import { useApi } from "@/lib/hooks";
import type { PluginInfo } from "@/lib/types";

export default function PluginsPage() {
  const plugins = useApi<PluginInfo[]>("/api/admin/plugins");
  const [error, setError] = useState<string | null>(null);
  const [savingId, setSavingId] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<PluginInfo | null>(null);

  const items = plugins.data ?? [];

  async function setEnabled(plugin: PluginInfo, enabled: boolean) {
    setSavingId(plugin.id);
    setError(null);
    try {
      await api(`/api/admin/plugins/${plugin.id}`, {
        method: "PATCH",
        body: { enabled },
      });
      await plugins.reload();
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setSavingId(null);
    }
  }

  return (
    <div>
      <PageHeader
        title="插件管理"
        description="入站接口插件随版本内置，可独立启停；停用只影响新请求，不删除通道与历史日志。"
      />
      <ErrorAlert message={error ?? plugins.error} />

      {plugins.loading && items.length === 0 ? (
        <EmptyHint>加载中…</EmptyHint>
      ) : items.length === 0 ? (
        <EmptyHint>没有可用的入站插件</EmptyHint>
      ) : (
        <div className="grid gap-4 md:grid-cols-2">
          {items.map((plugin) => (
            <Card key={plugin.id}>
              <CardHeader>
                <CardTitle className="flex items-center gap-2">
                  <PuzzleIcon className="size-4" />
                  {plugin.name}
                  <Badge variant="secondary">
                    {plugin.source === "builtin" ? "内置" : plugin.source}
                  </Badge>
                </CardTitle>
                <CardDescription>{plugin.description}</CardDescription>
                <CardAction>
                  <Switch
                    aria-label={`启用 ${plugin.name}`}
                    checked={plugin.enabled}
                    disabled={!plugin.available || !plugin.installed || savingId === plugin.id}
                    onCheckedChange={(checked) => {
                      if (checked) {
                        void setEnabled(plugin, true);
                        return;
                      }
                      setConfirm(plugin);
                    }}
                  />
                </CardAction>
              </CardHeader>
              <CardContent className="flex flex-col gap-3 text-sm">
                <div className="flex flex-wrap items-center gap-2">
                  <Badge variant={plugin.enabled ? "secondary" : "outline"}>
                    {plugin.enabled ? "启用" : "停用"}
                  </Badge>
                  <Badge variant="outline">v{plugin.version || "—"}</Badge>
                  <Badge variant="outline">{plugin.channel_count} 个通道</Badge>
                  {!plugin.available ? <Badge variant="destructive">代码缺失</Badge> : null}
                  {!plugin.installed ? <Badge variant="outline">未安装</Badge> : null}
                </div>

                <div className="flex flex-col gap-1.5">
                  <p className="text-sm text-muted-foreground">Webhook 地址模板</p>
                  <div className="flex min-w-0 items-center gap-2 rounded-2xl bg-muted py-1.5 pr-1.5 pl-4">
                    <code className="min-w-0 flex-1 overflow-hidden font-mono text-sm whitespace-nowrap [mask-image:linear-gradient(to_right,black_80%,transparent)]">
                      {plugin.webhook_url}
                    </code>
                    <CopyButton value={plugin.webhook_url} />
                  </div>
                </div>

                <p className="text-sm text-muted-foreground">
                  通道字段：
                  {plugin.channel_fields.length === 0
                    ? "无附加字段"
                    : plugin.channel_fields.map((field) => field.label).join(" / ")}
                </p>

                {!plugin.enabled && plugin.channel_count > 0 ? (
                  <p className="text-sm text-amber-600 dark:text-amber-400">
                    该类型已有通道将停止接收新请求；重新启用后立即恢复，通道配置不会丢失。
                  </p>
                ) : null}
              </CardContent>
            </Card>
          ))}
        </div>
      )}

      <ConfirmDialog
        confirmLabel="停用插件"
        description={
          confirm
            ? `停用「${confirm.name}」后，该类型全部通道将停止接收新请求（当前 ${confirm.channel_count} 个通道），已入队任务不受影响。确定继续吗？`
            : ""
        }
        onConfirm={() => {
          if (!confirm) return;
          const plugin = confirm;
          setConfirm(null);
          void setEnabled(plugin, false);
        }}
        onOpenChange={(open) => {
          if (!open) setConfirm(null);
        }}
        open={confirm !== null}
        title="停用插件"
      />
    </div>
  );
}
