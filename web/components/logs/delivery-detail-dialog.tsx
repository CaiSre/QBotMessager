"use client";

import { useState } from "react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { DeliveryStatusBadge } from "@/components/delivery-status-badge";
import { FieldDescription } from "@/components/ui/field";
import { api, messageOf } from "@/lib/api";
import {
  DELIVERY_STATUS_LABELS,
  LEG_STATUS_LABELS,
  TARGET_STATUS_LABELS,
  formatDateTime,
  formatDeliveryProgress,
  parseUtcDateTime,
} from "@/lib/format";
import { useApi } from "@/lib/hooks";
import {
  CHANNEL_MODE_LABELS,
  CHANNEL_SIDE_LABELS,
  DELIVERY_PROVIDER_LABELS,
  hookTypeLabel,
  type DeliveryDetail,
  type DeliveryLeg,
  type DeliveryTarget,
} from "@/lib/types";

const ROLE_LABELS: Record<string, string> = {
  primary: "主通道",
  fallback: "备用通道",
  single: "单通道",
  parallel: "历史并行通道",
};

const DISPATCH_LABELS: Record<string, string> = {
  ready: "等待派发",
  failed: "派发失败",
};

const TARGET_ERROR_LABELS: Record<string, string> = {
  binding_missing: "绑定缺失",
  binding_changed: "绑定已变化",
  account_disabled: "投递账号已停用",
  channel_missing: "通道已删除",
  context_missing: "微信上下文不可用，请接收人私聊机器人",
  "-14": "微信登录失效，请重新扫码登录",
};

interface DeliveryRetryResult {
  id: number;
  request_id: string;
  retry_of_delivery_id: number | null;
  idempotent: boolean;
}

function retryable(delivery: Pick<DeliveryDetail, "status" | "mode">): boolean {
  if (delivery.mode === "parallel") return false;
  return (
    delivery.status === "partial" ||
    delivery.status === "failed" ||
    delivery.status === "expired"
  );
}

function targetName(target: DeliveryTarget): string {
  if (target.target_label) return target.target_label;
  if (target.target_kind === "qq_group") return "QQ 群";
  return target.recipient_name ?? (target.recipient_id ? `接收人 #${target.recipient_id}` : "目标");
}

function targetError(target: DeliveryTarget): string {
  const code = target.error_code ?? "";
  const readable = TARGET_ERROR_LABELS[code];
  const detail = target.error_message ?? "";
  if (readable && detail) return `${code}（${readable}） · ${detail}`;
  if (readable) return `${code}（${readable}）`;
  return [code, detail].filter(Boolean).join(" · ");
}

function isTakeoverTarget(target: DeliveryTarget, showTakeover: boolean): boolean {
  return (
    showTakeover &&
    target.status === "cancelled" &&
    target.cancel_reason === "superseded_by_provider"
  );
}

function targetsForLeg(leg: DeliveryLeg, allTargets: DeliveryTarget[]): DeliveryTarget[] {
  return leg.targets && leg.targets.length > 0
    ? leg.targets
    : allTargets.filter((target) => target.delivery_leg_id === leg.id);
}

function LegTargets({
  leg,
  allTargets,
  showTakeover,
}: {
  leg: DeliveryLeg;
  allTargets: DeliveryTarget[];
  showTakeover: boolean;
}) {
  const targets = targetsForLeg(leg, allTargets);
  if (targets.length === 0) {
    return <FieldDescription>该通道暂无目标明细。</FieldDescription>;
  }
  return (
    <div className="flex flex-col gap-2">
      {targets.map((target) => {
        const superseded = isTakeoverTarget(target, showTakeover);
        const waitingForWechat =
          leg.provider === "wechat_ilink" && target.status === "pending" && target.error_code === "-2";
        const pendingDate = parseUtcDateTime(target.pending_expires_at);
        const pendingExpiresAt =
          target.status === "pending" &&
          pendingDate !== null &&
          pendingDate.getTime() > Date.now()
            ? target.pending_expires_at
            : null;
        return (
          <div
            className="flex flex-col gap-2 rounded-2xl border bg-muted/20 px-3 py-2"
            key={target.id}
          >
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-sm font-medium">{targetName(target)}</span>
              {target.provider ? (
                <Badge variant="outline">
                  {CHANNEL_SIDE_LABELS[target.provider]}
                </Badge>
              ) : null}
              <DeliveryStatusBadge
                label={
                  superseded
                    ? "已转投"
                    : waitingForWechat
                      ? "等待微信回复"
                      : (TARGET_STATUS_LABELS[target.status] ?? target.status)
                }
                status={target.status}
              />
              {pendingExpiresAt ? (
                <span className="text-sm text-muted-foreground">
                  待补发至 {formatDateTime(pendingExpiresAt)}
                </span>
              ) : null}
            </div>
            {superseded ? (
              <div className="flex flex-col gap-1 text-sm">
                <p className="text-destructive">
                  {target.error_code === "-2"
                    ? `微信上下文已过期（-2）${target.error_message ? ` · ${target.error_message}` : ""}`
                    : targetError(target)}
                </p>
                <p className="text-muted-foreground">因 QQ 已送达而取消</p>
              </div>
            ) : waitingForWechat ? (
              <p className="text-sm text-amber-800 dark:text-amber-300">
                微信上下文已失效（-2），请该接收人私聊机器人恢复推送。
              </p>
            ) : target.error_code || target.error_message ? (
              <p className="text-sm text-destructive">{targetError(target)}</p>
            ) : null}
          </div>
        );
      })}
    </div>
  );
}

