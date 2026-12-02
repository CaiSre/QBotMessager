"use client";

import { useState } from "react";
import { PuzzleIcon } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldDescription, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { ConfirmDialog, CopyButton, EmptyHint, ErrorAlert, PageHeader } from "@/components/ui";
import { api, messageOf } from "@/lib/api";
import { useApi } from "@/lib/hooks";
import { isSuperAdmin, useMe } from "@/lib/me";
import type { CustomPlugin, PluginInfo } from "@/lib/types";

interface CustomForm {
  name: string;
  slug: string;
  headers: string;
  title: string;
  content: string;
  source: string;
  url: string;
}

const EMPTY_CUSTOM: CustomForm = {
  name: "",
  slug: "",
  headers: "",
  title: "",
  content: "",
  source: "",
  url: "",
};

export default function PluginsPage() {
  const me = useMe();
  const superAdmin = isSuperAdmin(me.role);
  const plugins = useApi<PluginInfo[]>(superAdmin ? "/api/admin/plugins" : null);
  const customPlugins = useApi<CustomPlugin[]>(
    superAdmin ? "/api/admin/custom-plugins" : null,
  );
  const [error, setError] = useState<string | null>(null);
  const [savingId, setSavingId] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<PluginInfo | null>(null);
  const [customOpen, setCustomOpen] = useState(false);
  const [customForm, setCustomForm] = useState<CustomForm>(EMPTY_CUSTOM);
  const [customSaving, setCustomSaving] = useState(false);
  const [customConfirm, setCustomConfirm] = useState<CustomPlugin | null>(null);

  const items = plugins.data ?? [];
  const builtinItems = items.filter((plugin) => plugin.source === "builtin");
  const customItems = customPlugins.data ?? [];

  function setCustomField(key: keyof CustomForm, value: string) {
    setCustomForm((prev) => ({ ...prev, [key]: value }));
  }

  async function createCustom(event: React.FormEvent) {
    event.preventDefault();
    setCustomSaving(true);
    setError(null);
    try {
      const deliveryHeaders = customForm.headers
        .split(/[,，\n]/)
        .map((item) => item.trim())
        .filter(Boolean);
      const mapping: Record<string, string> = {
        title: customForm.title.trim(),
        content: customForm.content.trim(),
        source: customForm.source.trim(),
        url: customForm.url.trim(),
      };
      const messageRules: Record<string, string> = {};
      for (const [key, value] of Object.entries(mapping)) {
        if (value) messageRules[key] = value;
      }
      await api("/api/admin/custom-plugins", {
        method: "POST",
        body: {
          name: customForm.name.trim(),
          slug: customForm.slug.trim(),
          delivery_headers: deliveryHeaders,
          message_rules: messageRules,
        },
      });
      setCustomOpen(false);
      setCustomForm(EMPTY_CUSTOM);
      await Promise.all([customPlugins.reload(), plugins.reload()]);
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setCustomSaving(false);
    }
  }

  async function setCustomEnabled(plugin: CustomPlugin, enabled: boolean) {
    setSavingId(plugin.hook_type);
    setError(null);
    try {
      await api(`/api/admin/custom-plugins/${plugin.slug}`, {
        method: "PATCH",
        body: { enabled },
      });
      await Promise.all([customPlugins.reload(), plugins.reload()]);
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setSavingId(null);
    }
  }

  async function deleteCustom(plugin: CustomPlugin) {
    setSavingId(plugin.hook_type);
    setError(null);
    try {
      await api(`/api/admin/custom-plugins/${plugin.slug}`, { method: "DELETE" });
      await Promise.all([customPlugins.reload(), plugins.reload()]);
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setSavingId(null);
    }
  }

  if (!superAdmin) {
    return (
      <div>
        <PageHeader
          title="插件管理"
          description="入站接口插件随版本内置，可独立启停；停用只影响新请求，不删除通道与历史日志。"
        />
        <EmptyHint>仅超级管理员可访问。</EmptyHint>
      </div>
    );
  }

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
      <ErrorAlert message={error ?? plugins.error ?? customPlugins.error} />

      {plugins.loading && items.length === 0 ? (
        <EmptyHint>加载中…</EmptyHint>
      ) : builtinItems.length === 0 ? (
        <EmptyHint>没有可用的入站插件</EmptyHint>
      ) : (
        <div className="grid gap-4 md:grid-cols-2">
          {builtinItems.map((plugin) => (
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

      <div className="mt-8">
        <Card>
          <CardHeader>
            <CardTitle>自定义插件</CardTitle>
            <CardDescription>
              创建后到「机器人」页新增通道即可获得带 token 的 Webhook 地址；首版仅接收 JSON
              请求，不校验签名。
            </CardDescription>
            <CardAction>
              <Button size="sm" onClick={() => setCustomOpen(true)}>
                新增自定义插件
              </Button>
            </CardAction>
          </CardHeader>
          <CardContent>
            {customPlugins.loading && customItems.length === 0 ? (
              <EmptyHint>加载中…</EmptyHint>
            ) : customItems.length === 0 ? (
              <EmptyHint>还没有自定义插件</EmptyHint>
            ) : (
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>名称</TableHead>
                    <TableHead>状态</TableHead>
                    <TableHead>Webhook 地址</TableHead>
                    <TableHead>操作</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {customItems.map((plugin) => (
                    <TableRow key={plugin.id}>
                      <TableCell>
                        <div className="font-medium">{plugin.name}</div>
                        <div className="text-sm text-muted-foreground">{plugin.hook_type}</div>
                      </TableCell>
                      <TableCell>
                        <Switch
                          aria-label={`启用 ${plugin.name}`}
                          checked={plugin.enabled}
                          disabled={savingId === plugin.hook_type}
                          onCheckedChange={(checked) => void setCustomEnabled(plugin, checked)}
                        />
                      </TableCell>
                      <TableCell>
                        <div className="flex min-w-0 items-center gap-2 rounded-2xl bg-muted py-1.5 pr-1.5 pl-4">
                          <code className="min-w-0 flex-1 overflow-hidden font-mono text-sm whitespace-nowrap [mask-image:linear-gradient(to_right,black_80%,transparent)]">
                            {plugin.webhook_url}
                          </code>
                          <CopyButton value={plugin.webhook_url} />
                        </div>
                      </TableCell>
                      <TableCell>
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() => setCustomConfirm(plugin)}
                        >
                          删除
                        </Button>
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </CardContent>
        </Card>
      </div>

      <Dialog open={customOpen} onOpenChange={setCustomOpen}>
        <DialogContent className="sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>新增自定义插件</DialogTitle>
          </DialogHeader>
          <form onSubmit={createCustom}>
            <div className="flex flex-col gap-4">
              <Field>
                <FieldLabel htmlFor="custom-name">插件名称</FieldLabel>
                <Input
                  id="custom-name"
                  placeholder="例如：订单系统"
                  value={customForm.name}
                  onChange={(event) => setCustomField("name", event.target.value)}
                />
              </Field>
              <Field>
                <FieldLabel htmlFor="custom-slug">slug</FieldLabel>
                <Input
                  id="custom-slug"
                  placeholder="例如：order-event"
                  value={customForm.slug}
                  onChange={(event) => setCustomField("slug", event.target.value)}
                />
                <FieldDescription>
                  小写字母、数字与连字符；最终插件 ID 为 custom-{"{slug}"}。
                </FieldDescription>
              </Field>
              <Field>
                <FieldLabel htmlFor="custom-headers">识别请求头</FieldLabel>
                <Input
                  id="custom-headers"
                  placeholder="X-Delivery-Id, X-Request-Id"
                  value={customForm.headers}
                  onChange={(event) => setCustomField("headers", event.target.value)}
                />
                <FieldDescription>
                  逗号或换行分隔；按顺序取第一个非空值作为投递 ID，留空则不启用防重放。
                </FieldDescription>
              </Field>

              <p className="text-sm font-medium">字段映射（可选，JSON 路径）</p>
              <Field>
                <FieldLabel htmlFor="custom-title">标题</FieldLabel>
                <Input
                  id="custom-title"
                  placeholder="$.title"
                  value={customForm.title}
                  onChange={(event) => setCustomField("title", event.target.value)}
                />
              </Field>
              <Field>
                <FieldLabel htmlFor="custom-content">正文</FieldLabel>
                <Input
                  id="custom-content"
                  placeholder="$.content"
                  value={customForm.content}
                  onChange={(event) => setCustomField("content", event.target.value)}
                />
              </Field>
              <Field>
                <FieldLabel htmlFor="custom-source">来源</FieldLabel>
                <Input
                  id="custom-source"
                  placeholder="$.source"
                  value={customForm.source}
                  onChange={(event) => setCustomField("source", event.target.value)}
                />
              </Field>
              <Field>
                <FieldLabel htmlFor="custom-url">链接</FieldLabel>
                <Input
                  id="custom-url"
                  placeholder="$.url"
                  value={customForm.url}
                  onChange={(event) => setCustomField("url", event.target.value)}
                />
              </Field>
              <FieldDescription>
                全部留空时把整段 JSON 作为正文；字段缺失时留空。
              </FieldDescription>

              <div className="flex justify-end gap-2">
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => setCustomOpen(false)}
                >
                  取消
                </Button>
                <Button disabled={customSaving} type="submit">
                  {customSaving ? "创建中…" : "创建"}
                </Button>
              </div>
            </div>
          </form>
        </DialogContent>
      </Dialog>

      <ConfirmDialog
        confirmLabel="删除插件"
        description={
          customConfirm
            ? `删除「${customConfirm.name}」后其 Webhook 将停止接收；同类型的已有通道会自动停用（数据保留，可在「机器人」页手动清理）。`
            : ""
        }
        onConfirm={() => {
          if (!customConfirm) return;
          const plugin = customConfirm;
          setCustomConfirm(null);
          void deleteCustom(plugin);
        }}
        onOpenChange={(open) => {
          if (!open) setCustomConfirm(null);
        }}
        open={customConfirm !== null}
        title="删除自定义插件"
      />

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
