"use client";

import { useState } from "react";
import { ChevronDown, PuzzleIcon } from "lucide-react";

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
import { Textarea } from "@/components/ui/textarea";
import { StepUpDialog } from "@/components/security/step-up-dialog";
import { ConfirmDialog, CopyButton, EmptyHint, ErrorAlert, PageHeader } from "@/components/ui";
import { useConfirm } from "@/hooks/use-confirm";
import { useStepUp } from "@/hooks/use-step-up";
import { api, messageOf } from "@/lib/api";
import { useApi } from "@/lib/hooks";
import { isAdminOrOwner, useMe } from "@/lib/me";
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
  const adminOrOwner = isAdminOrOwner(me.role);
  const plugins = useApi<PluginInfo[]>(adminOrOwner ? "/api/admin/plugins" : null);
  const customPlugins = useApi<CustomPlugin[]>(
    adminOrOwner ? "/api/admin/custom-plugins" : null,
  );
  const [error, setError] = useState<string | null>(null);
  const [savingId, setSavingId] = useState<string | null>(null);
  const pluginConfirm = useConfirm(setError);
  const [customOpen, setCustomOpen] = useState(false);
  const [customForm, setCustomForm] = useState<CustomForm>(EMPTY_CUSTOM);
  const [customAdvancedOpen, setCustomAdvancedOpen] = useState(false);
  const [customSaving, setCustomSaving] = useState(false);
  const customDeleteConfirm = useConfirm(setError);
  const stepUp = useStepUp();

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
      await stepUp.withStepUp(() =>
        api("/api/admin/custom-plugins", {
          method: "POST",
          body: {
            name: customForm.name.trim(),
            slug: customForm.slug.trim(),
            delivery_headers: deliveryHeaders,
            message_rules: messageRules,
          },
        }),
      );
      setCustomOpen(false);
      setCustomForm(EMPTY_CUSTOM);
      setCustomAdvancedOpen(false);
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
      await stepUp.withStepUp(() =>
        api(`/api/admin/custom-plugins/${plugin.slug}`, {
          method: "PATCH",
          body: { enabled },
        }),
      );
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
      await stepUp.withStepUp(() =>
        api(`/api/admin/custom-plugins/${plugin.slug}`, { method: "DELETE" }),
      );
      await Promise.all([customPlugins.reload(), plugins.reload()]);
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setSavingId(null);
    }
  }

  if (!adminOrOwner) {
    return (
      <div>
        <PageHeader
          title="插件管理"
          description="管理内置与自定义入站插件；停用插件只影响新请求，不删除通道与历史日志。"
        />
        <EmptyHint>仅管理员与所有者可访问。</EmptyHint>
      </div>
    );
  }

  async function setEnabled(plugin: PluginInfo, enabled: boolean) {
    setSavingId(plugin.id);
    setError(null);
    try {
      await stepUp.withStepUp(() =>
        api(`/api/admin/plugins/${plugin.id}`, {
          method: "PATCH",
          body: { enabled },
        }),
      );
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
        description="管理内置与自定义入站插件；停用插件只影响新请求，不删除通道与历史日志。"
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
                      pluginConfirm.ask({
                        title: "停用插件",
                        description: `停用「${plugin.name}」后，该类型全部通道将停止接收新请求（当前 ${plugin.channel_count} 个通道），已入队任务不受影响。确定继续吗？`,
                        action: () => setEnabled(plugin, false),
                      });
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
              创建后到「投递中心」新增通道即可获得 Webhook Token；通道默认仅校验 Webhook
              Token，如需 HMAC 签名校验可在新建通道的「高级选项」中选择签名模式。
            </CardDescription>
            <CardAction>
              <Button
                size="sm"
                onClick={() => {
                  setCustomAdvancedOpen(false);
                  setCustomOpen(true);
                }}
              >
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
                          onClick={() =>
                            customDeleteConfirm.ask({
                              title: "删除自定义插件",
                              confirmLabel: "删除插件",
                              description: `删除「${plugin.name}」后其 Webhook 将停止接收；同类型的已有通道会自动停用（数据保留，可在「投递中心」手动清理）。`,
                              action: () => deleteCustom(plugin),
                            })
                          }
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
              <div className="rounded-xl border">
                <button
                  aria-expanded={customAdvancedOpen}
                  className="flex w-full items-center justify-between gap-2 px-3 py-2 text-sm font-medium"
                  type="button"
                  onClick={() => setCustomAdvancedOpen((open) => !open)}
                >
                  高级选项
                  <ChevronDown
                    aria-hidden="true"
                    className={`size-4 transition-transform ${
                      customAdvancedOpen ? "rotate-180" : ""
                    }`}
                  />
                </button>
                {customAdvancedOpen ? (
                  <div className="border-t px-3 py-3">
                    <Field>
                      <FieldLabel htmlFor="custom-headers">识别请求头</FieldLabel>
                      <Textarea
                        id="custom-headers"
                        rows={3}
                        placeholder="X-Delivery-Id, X-Request-Id"
                        value={customForm.headers}
                        onChange={(event) => setCustomField("headers", event.target.value)}
                      />
                      <FieldDescription>
                        可选；逗号或换行分隔，按顺序取第一个非空值作为投递 ID，缺失时回退
                        X-QBot-Nonce；仅在请求携带投递 ID 时用于防重放去重，都未携带则不去重。
                      </FieldDescription>
                    </Field>
                  </div>
                ) : null}
              </div>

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

      <StepUpDialog {...stepUp.dialogProps} />
      <ConfirmDialog {...customDeleteConfirm.dialogProps} />
      <ConfirmDialog {...pluginConfirm.dialogProps} />
    </div>
  );
}
