"use client";

import { useEffect, useMemo, useRef, useState } from "react";
import QRCode from "qrcode";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import { api, messageOf } from "@/lib/api";
import { formatDateTime } from "@/lib/format";
import { useApi } from "@/lib/hooks";
import type { DeliveryAccount, WechatLoginSession } from "@/lib/types";

const LOGIN_POLL_MS = 2000;

const LOGIN_STEPS = [
  { label: "获取二维码", statuses: ["wait"] },
  {
    label: "手机扫码确认",
    statuses: ["scaned", "scaned_but_redirect", "need_verifycode"],
  },
  { label: "完成登录", statuses: ["confirmed"] },
] as const;

function isTerminalStatus(status: string): boolean {
  return [
    "confirmed",
    "expired",
    "verify_code_blocked",
    "binded_redirect",
    "need_owner_confirm",
    "login_expired",
    "error",
  ].includes(status);
}

function loginStepState(
  current: string,
  step: (typeof LOGIN_STEPS)[number],
): "done" | "active" | "pending" {
  const currentIndex = LOGIN_STEPS.findIndex((item) =>
    (item.statuses as readonly string[]).includes(current),
  );
  const stepIndex = LOGIN_STEPS.indexOf(step);
  if (current === "confirmed" || (currentIndex >= 0 && stepIndex < currentIndex)) {
    return "done";
  }
  if (stepIndex === currentIndex) return "active";
  return "pending";
}

function statusText(session: WechatLoginSession): string {
  switch (session.status) {
    case "wait":
      return "等待扫码，请使用微信扫描二维码。";
    case "scaned":
      return "已扫码，请在手机上确认登录。";
    case "scaned_but_redirect":
      return `已扫码，正在切换到确认域名${session.redirect_host ? `（${session.redirect_host}）` : ""}，请继续在手机上完成确认。`;
    case "need_verifycode":
      return "微信要求输入验证码，请输入手机微信中显示的数字。";
    case "confirmed":
      return "扫码登录成功，账号凭据已保存。";
    case "expired":
      return "二维码已过期，请重新获取。";
    case "verify_code_blocked":
      return "验证码错误次数过多，请重新获取二维码。";
    case "binded_redirect":
      return "该微信已绑定过机器人，但本次扫码没有返回新的可用 token；账号不会标记为正常，请重新扫码或在微信内解除后重试。";
    case "need_owner_confirm":
      return "微信机器人所有者已变化，需要二次确认是否将账号归属转移给当前登录用户并完成登录。";
    case "login_expired":
      return "微信登录已失效，请重新扫码。";
    default:
      return session.message || `登录状态：${session.status}`;
  }
}

