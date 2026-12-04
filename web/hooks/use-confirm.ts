"use client";

import { useCallback, useState } from "react";

import { messageOf } from "@/lib/api";

/** 一次删除类确认请求；目标对象在 ask 时被闭包固定。 */
export interface ConfirmRequest {
  title: string;
  description: string;
  confirmLabel?: string;
  action: () => Promise<void>;
}

/**
 * 删除类确认框的公共状态。
 *
 * 原先各页面都是「先关框再发请求」：请求失败时用户已经看不到正在处理的对象，
 * 也没有进行中反馈。这里保持对话框打开，把 isPending 交给 ConfirmDialog，
 * 请求结束后再关闭。
 */
export function useConfirm(setError: (message: string | null) => void) {
  const [request, setRequest] = useState<ConfirmRequest | null>(null);
  const [isPending, setIsPending] = useState(false);

  const ask = useCallback((next: ConfirmRequest) => setRequest(next), []);

  const dismiss = useCallback(() => {
    if (!isPending) setRequest(null);
  }, [isPending]);

  const run = useCallback(async () => {
    if (!request || isPending) return;
    // 目标取自本次渲染的 request，避免异步期间状态被替换后删错对象。
    const current = request;
    setIsPending(true);
    setError(null);
    try {
      await current.action();
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setIsPending(false);
      setRequest(null);
    }
  }, [request, isPending, setError]);

  return {
    ask,
    isPending,
    // 与 ConfirmDialog 的 props 对齐，调用点展开一次即可
    dialogProps: {
      open: request !== null,
      title: request?.title ?? "",
      description: request?.description ?? "",
      confirmLabel: request?.confirmLabel ?? "确认删除",
      isPending,
      onConfirm: () => void run(),
      onOpenChange: (open: boolean) => {
        if (!open) dismiss();
      },
    },
  };
}
