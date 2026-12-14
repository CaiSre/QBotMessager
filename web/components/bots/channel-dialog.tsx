"use client";

import { useEffect, useRef, useState, type FormEvent } from "react";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldDescription, FieldGroup, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { api, messageOf } from "@/lib/api";
import type { BotProfile, ChannelSecretResult, PluginInfo } from "@/lib/types";
import type { ChannelResultState } from "./channel-result-dialog";

export function ChannelDialog({
  open,
  plugins,
  bots,
  onOpenChange,
  onCreated,
  onError,
}: {
  open: boolean;
  plugins: PluginInfo[];
  bots: BotProfile[];
  onOpenChange: (open: boolean) => void;
  onCreated: (result: ChannelResultState) => void;
  onError: (message: string | null) => void;
}) {
  const [hookType, setHookType] = useState("");
  const [authMode, setAuthMode] = useState<"signature" | "token">("signature");
  const [pushSource, setPushSource] = useState("");
  const [botId, setBotId] = useState("");
  const [enabled, setEnabled] = useState(true);
  const [fieldValues, setFieldValues] = useState<Record<string, string>>({});
  const [saving, setSaving] = useState(false);
  const initialized = useRef(false);

  // 仅在对话框从关闭切到打开时初始化，避免父组件重渲染清空正在输入的内容。
  useEffect(() => {
    if (!open) {
      initialized.current = false;
      return;
    }
    if (initialized.current) return;
    initialized.current = true;
    setHookType(plugins[0]?.id ?? "");
    setAuthMode("signature");
    setPushSource("");
    setBotId(bots[0] ? String(bots[0].id) : "");
    setEnabled(true);
    setFieldValues({});
  }, [open, plugins, bots]);

  const selectedPlugin = plugins.find((plugin) => plugin.id === hookType);
  const channelFields = selectedPlugin?.channel_fields ?? [];
  const supportsTokenOnly = selectedPlugin?.supports_token_only ?? false;

  const hookTypeItems = plugins.map((plugin) => ({
    label: plugin.name,
    value: plugin.id,
  }));
  const botItems = bots.map((bot) => ({ label: bot.name, value: String(bot.id) }));

  async function createChannel(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!botId) {
      onError("请选择机器人");
      return;
    }
    setSaving(true);
    onError(null);
    try {
      const extraFields: Record<string, string> = {};
      for (const field of selectedPlugin?.channel_fields ?? []) {
        const value = (fieldValues[field.key] ?? "").trim();
        if (value) extraFields[field.key] = value;
      }
      const result = await api<ChannelSecretResult>("/api/channels", {
        method: "POST",
        body: {
          hook_type: hookType,
          push_source: pushSource.trim(),
          bot_profile_id: Number(botId),
          enabled,
          auth_mode: authMode,
          ...extraFields,
        },
      });
      onOpenChange(false);
      setFieldValues({});
      // 令牌只在创建时返回一次，关闭后无法再取回。
      onCreated({
        webhookUrl: result.webhook_url ?? "",
        token: result.webhook_token ?? "",
        authMode: result.auth_mode,
        secret: result.secret,
        hookType,
        rotated: false,
      });
    } catch (err) {
      onError(messageOf(err));
    } finally {
      setSaving(false);
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>新增 Webhook 通道</DialogTitle>
        </DialogHeader>
        <form onSubmit={createChannel}>
          <FieldGroup className="gap-4">
            <div className="flex flex-col gap-2">
              <Label htmlFor="channel-hook-type">钩子类型</Label>
              <Select
                items={hookTypeItems}
                value={hookType}
                onValueChange={(value) => {
                  setHookType(String(value));
                  setAuthMode("signature");
                  setFieldValues({});
                }}
              >
                <SelectTrigger className="w-full" id="channel-hook-type">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent alignItemWithTrigger={false}>
                  <SelectGroup>
                    {hookTypeItems.map((item) => (
                      <SelectItem key={item.value} value={item.value}>
                        {item.label}
                      </SelectItem>
                    ))}
                  </SelectGroup>
                </SelectContent>
              </Select>
            </div>
            {supportsTokenOnly ? (
              <div className="flex flex-col gap-2">
                <Label htmlFor="channel-auth-mode">认证方式</Label>
                <Select
                  items={[
                    { label: "签名校验（推荐）", value: "signature" },
                    { label: "仅 Token（兼容无法设置签名头的来源）", value: "token" },
                  ]}
                  value={authMode}
                  onValueChange={(value) => setAuthMode(value as "signature" | "token")}
                >
                  <SelectTrigger className="w-full" id="channel-auth-mode">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent alignItemWithTrigger={false}>
                    <SelectGroup>
                      <SelectItem value="signature">签名校验（推荐）</SelectItem>
                      <SelectItem value="token">
                        仅 Token（兼容无法设置签名头的来源）
                      </SelectItem>
                    </SelectGroup>
                  </SelectContent>
                </Select>
                <FieldDescription>
                  {authMode === "signature"
                    ? "请求需携带 X-QBot-Timestamp、X-QBot-Nonce 与 X-QBot-Signature。"
                    : "只校验 Webhook Token，不校验请求体签名；建议配置识别请求头以启用防重放。"}
                </FieldDescription>
              </div>
            ) : null}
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
            <div className="flex flex-col gap-2">
              <Label htmlFor="channel-bot">推送目标机器人</Label>
              <Select
                items={botItems}
                value={botId}
                onValueChange={(value) => setBotId(String(value))}
              >
                <SelectTrigger className="w-full" id="channel-bot">
                  <SelectValue placeholder="选择机器人" />
                </SelectTrigger>
                <SelectContent alignItemWithTrigger={false}>
                  <SelectGroup>
                    {botItems.map((item) => (
                      <SelectItem key={item.value} value={item.value}>
                        {item.label}
                      </SelectItem>
                    ))}
                  </SelectGroup>
                </SelectContent>
              </Select>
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
                    type={field.kind === "secret" ? "password" : "text"}
                    placeholder={field.required ? "" : "留空时自动生成"}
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
            <div className="flex items-center gap-2">
              <Switch checked={enabled} id="channel-enabled" onCheckedChange={setEnabled} />
              <Label htmlFor="channel-enabled">创建后立即启用</Label>
            </div>
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                取消
              </Button>
              <Button disabled={saving} type="submit">
                {saving ? "创建中…" : "创建"}
              </Button>
            </div>
          </FieldGroup>
        </form>
      </DialogContent>
    </Dialog>
  );
}
