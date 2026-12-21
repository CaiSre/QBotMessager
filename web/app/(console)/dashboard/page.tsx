"use client";

import Link from "next/link";

import { PushTrendChart } from "@/components/charts/push-trend-chart";
import { Badge } from "@/components/ui/badge";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { EmptyHint, ErrorAlert, PageHeader } from "@/components/ui";
import { formatDateTime, formatPercent, truncate } from "@/lib/format";
import { useApi } from "@/lib/hooks";
import { isAdminOrOwner, useMe } from "@/lib/me";
import { hookTypeLabel, type Stats } from "@/lib/types";

function Metric({ label, value, hint }: { label: string; value: string; hint?: string }) {
  return (
    <Card size="sm">
      <CardContent className="flex flex-col gap-1">
        <p className="text-sm text-muted-foreground">{label}</p>
        <p className="font-heading text-3xl font-medium tabular-nums tracking-tight">{value}</p>
        {hint ? <p className="text-sm text-muted-foreground">{hint}</p> : null}
      </CardContent>
    </Card>
  );
}

function percent(value: number | null | undefined): string {
  return value == null ? "—" : formatPercent(value);
}

export default function DashboardPage() {
  const me = useMe();
  const { data, error, loading } = useApi<Stats>("/api/stats");

  const trend = data?.trend ?? [];
  const bySource = data?.by_source ?? [];
  const recentFailures = data?.recent_failures ?? [];
  const business = data?.business;
  const operations = data?.operations;

  const todayTotal = business?.today_total ?? 0;
  const businessDelivered = business?.delivered ?? 0;
  const waitingToken = business?.waiting_token ?? 0;
  const businessFailed = business?.failed ?? 0;
  const businessExpired = business?.expired ?? 0;
  const completedDeliveries =
    (business?.delivered ?? 0) +
    (business?.partial ?? 0) +
    (business?.failed ?? 0) +
    (business?.expired ?? 0);
  const businessRate =
    completedDeliveries > 0 ? (business?.success_rate ?? 0) : null;
  const weekTotal = trend.reduce((sum, day) => sum + (day.count ?? 0), 0);
  const todayTrendTotal =
    trend.length > 0 ? (trend[trend.length - 1]?.count ?? 0) : 0;

  const legsTotal = operations?.legs_total;
  const legsSucceeded = operations?.legs_succeeded;
  const targetsTotal = operations?.targets_total;
  const targetsDelivered =
    operations?.targets_delivered == null
      ? undefined
      : operations.targets_delivered +
        (operations.targets_delivered_unconfirmed ?? 0);
  const targetRate =
    operations?.targets_success_rate ??
    (targetsTotal && targetsDelivered != null
      ? targetsDelivered / targetsTotal
      : null);
  const legsRate =
    operations?.legs_success_rate ??
    (legsTotal ? (legsSucceeded ?? 0) / legsTotal : null);
  const unconfirmed = operations?.targets_delivered_unconfirmed ?? undefined;
  const fallbackRate = legsTotal ? operations?.fallback_rate : null;

  return (
    <div>
      <PageHeader
        description={
          isAdminOrOwner(me.role)
            ? "全站消息投递结果与 provider 运维质量"
            : "我的消息投递结果与 provider 运维质量"
        }
        title="概览"
      />
      <ErrorAlert message={error} />

      {loading && !data ? <p className="text-sm text-muted-foreground">加载中…</p> : null}

      {data ? (
        <div className="flex flex-col gap-6">
          <section className="flex flex-col gap-3">
            <div className="flex flex-wrap items-baseline justify-between gap-2">
              <div>
                <h2 className="font-heading text-lg font-medium">消息投递</h2>
                <p className="text-sm text-muted-foreground">
                  以 delivery 为单位；等待微信上下文与已取消不计入完全成功率分母。
                </p>
              </div>
              <Badge variant="outline">今日</Badge>
            </div>
            <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4">
              <Metric
                hint="逻辑消息数"
                label="今日 delivery"
                value={String(todayTotal)}
              />
              <Metric
                hint={`失败 ${businessFailed} · 过期 ${businessExpired}`}
                label="完全送达"
                value={String(businessDelivered)}
              />
              <Metric
                hint="waiting_token 不进入分母"
                label="完全成功率"
                value={percent(businessRate)}
              />
              <Metric
                hint="等待用户私聊恢复上下文"
                label="等待微信上下文"
                value={String(waitingToken)}
              />
            </div>
          </section>

          <section className="flex flex-col gap-3">
            <div className="flex flex-wrap items-baseline justify-between gap-2">
              <div>
                <h2 className="font-heading text-lg font-medium">运维质量</h2>
                <p className="text-sm text-muted-foreground">
                  按 provider leg 与 target 分层；未确认计入送达，同时单独统计。
                </p>
              </div>
              <Badge variant="secondary">provider</Badge>
            </div>
            <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4">
              <Metric
                hint={
                  legsTotal == null
                    ? "成功 / 总数"
                    : `成功率 ${formatPercent(legsRate ?? 0)} · 成功 ${legsSucceeded ?? 0}/${legsTotal}`
                }
                label="Provider legs"
                value={
                  legsTotal == null
                    ? "—"
                    : `${legsSucceeded ?? 0}/${legsTotal}`
                }
              />
              <Metric
                hint="送达 + 未确认 / target 总数"
                label="Target 送达率"
                value={percent(targetRate)}
              />
              <Metric
                hint={
                  operations?.fallback_count != null
                    ? `fallback ${operations.fallback_count} 次 · 成功 ${operations.fallback_succeeded ?? 0} 次`
                    : "主备切换使用率"
                }
                label="Fallback 使用率"
                value={percent(fallbackRate)}
              />
              <Metric
                hint={
                  operations?.unconfirmed_rate != null
                    ? `比例 ${formatPercent(operations.unconfirmed_rate)}`
                    : "微信成功但无消息 ID"
                }
                label="未确认送达"
                value={unconfirmed == null ? "—" : String(unconfirmed)}
              />
            </div>
          </section>

          <div className="grid gap-4 lg:grid-cols-5">
            <PushTrendChart className="lg:col-span-3" data={trend} />

            <Card className="lg:col-span-2">
              <CardHeader>
                <CardTitle>今日投递来源</CardTitle>
              </CardHeader>
              <CardContent>
                {bySource.length === 0 ? (
                  <EmptyHint>今日暂无投递</EmptyHint>
                ) : (
                  <ul className="flex flex-col gap-3">
                    {bySource.map((row) => (
                      <li className="flex items-center justify-between" key={row.source}>
                        <span className="text-sm">{row.source || "未设置"}</span>
                        <Badge variant="secondary">{row.count}</Badge>
                      </li>
                    ))}
                  </ul>
                )}
              </CardContent>
            </Card>
          </div>

          <p className="text-sm text-muted-foreground">
            近 7 日共 {weekTotal} 个已尝试 target，其中今天 {todayTrendTotal} 个。
          </p>

          <Card>
            <CardHeader>
              <CardTitle>最近失败</CardTitle>
              <CardDescription>
                查看完整 delivery 时间线请前往{" "}
                <Link className="text-primary hover:underline" href="/logs">
                  投递记录
                </Link>
              </CardDescription>
            </CardHeader>
            <CardContent>
              {recentFailures.length === 0 ? (
                <EmptyHint>没有失败记录</EmptyHint>
              ) : (
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>时间</TableHead>
                      <TableHead>消息来源</TableHead>
                      <TableHead>钩子类型</TableHead>
                      <TableHead>目标</TableHead>
                      <TableHead>错误码</TableHead>
                      <TableHead>错误信息</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {recentFailures.map((row) => (
                      <TableRow key={row.id}>
                        <TableCell>{formatDateTime(row.created_at)}</TableCell>
                        <TableCell>{row.push_source || "未设置"}</TableCell>
                        <TableCell>{hookTypeLabel(row.hook_type)}</TableCell>
                        <TableCell>{row.target ?? "—"}</TableCell>
                        <TableCell>{row.error_code ?? "—"}</TableCell>
                        <TableCell>{truncate(row.error_message, 48)}</TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              )}
            </CardContent>
          </Card>
        </div>
      ) : null}
    </div>
  );
}
