"use client";

import type { FormEvent } from "react";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldError, FieldGroup, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";

export function StepUpDialog({
  open,
  hasPassword,
  password,
  error,
  busy,
  onOpenChange,
  onPasswordChange,
  onSubmit,
  onCancel,
  onRelogin,
}: {
  open: boolean;
  hasPassword: boolean;
  password: string;
  error: string | null;
  busy: boolean;
  onOpenChange: (open: boolean) => void;
  onPasswordChange: (value: string) => void;
  onSubmit: (event: FormEvent<HTMLFormElement>) => void;
  onCancel: () => void;
  onRelogin: () => void;
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>验证身份</DialogTitle>
          <DialogDescription>
            为保护账号安全，修改登录方式前需要重新验证身份。
          </DialogDescription>
        </DialogHeader>
        {hasPassword ? (
          <form onSubmit={onSubmit}>
            <FieldGroup className="gap-4">
              <Field data-invalid={Boolean(error)}>
                <FieldLabel htmlFor="step-up-password">当前密码</FieldLabel>
                <Input
                  aria-invalid={Boolean(error) || undefined}
                  autoComplete="current-password"
                  id="step-up-password"
                  type="password"
                  value={password}
                  onChange={(event) => onPasswordChange(event.target.value)}
                />
                <FieldError>{error}</FieldError>
              </Field>
              <div className="flex justify-end gap-2">
                <Button type="button" variant="outline" onClick={onCancel}>
                  取消
                </Button>
                <Button disabled={busy} type="submit">
                  {busy ? "验证中…" : "验证"}
                </Button>
              </div>
            </FieldGroup>
          </form>
        ) : (
          <div className="flex flex-col gap-4">
            <p className="text-sm text-muted-foreground">
              当前账号未设置密码。请退出后使用通行密钥或第三方账号重新登录，再继续操作。
            </p>
            <div className="flex justify-end">
              <Button onClick={() => onRelogin()}>重新登录</Button>
            </div>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