export function WechatLoginDialog({
  open,
  account,
  onOpenChange,
  onLoggedIn,
}: {
  open: boolean;
  account: DeliveryAccount | null;
  onOpenChange: (open: boolean) => void;
  onLoggedIn: () => void | Promise<void>;
}) {
  const [session, setSession] = useState<WechatLoginSession | null>(null);
  const [starting, setStarting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [verifyCode, setVerifyCode] = useState("");
  const [verifying, setVerifying] = useState(false);
  const [confirmingOwner, setConfirmingOwner] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const [qrImage, setQrImage] = useState<string | null>(null);
  const [polling, setPolling] = useState(false);
  const confirmedRef = useRef(false);

  const livePath =
    open && session ? `/api/wechat-login-sessions/${session.id}` : null;
  const live = useApi<WechatLoginSession>(livePath, {
    refreshInterval: livePath && polling ? LOGIN_POLL_MS : 0,
    keepPreviousData: false,
  });
  const latest = useMemo(
    () => (session && live.data ? { ...session, ...live.data } : (live.data ?? session)),
    [session, live.data],
  );

  useEffect(() => {
    if (!open || !account) return;
    let cancelled = false;
    confirmedRef.current = false;
    setSession(null);
    setStarting(true);
    setError(null);
    setVerifyCode("");
    setConfirmingOwner(false);
    setQrImage(null);
    setPolling(false);

    void (async () => {
      try {
        const created = await api<WechatLoginSession>(
          `/api/delivery-accounts/${account.id}/wechat-login`,
          { method: "POST" },
        );
        if (!cancelled) {
          setSession(created);
          setPolling(!isTerminalStatus(created.status));
        }
      } catch (err) {
        if (!cancelled) setError(messageOf(err));
      } finally {
        if (!cancelled) setStarting(false);
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [open, account, attempt]);

  useEffect(() => {
    if (latest && isTerminalStatus(latest.status)) setPolling(false);
  }, [latest]);

  useEffect(() => {
    if (!open || !latest) return;
    let cancelled = false;
    const source = latest.qrcode_url?.trim();
    if (!source) {
      setQrImage(null);
      return;
    }
    if (source.startsWith("data:")) {
      setQrImage(source);
      return;
    }
    void QRCode.toDataURL(source, { width: 260, margin: 1 })
      .then((image) => {
        if (!cancelled) setQrImage(image);
      })
      .catch(() => {
        if (!cancelled) setError("二维码内容生成失败，请重新获取。");
      });
    return () => {
      cancelled = true;
    };
  }, [open, latest]);

  useEffect(() => {
    if (!open || !latest || latest.status !== "confirmed" || confirmedRef.current) {
      return;
    }
    confirmedRef.current = true;
    void Promise.resolve(onLoggedIn()).catch((err: unknown) => {
      setError(messageOf(err));
    });
  }, [open, latest, onLoggedIn]);

  async function submitVerifyCode() {
    if (!latest || !verifyCode.trim()) {
      setError("请输入微信显示的数字验证码");
      return;
    }
    setVerifying(true);
    setError(null);
    try {
      await api(`/api/wechat-login-sessions/${latest.id}/verify-code`, {
        method: "POST",
        body: { verify_code: verifyCode.trim() },
      });
      setVerifyCode("");
      await live.reload();
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setVerifying(false);
    }
  }

  async function confirmOwnerChange() {
    if (!latest) return;
    setConfirmingOwner(true);
    setError(null);
    try {
      const updated = await api<WechatLoginSession>(
        `/api/wechat-login-sessions/${latest.id}/confirm-owner-change`,
        { method: "POST" },
      );
      setSession(updated);
      await live.reload();
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setConfirmingOwner(false);
    }
  }

  const terminal = latest ? isTerminalStatus(latest.status) : false;
  const ownerConfirmation = latest?.status === "need_owner_confirm";
  const canRetry = latest
    ? [
        "expired",
        "verify_code_blocked",
        "binded_redirect",
        "need_owner_confirm",
        "login_expired",
        "error",
      ].includes(latest.status)
    : Boolean(error);

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>
            {account?.name ?? "微信账号"}扫码登录
          </DialogTitle>
          <DialogDescription>
            使用手机微信扫描二维码。登录只保存机器人凭据，不会自动创建接收人或绑定。
          </DialogDescription>
        </DialogHeader>

        <div className="flex flex-col items-center gap-3">
          {starting && !latest ? (
            <p className="py-8 text-sm text-muted-foreground">正在获取登录二维码…</p>
          ) : null}

          {qrImage ? (
            <img
              alt="微信 iLink 登录二维码"
              className="rounded-2xl border bg-white p-2"
              height={260}
              src={qrImage}
              width={260}
            />
          ) : null}

          {latest ? (
            <>
              <Alert
                variant={
                  latest.status === "confirmed"
                    ? "default"
                    : ownerConfirmation
                      ? "default"
                      : canRetry
                        ? "destructive"
                        : "default"
                }
              >
                <AlertTitle>
                  {latest.status === "confirmed"
                    ? "登录成功"
                    : ownerConfirmation
                      ? "需要二次确认"
                      : canRetry
                        ? "登录未完成"
                        : "登录进行中"}
                </AlertTitle>
                <AlertDescription>{statusText(latest)}</AlertDescription>
              </Alert>
              <ol className="grid w-full grid-cols-3 gap-2 text-center text-xs">
                {LOGIN_STEPS.map((step) => {
                  const state = loginStepState(latest.status, step);
                  return (
                    <li
                      className={
                        state === "done"
                          ? "rounded-xl bg-emerald-600/10 px-2 py-2 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400"
                          : state === "active"
                            ? "rounded-xl bg-primary/10 px-2 py-2 font-medium text-primary"
                            : "rounded-xl bg-muted px-2 py-2 text-muted-foreground"
                      }
                      key={step.label}
                    >
                      {step.label}
                    </li>
                  );
                })}
              </ol>
              <p className="text-sm text-muted-foreground">
                状态：<code>{latest.status}</code>
                {latest.expires_at
                  ? ` · 会话有效期至 ${formatDateTime(latest.expires_at)}`
                  : ""}
              </p>
            </>
          ) : null}

          {latest?.status === "need_verifycode" ? (
            <div className="flex w-full max-w-sm items-end gap-2">
              <Field className="min-w-0 flex-1">
                <FieldLabel htmlFor="wechat-verify-code">数字验证码</FieldLabel>
                <Input
                  autoComplete="one-time-code"
                  id="wechat-verify-code"
                  inputMode="numeric"
                  value={verifyCode}
                  onChange={(event) =>
                    setVerifyCode(event.target.value.replace(/\D/g, ""))
                  }
                  onKeyDown={(event) => {
                    if (event.key === "Enter") {
                      event.preventDefault();
                      void submitVerifyCode();
                    }
                  }}
                />
              </Field>
              <Button disabled={verifying} onClick={() => void submitVerifyCode()}>
                {verifying ? "提交中…" : "提交验证码"}
              </Button>
            </div>
          ) : null}

          {error ? (
            <Alert variant="destructive">
              <AlertDescription>{error}</AlertDescription>
            </Alert>
          ) : null}
          {live.error ? (
            <p className="text-sm text-destructive">状态轮询暂时失败：{live.error}</p>
          ) : null}
        </div>

        <DialogFooter>
          {latest && live.error && !terminal ? (
            <Button
              disabled={live.loading}
              variant="outline"
              onClick={() => void live.reload()}
            >
              重新检查状态
            </Button>
          ) : null}
          {ownerConfirmation ? (
            <Button
              disabled={confirmingOwner}
              onClick={() => void confirmOwnerChange()}
            >
              {confirmingOwner ? "确认中…" : "确认并完成登录"}
            </Button>
          ) : null}
          {canRetry ? (
            <Button
              variant={ownerConfirmation ? "outline" : "default"}
              onClick={() => setAttempt((value) => value + 1)}
            >
              重新获取二维码
            </Button>
          ) : null}
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            {terminal && latest?.status === "confirmed" ? "完成" : "关闭"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
