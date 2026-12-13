"use client";

import { useEffect, useRef, useState } from "react";
import QRCode from "qrcode";

import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { api, messageOf } from "@/lib/api";
import type { BotProfile, QqBindCode, QqBindStatus } from "@/lib/types";

type Phase = "creating" | "waiting" | "expired" | "bound" | "error";

/** 绑定状态轮询间隔。 */
const POLL_INTERVAL_MS = 2000;
const MAX_POLL_FAILURES = 3;

/**
 * 扫码绑定用户 openid。
 *
 * 后端生成带 callback_data 的 QQ 官方分享链接与一次性绑定码；用户扫码添加
 * 机器人（或已是好友时发送绑定码），平台回调把 openid 写入默认接收方。
 */
export function QrBindDialog({
  open,
  bot,
  onOpenChange,
  onBound,
}: {
  open: boolean;
  bot: BotProfile | null;
  onOpenChange: (open: boolean) => void;
  onBound: () => Promise<void>;
}) {
  const [phase, setPhase] = useState<Phase>("creating");
  const [binding, setBinding] = useState<QqBindCode | null>(null);
  const [qr, setQr] = useState<string | null>(null);
  const [boundOpenid, setBoundOpenid] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [callbackUrl, setCallbackUrl] = useState("/qqbot/callback");
  const onBoundRef = useRef(onBound);
  const pollFailuresRef = useRef(0);

  useEffect(() => {
    onBoundRef.current = onBound;
  }, [onBound]);

  // 回调地址按当前访问域名展示；放到 effect 里避免静态导出的 hydration 不一致。
  useEffect(() => {
    if (typeof window !== "undefined") {
      setCallbackUrl(`${window.location.origin}/qqbot/callback`);
    }
  }, []);

  useEffect(() => {
    if (!open || !bot) return;
    let cancelled = false;
    setPhase("creating");
    setBinding(null);
    setQr(null);
    setBoundOpenid(null);
    setError(null);
    pollFailuresRef.current = 0;

    void (async () => {
      try {
        const created = await api<QqBindCode>(
          `/api/bot-profiles/${bot.id}/bind-codes`,
          { method: "POST" },
        );
        const image = await QRCode.toDataURL(created.url, {
          width: 240,
          margin: 1,
        });
        if (cancelled) return;
        setBinding(created);
        setQr(image);
        setPhase("waiting");
      } catch (err) {
        if (cancelled) return;
        setError(messageOf(err));
        setPhase("error");
      }
    })();

    return () => {
      cancelled = true;
    };
  }, [open, bot, attempt]);

  useEffect(() => {
    if (!open || !bot || !binding || phase !== "waiting") return;
    let cancelled = false;
    let timer = 0;

    const poll = async () => {
      try {
        const status = await api<QqBindStatus>(
          `/api/bot-profiles/${bot.id}/bind-codes/${binding.code}`,
        );
        if (cancelled) return;
        pollFailuresRef.current = 0;
        if (status.status === "bound") {
          setBoundOpenid(status.openid);
          setPhase("bound");
          try {
            await onBoundRef.current();
          } catch (refreshErr) {
            setError(messageOf(refreshErr));
            setPhase("error");
          }
          return;
        }
        if (status.status === "expired") {
          setPhase("expired");
          return;
        }
      } catch (err) {
        if (cancelled) return;
        pollFailuresRef.current += 1;
        if (pollFailuresRef.current >= MAX_POLL_FAILURES) {
          setError(messageOf(err));
          setPhase("error");
          return;
        }
      }
      timer = window.setTimeout(() => void poll(), POLL_INTERVAL_MS);
    };

    timer = window.setTimeout(() => void poll(), POLL_INTERVAL_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [open, bot, binding, phase]);

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>扫码绑定用户 openid</DialogTitle>
          <DialogDescription>
            使用手机 QQ 扫码并添加机器人，绑定成功后 openid 会自动写入
            「{bot?.name ?? ""}」的默认接收方。
          </DialogDescription>
        </DialogHeader>

        {phase === "creating" ? (
          <p className="text-sm text-muted-foreground">正在生成二维码…</p>
        ) : null}

        {phase === "error" ? (
          <Alert>
            <AlertDescription>{error ?? "生成二维码失败"}</AlertDescription>
          </Alert>
        ) : null}

        {phase === "waiting" && qr && binding ? (
          <div className="flex flex-col items-center gap-3">
            <img
              alt="QQ 机器人分享二维码"
              className="rounded-md border bg-white p-2"
              height={240}
              src={qr}
              width={240}
            />
            <p className="text-sm text-muted-foreground">
              已添加过机器人？请在单聊中发送：
              <span className="ml-1 font-mono text-foreground">
                绑定 {binding.code}
              </span>
            </p>
            <Alert>
              <AlertDescription>
                需先在 QQ 开放平台为该机器人配置回调地址
                <code className="mx-1 break-all">{callbackUrl}</code>
                （Webhook，端口 80/443/8080/8443），并订阅
                「群聊事件（GROUP_AND_C2C_EVENT）」。
              </AlertDescription>
            </Alert>
          </div>
        ) : null}

        {phase === "expired" ? (
          <Alert>
            <AlertDescription>
              二维码已过期，请重新生成后再次扫码。
            </AlertDescription>
          </Alert>
        ) : null}

        {phase === "bound" ? (
          <Alert>
            <AlertDescription>
              已绑定：
              <span className="ml-1 font-mono">{boundOpenid ?? ""}</span>
            </AlertDescription>
          </Alert>
        ) : null}

        <DialogFooter>
          {phase === "expired" || phase === "error" ? (
            <Button onClick={() => setAttempt((value) => value + 1)}>
              重新生成
            </Button>
          ) : null}
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            {phase === "bound" ? "完成" : "关闭"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
