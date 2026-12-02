"use client";

import type { ReactNode } from "react";

import { EmptyHint, ErrorAlert } from "@/components/ui";

/**
 * 列表/表单区域统一的加载、空态与错误展示。
 *
 * `loading` 优先于 `empty`，确保首次加载期间不会同时显示「暂无数据」。
 */
export function PageState({
  loading,
  error,
  empty = false,
  loadingText = "加载中…",
  emptyText = "暂无数据",
  children,
}: {
  loading: boolean;
  error?: string | null;
  empty?: boolean;
  loadingText?: string;
  emptyText?: string;
  children?: ReactNode;
}) {
  return (
    <>
      <ErrorAlert message={error} />
      {loading ? (
        <p className="py-6 text-center text-sm text-muted-foreground">{loadingText}</p>
      ) : empty ? (
        <EmptyHint>{emptyText}</EmptyHint>
      ) : (
        children
      )}
    </>
  );
}
