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
  FieldError,
  FieldGroup,
  FieldLabel,
} from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { api, messageOf } from "@/lib/api";
import type { Recipient } from "@/lib/types";

export function RecipientDialog({
  open,
  recipient,
  error,
  onOpenChange,
  onSaved,
  onError,
}: {
  open: boolean;
  recipient: Recipient | null;
  error: string | null;
  onOpenChange: (open: boolean) => void;
  onSaved: (recipient: Recipient) => void | Promise<void>;
  onError: (message: string | null) => void;
}) {
  const [name, setName] = useState("");
  const [enabled, setEnabled] = useState(true);
  const [nameError, setNameError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!open) return;
    setName(recipient?.name ?? "");
    setEnabled(recipient?.enabled ?? true);
    setNameError(null);
  }, [open, recipient]);

  async function saveRecipient(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!name.trim()) {
      setNameError("请填写接收人名称");
      return;
    }
    setSaving(true);
    setNameError(null);
    onError(null);
    try {
      const saved = await api<Recipient>(
        recipient ? `/api/recipients/${recipient.id}` : "/api/recipients",
        {
          method: recipient ? "PATCH" : "POST",
          body: { name: name.trim(), enabled },
        },
      );
      onOpenChange(false);
      await onSaved(saved);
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
          <DialogTitle>{recipient ? "编辑接收人" : "新增接收人"}</DialogTitle>
          <DialogDescription>
            接收人是逻辑对象，可在多个 QQ/微信投递账号下分别绑定平台身份。
          </DialogDescription>
        </DialogHeader>
        <form noValidate onSubmit={(event) => void saveRecipient(event)}>
          <FieldGroup className="gap-4">
            <Field data-invalid={Boolean(nameError)}>
              <FieldLabel htmlFor="recipient-name">名称</FieldLabel>
              <Input
                aria-invalid={Boolean(nameError) || undefined}
                id="recipient-name"
                maxLength={128}
                placeholder="例如：值班群负责人"
                value={name}
                onChange={(event) => {
                  setName(event.target.value);
                  setNameError(null);
                }}
              />
              <FieldError>{nameError}</FieldError>
            </Field>
            <div className="flex items-center gap-2">
              <Switch checked={enabled} id="recipient-enabled" onCheckedChange={setEnabled} />
              <Label htmlFor="recipient-enabled">启用该接收人</Label>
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
                {saving ? "保存中…" : recipient ? "保存" : "创建"}
              </Button>
            </div>
          </FieldGroup>
        </form>
      </DialogContent>
    </Dialog>
  );
}
