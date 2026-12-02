"use client";

import { useEffect, useState, type FormEvent } from "react";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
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
import { Textarea } from "@/components/ui/textarea";
import { api, messageOf } from "@/lib/api";
import type { BotProfile } from "@/lib/types";

interface BotForm {
  name: string;
  appid: string;
  secret: string;
  host: string;
  openids: string;
  group: string;
  enabled: boolean;
}

const EMPTY_BOT: BotForm = {
  name: "",
  appid: "",
  secret: "",
  host: "https://api.bot.qq.com",
  openids: "",
  group: "",
  enabled: true,
};

function formFromBot(bot: BotProfile): BotForm {
  return {
    name: bot.name,
    appid: bot.qq_appid,
    secret: "",
    host: bot.qq_host,
    openids: Array.isArray(bot.default_openids) ? bot.default_openids.join("\n") : "",
    group: bot.default_group_openid ?? "",
    enabled: bot.enabled,
  };
}

export function BotDialog({
  open,
  bot,
  onOpenChange,
  onSaved,
  onError,
}: {
  open: boolean;
  bot: BotProfile | null;
  onOpenChange: (open: boolean) => void;
  onSaved: () => Promise<void>;
  onError: (message: string | null) => void;
}) {
  const [form, setForm] = useState<BotForm>(EMPTY_BOT);
  const [errors, setErrors] = useState<{ name?: string; appid?: string; secret?: string }>(
    {},
  );
  const [saving, setSaving] = useState(false);

  // 打开时按当前机器人重置表单；关闭期间的编辑不保留。
  useEffect(() => {
    if (!open) return;
    setForm(bot ? formFromBot(bot) : EMPTY_BOT);
    setErrors({});
  }, [open, bot]);

  async function saveBot(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const next: { name?: string; appid?: string; secret?: string } = {};
    if (!form.name.trim()) next.name = "请填写名称";
    if (!form.appid.trim()) next.appid = "请填写 AppID";
    if (!bot && !form.secret.trim()) next.secret = "请填写 AppSecret";
    setErrors(next);
    if (next.name || next.appid || next.secret) return;
    setSaving(true);
    onError(null);
    try {
      const body: Record<string, unknown> = {
        name: form.name.trim(),
        qq_appid: form.appid.trim(),
        qq_host: form.host.trim() || "https://api.bot.qq.com",
        default_openids: form.openids
          .split(/[\s,，]+/)
          .map((item) => item.trim())
          .filter(Boolean),
        // 空串提交以清空默认群；后端把 Some("") 解释为清除该值，缺省字段才是不修改。
        default_group_openid: form.group.trim(),
        enabled: form.enabled,
      };
      if (form.secret.trim()) body.qq_app_secret = form.secret.trim();
      if (bot) {
        await api(`/api/bot-profiles/${bot.id}`, { method: "PATCH", body });
      } else {
        await api("/api/bot-profiles", { method: "POST", body });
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
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>{bot ? "编辑机器人" : "新增机器人"}</DialogTitle>
        </DialogHeader>
        <form noValidate onSubmit={saveBot}>
          <FieldGroup className="gap-4">
            <Field data-invalid={Boolean(errors.name)}>
              <FieldLabel htmlFor="bot-name">名称</FieldLabel>
              <Input
                aria-invalid={Boolean(errors.name) || undefined}
                id="bot-name"
                placeholder="例如：生产机器人"
                value={form.name}
                onChange={(event) => {
                  setForm((prev) => ({ ...prev, name: event.target.value }));
                  if (errors.name) setErrors(({ name, ...rest }) => rest);
                }}
              />
              <FieldError>{errors.name}</FieldError>
            </Field>
            <Field data-invalid={Boolean(errors.appid)}>
              <FieldLabel htmlFor="bot-appid">AppID</FieldLabel>
              <Input
                aria-invalid={Boolean(errors.appid) || undefined}
                id="bot-appid"
                value={form.appid}
                onChange={(event) => {
                  setForm((prev) => ({ ...prev, appid: event.target.value }));
                  if (errors.appid) setErrors(({ appid, ...rest }) => rest);
                }}
              />
              <FieldError>{errors.appid}</FieldError>
            </Field>
            <Field data-invalid={Boolean(errors.secret)}>
              <FieldLabel htmlFor="bot-secret">AppSecret</FieldLabel>
              <Input
                aria-invalid={Boolean(errors.secret) || undefined}
                autoComplete="new-password"
                id="bot-secret"
                type="password"
                placeholder={bot?.has_secret ? "留空表示不修改" : "QQ 机器人 AppSecret"}
                value={form.secret}
                onChange={(event) => {
                  setForm((prev) => ({ ...prev, secret: event.target.value }));
                  if (errors.secret) setErrors(({ secret, ...rest }) => rest);
                }}
              />
              <FieldDescription>密钥加密后入库，页面只显示掩码。</FieldDescription>
              <FieldError>{errors.secret}</FieldError>
            </Field>
            <Field>
              <FieldLabel htmlFor="bot-host">API 域名</FieldLabel>
              <Input
                id="bot-host"
                value={form.host}
                onChange={(event) =>
                  setForm((prev) => ({ ...prev, host: event.target.value }))
                }
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="bot-openids">默认用户 openid</FieldLabel>
              <Textarea
                id="bot-openids"
                placeholder="每行一个；推送请求未带 openid 时使用"
                rows={2}
                value={form.openids}
                onChange={(event) =>
                  setForm((prev) => ({ ...prev, openids: event.target.value }))
                }
              />
            </Field>
            <Field>
              <FieldLabel htmlFor="bot-group">默认群 group_openid</FieldLabel>
              <Input
                id="bot-group"
                placeholder="可选；优先级高于默认用户"
                value={form.group}
                onChange={(event) =>
                  setForm((prev) => ({ ...prev, group: event.target.value }))
                }
              />
            </Field>
            <div className="flex items-center gap-2">
              <Switch
                checked={form.enabled}
                id="bot-enabled"
                onCheckedChange={(value) =>
                  setForm((prev) => ({ ...prev, enabled: value }))
                }
              />
              <Label htmlFor="bot-enabled">启用该机器人</Label>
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
