"use client";

import { useRef, useState, type ComponentProps, type FormEvent } from "react";
import { useRouter } from "next/navigation";

import { StepUpDialog } from "@/components/security/step-up-dialog";
import { api, messageOf } from "@/lib/api";
import { useMe, useRefreshMe } from "@/lib/me";
import { withStepUp as runWithStepUp } from "@/lib/stepup";
import { clearApiCache } from "@/lib/swr";

type StepUpDialogProps = ComponentProps<typeof StepUpDialog>;

export function useStepUp() {
  const me = useMe();
  const router = useRouter();
  const refreshMe = useRefreshMe();

  const [open, setOpen] = useState(false);
  const [password, setPassword] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const resolver = useRef<((ok: boolean) => void) | null>(null);
  const pending = useRef<Promise<boolean> | null>(null);

  function request(): Promise<boolean> {
    const current = pending.current;
    if (current) return current;
    setPassword("");
    setError(null);
    setOpen(true);
    const { promise, resolve } = Promise.withResolvers<boolean>();
    pending.current = promise;
    resolver.current = resolve;
    return promise;
  }

  function settle(ok: boolean) {
    resolver.current?.(ok);
    resolver.current = null;
    pending.current = null;
    setOpen(false);
  }

  async function verify(): Promise<boolean> {
    if (await request()) return true;
    throw new Error("已取消身份验证，操作未执行");
  }

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!password) {
      setError("请填写密码");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await api("/api/auth/me/verify", {
        method: "POST",
        body: { password },
      });
      await refreshMe();
      settle(true);
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setBusy(false);
    }
  }

  async function relogin() {
    try {
      await api("/api/auth/logout", { method: "POST" });
    } catch {
      // 退出失败也回到登录页，凭据可通过重新登录刷新。
    }
    await clearApiCache();
    settle(false);
    router.replace("/login");
  }

  const dialogProps: StepUpDialogProps = {
    open,
    hasPassword: me.has_password,
    password,
    error,
    busy,
    onOpenChange: (nextOpen) => {
      if (!nextOpen) settle(false);
    },
    onPasswordChange: setPassword,
    onSubmit: (event) => void submit(event),
    onCancel: () => settle(false),
    onRelogin: () => void relogin(),
  };

  return {
    // 整页跳转等无法捕获 403 的场景可显式预检；取消时抛错由调用方提示。
    verify,
    withStepUp: <T>(run: () => Promise<T>) => runWithStepUp(verify, run),
    dialogProps,
  };
}
