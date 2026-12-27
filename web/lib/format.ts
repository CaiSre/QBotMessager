import type { DeliverySummary } from "./types";

// MySQL DATETIME 丢时区，后端返回的是不带偏移的 UTC 时间。
export function parseUtcDateTime(value: string | null | undefined): Date | null {
  if (!value) return null;
  const hasZone = /(?:Z|[+-]\d{2}:?\d{2})$/.test(value);
  const date = new Date(hasZone ? value : `${value}Z`);
  return Number.isNaN(date.getTime()) ? null : date;
}

export function formatDateTime(value: string | null | undefined): string {
  const date = parseUtcDateTime(value);
  if (!date) return value ? value : "—";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(
    date.getHours(),
  )}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export function formatPercent(value: number): string {
  return `${(value * 100).toFixed(1)}%`;
}

/** 消息汇总已将未确认目标计入送达数，平台运维统计则分开计数。 */
export function formatDeliveryProgress(delivery: DeliverySummary): string {
  const delivered = delivery.delivered_count ?? 0;
  const unconfirmed = delivery.unconfirmed_count ?? 0;
  const total = delivery.targets_total ?? "—";
  return `送达 ${delivered}/${total}${unconfirmed ? `（含未确认 ${unconfirmed}）` : ""}`;
}

export function truncate(value: string | null | undefined, limit = 60): string {
  if (!value) return "—";
  return value.length > limit ? `${value.slice(0, limit)}…` : value;
}

export const DELIVERY_STATUS_LABELS: Record<string, string> = {
  pending: "等待中",
  running: "投递中",
  delivered: "已送达",
  partial: "部分送达",
  failed: "失败",
  waiting_token: "等待微信回复",
  expired: "已过期",
  cancelled: "已取消",
};

export const LEG_STATUS_LABELS: Record<string, string> = {
  pending: "等待中",
  running: "执行中",
  succeeded: "成功",
  failed: "失败",
  skipped: "已跳过",
  cancelled: "已取消",
  not_needed: "无需执行",
};

export const TARGET_STATUS_LABELS: Record<string, string> = {
  pending: "等待中",
  running: "发送中",
  delivered: "已送达",
  delivered_unconfirmed: "已送达（未确认）",
  failed: "失败",
  cancelled: "已取消",
  expired: "已过期",
};

export type StatusTone = "success" | "warning" | "danger" | "info" | "muted";

export function deliveryStatusTone(status: string): StatusTone {
  switch (status) {
    case "delivered":
    case "succeeded":
      return "success";
    case "delivered_unconfirmed":
    case "partial":
    case "waiting_token":
      return "warning";
    case "failed":
    case "expired":
      return "danger";
    case "pending":
    case "running":
      return "info";
    default:
      return "muted";
  }
}