export function DeliveryDetailDialog({
  deliveryId,
  onOpenChange,
  onRetried,
}: {
  deliveryId: number | null;
  onOpenChange: (open: boolean) => void;
  onRetried: () => void | Promise<void>;
}) {
  const detail = useApi<DeliveryDetail>(
    deliveryId ? `/api/deliveries/${deliveryId}` : null,
    { keepPreviousData: false },
  );
  const [retrying, setRetrying] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [retryMessage, setRetryMessage] = useState<string | null>(null);
  const data = detail.data;
  const legs = data?.legs ?? [];
  const allTargets = data?.targets ?? [];
  const showTakeover = data?.mode === "failover";
  const content = data?.content ?? data?.rendered_content ?? data?.content_preview;

  async function retryDelivery() {
    if (!data) return;
    setRetrying(true);
    setRetryMessage(null);
    setError(null);
    try {
      const result = await api<DeliveryRetryResult>(
        `/api/deliveries/${data.id}/retry`,
        { method: "POST" },
      );
      setRetryMessage(
        result.idempotent
          ? `该请求已处理，沿用重试记录 #${result.id}。`
          : `已创建重试记录 #${result.id}，原投递记录保持不变。`,
      );
      await onRetried();
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setRetrying(false);
    }
  }

  return (
    <Dialog open={deliveryId !== null} onOpenChange={onOpenChange}>
      <DialogContent className="grid-cols-[minmax(0,1fr)] max-h-[90dvh] overflow-y-auto wrap-anywhere sm:max-w-3xl">
        <DialogHeader>
          <DialogTitle>投递详情 #{deliveryId}</DialogTitle>
          <DialogDescription>
            查看消息内容、各平台的投递过程和每个目标的送达结果。
          </DialogDescription>
        </DialogHeader>

        {detail.loading && !data ? (
          <p className="py-8 text-center text-sm text-muted-foreground">加载时间线…</p>
        ) : null}
        {detail.error ? (
          <Alert variant="destructive">
            <AlertDescription>{detail.error}</AlertDescription>
          </Alert>
        ) : null}

        {data ? (
          <div className="flex flex-col gap-5">
            <div className="flex flex-wrap items-center gap-2">
              <DeliveryStatusBadge
                label={DELIVERY_STATUS_LABELS[data.status] ?? data.status}
                status={data.status}
              />
              <Badge variant="outline">{hookTypeLabel(data.hook_type)}</Badge>
              {data.mode ? (
                <Badge variant="secondary">
                  {data.mode === "parallel"
                    ? "历史并行"
                    : CHANNEL_MODE_LABELS[data.mode]}
                </Badge>
              ) : null}
              {data.retry_of_delivery_id ? (
                <Badge variant="outline">重试自 #{data.retry_of_delivery_id}</Badge>
              ) : null}
            </div>

            <dl className="grid gap-3 text-sm sm:grid-cols-[8rem_minmax(0,1fr)]">
              <dt className="text-muted-foreground">请求 ID</dt>
              <dd className="break-all font-mono">{data.request_id}</dd>
              <dt className="text-muted-foreground">推送来源</dt>
              <dd>{data.push_source || "—"}</dd>
              <dt className="text-muted-foreground">创建时间</dt>
              <dd>{formatDateTime(data.created_at)}</dd>
              <dt className="text-muted-foreground">完成时间</dt>
              <dd>{formatDateTime(data.finished_at)}</dd>
              <dt className="text-muted-foreground">目标汇总</dt>
              <dd>
                {formatDeliveryProgress(data)} · 失败 {data.failed_count ?? 0}
              </dd>
            </dl>

            {data.mode === "failover" ? (
              <FieldDescription>
                每位接收人独立切换通道。备用通道送达后，该接收人计为已送达，时间线仍保留主通道的失败记录。
              </FieldDescription>
            ) : null}
            {data.mode === "parallel" ? (
              <FieldDescription>
                历史并行记录仅供查看，无法重试。如需继续投递，请先将原通道迁移为单通道或主备。
              </FieldDescription>
            ) : null}

            <div className="flex flex-col gap-3">
              <p className="font-heading text-base font-medium">投递时间线</p>
              {legs.length === 0 ? (
                <Alert>
                  <AlertTitle>暂无投递明细</AlertTitle>
                  <AlertDescription>
                    正在派发的消息会逐步显示各目标的投递结果。部分历史记录可能没有明细。
                  </AlertDescription>
                </Alert>
              ) : (
                <ol className="relative ml-2 flex flex-col gap-5 border-l pl-6">
                  {legs.map((leg) => {
                    const legTargets = targetsForLeg(leg, allTargets);
                    const legSuperseded =
                      showTakeover &&
                      leg.role === "primary" &&
                      leg.status === "cancelled" &&
                      legTargets.length > 0 &&
                      legTargets.every((target) => isTakeoverTarget(target, true));
                    return (
                      <li className="relative" key={leg.id}>
                        <span className="absolute top-2 -left-[1.9rem] size-3 rounded-full border-2 border-background bg-primary" />
                        <div className="flex flex-col gap-3">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="font-medium">
                              {ROLE_LABELS[leg.role] ?? leg.role}
                            </span>
                            <Badge variant="outline">
                              {DELIVERY_PROVIDER_LABELS[leg.provider]}
                            </Badge>
                            <span className="text-sm text-muted-foreground">
                              {leg.delivery_account_name ??
                                (leg.delivery_account_id
                                  ? `账号 #${leg.delivery_account_id}`
                                  : "未绑定账号")}
                            </span>
                            <DeliveryStatusBadge
                              label={
                                legSuperseded
                                  ? "已转投"
                                  : (LEG_STATUS_LABELS[leg.status] ?? leg.status)
                              }
                              status={leg.status}
                            />
                            {leg.dispatch_state && leg.dispatch_state !== "queued" ? (
                              <Badge variant="outline">{DISPATCH_LABELS[leg.dispatch_state] ?? leg.dispatch_state}</Badge>
                            ) : null}
                          </div>
                          {leg.error_code || leg.error_message ? (
                            <p className="text-sm text-destructive">
                              {leg.error_code ? `${leg.error_code} · ` : ""}
                              {leg.error_message}
                            </p>
                          ) : null}
                          <LegTargets
                            allTargets={allTargets}
                            leg={leg}
                            showTakeover={showTakeover}
                          />
                        </div>
                      </li>
                    );
                  })}
                </ol>
              )}
            </div>

            <div className="flex flex-col gap-2">
              <p className="font-heading text-base font-medium">消息内容</p>
              <div className="max-h-64 overflow-y-auto rounded-2xl border bg-muted/20 p-3 text-sm whitespace-pre-wrap wrap-anywhere">
                {content || "正文已按保留策略清空。"}
              </div>
            </div>

            {retryMessage ? (
              <Alert>
                <AlertDescription>{retryMessage}</AlertDescription>
              </Alert>
            ) : null}
            {retryable(data) ? (
              <FieldDescription>
                手动重试仅发送给失败或过期的目标，并生成新的请求 ID 和目标 ID。
              </FieldDescription>
            ) : null}
          </div>
        ) : null}

        {error ? (
          <Alert variant="destructive">
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        ) : null}

        <DialogFooter>
          <Button
            disabled={detail.validating}
            variant="outline"
            onClick={() => void detail.reload()}
          >
            {detail.validating ? "刷新中…" : "刷新时间线"}
          </Button>
          {data && retryable(data) ? (
            <Button disabled={retrying} onClick={() => void retryDelivery()}>
              {retrying ? "创建中…" : "重试失败目标"}
            </Button>
          ) : null}
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            关闭
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
