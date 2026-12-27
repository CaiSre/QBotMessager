"use client";

import Link from "next/link";
import { ChevronDownIcon } from "lucide-react";

import { PushTrendChart } from "@/components/charts/push-trend-chart";
import { Badge } from "@/components/ui/badge";
import {
  Card,
  CardAction,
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

function Metric({ label, value, hint }: { label: string; value: string; hint: string }) {
  return (
    <Card size="sm">
      <CardContent className="flex flex-col gap-1 wrap-anywhere">
        <p className="text-sm text-muted-foreground">{label}</p>
        <p className="font-heading text-2xl font-medium tracking-tight tabular-nums sm:text-3xl">
          {value}
        </p>
        <p className="text-xs text-muted-foreground sm:text-sm">{hint}</p>
      </CardContent>
    </Card>
  );
}

function percent(value: number | null | undefined): string {
  return value == null ? "—" : formatPercent(value);
}

function RecentFailures({ failures }: { failures: Stats["recent_failures"] }) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>最近失败</CardTitle>
        <CardDescription>最近 5 个失败目标，可能已由备用通道送达。</CardDescription>
        <CardAction>
          <Link className="text-sm text-primary underline underline-offset-4" href="/logs">
            投递记录
          </Link>
        </CardAction>
      </CardHeader>
      <CardContent>
        {failures.length === 0 ? (
          <EmptyHint>没有失败记录</EmptyHint>
        ) : (
          <Table stackOnMobile containerClassName="max-sm:max-h-[60dvh] max-sm:overflow-y-auto">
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
              {failures.map((row) => (
                <TableRow key={row.id}>
                  <TableCell data-label="时间">{formatDateTime(row.created_at)}</TableCell>
                  <TableCell data-label="消息来源">{row.push_source || "未设置"}</TableCell>
                  <TableCell data-label="钩子类型">{hookTypeLabel(row.hook_type)}</TableCell>
                  <TableCell data-label="目标">{row.target ?? "—"}</TableCell>
                  <TableCell data-label="错误码">{row.error_code ?? "—"}</TableCell>
                  <TableCell className="text-destructive" data-label="错误信息">
                    {truncate(row.error_message, 48)}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
    </Card>
  );
}

function Operations({ operations }: { operations: NonNullable<Stats["operations"]> }) {
  const tasks = operations.legs_total ?? 0;
  const succeeded = operations.legs_succeeded ?? 0;
  const targets = operations.targets_total ?? 0;
  const unconfirmed = operations.targets_delivered_unconfirmed ?? 0;
  const delivered = (operations.targets_delivered ?? 0) + unconfirmed;

  return (
    <details className="group border-t pt-4">
      <summary className="flex cursor-pointer list-none items-center justify-between gap-3 py-2 font-heading text-lg font-medium">
        今日运维质量
        <ChevronDownIcon aria-hidden className="size-5 transition-transform group-open:rotate-180" />
      </summary>
      <p className="mb-4 text-sm text-muted-foreground">
        统计今日创建消息的各平台任务，排除无需执行的备用任务。主备通道的目标分别计数，未确认送达计入送达数。
      </p>
      <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4">
        <Metric
          hint={`成功 ${succeeded} / 共 ${tasks} 个任务`}
          label="平台任务成功率"
          value={percent(tasks ? operations.legs_success_rate ?? succeeded / tasks : null)}
        />
        <Metric
          hint={`送达 ${delivered} / 共 ${targets} 个目标`}
          label="目标送达率"
          value={percent(targets ? operations.targets_success_rate ?? delivered / targets : null)}
        />
        <Metric
          hint={`备用 ${operations.fallback_count ?? 0} 个，其中成功 ${operations.fallback_succeeded ?? 0} 个`}
          label="备用任务占比"
          value={percent(tasks ? operations.fallback_rate : null)}
        />
        <Metric
          hint={`占已送达目标的比例 ${percent(delivered ? operations.unconfirmed_rate : null)}`}
          label="未确认送达"
          value={String(unconfirmed)}
        />
      </div>
      <p className="mt-3 text-sm text-muted-foreground">
        备用任务占比按备用任务数除以全部任务数计算。告警按最近 15 分钟已结束且未取消的消息中使用备用通道的比例计算。
      </p>
    </details>
  );
}

export default function DashboardPage() {
  const me = useMe();
  const { data, error, loading } = useApi<Stats>("/api/stats");
  const trend = data?.trend ?? [];
  const bySource = data?.by_source ?? [];
  const business = data?.business;
  const delivered = business?.delivered ?? 0;
  const partial = business?.partial ?? 0;
  const failed = business?.failed ?? 0;
  const expired = business?.expired ?? 0;
  const completed = delivered + partial + failed + expired;
  const weekTotal = trend.reduce((sum, day) => sum + day.count, 0);

  return (
    <div>
      <PageHeader
        description={isAdminOrOwner(me.role) ? "全站消息投递情况" : "我的消息投递情况"}
        title="概览"
      />
      <ErrorAlert message={error} />

      {loading && !data ? <p className="text-sm text-muted-foreground">加载中…</p> : null}

      {data ? (
        <div className="flex flex-col gap-6">
          <section className="flex flex-col gap-3">
            <h2 className="font-heading text-lg font-medium">消息投递</h2>
            <div className="grid grid-cols-2 gap-3 sm:gap-4 xl:grid-cols-4">
              <Metric
                hint={`全部送达 ${delivered} 条`}
                label="今日消息"
                value={String(business?.today_total ?? 0)}
              />
              <Metric
                hint={`部分送达 ${partial} 条`}
                label="完全送达率"
                value={percent(completed ? business?.success_rate : null)}
              />
              <Metric hint={`另有 ${expired} 条过期`} label="投递失败" value={String(failed)} />
              <Metric
                hint="接收人私聊后补发"
                label="等待微信回复"
                value={String(business?.waiting_token ?? 0)}
              />
            </div>
            <p className="text-sm text-muted-foreground">
              完全送达率按今日创建、已结束且未取消的消息计算，包括全部送达、部分送达、失败和过期。
            </p>
          </section>

          <RecentFailures failures={data.recent_failures ?? []} />

          <div className="grid gap-4 lg:grid-cols-5">
            <PushTrendChart className="lg:col-span-3" data={trend} />
            <Card className="lg:col-span-2">
              <CardHeader>
                <CardTitle>今日投递来源</CardTitle>
                <CardDescription>按已尝试投递的目标数统计</CardDescription>
              </CardHeader>
              <CardContent>
                {bySource.length === 0 ? (
                  <EmptyHint>今日暂无投递</EmptyHint>
                ) : (
                  <ul className="flex flex-col gap-3">
                    {bySource.map((row) => (
                      <li className="flex items-center justify-between gap-2" key={row.source}>
                        <span className="text-sm wrap-anywhere">{row.source || "未设置"}</span>
                        <Badge variant="secondary">{row.count}</Badge>
                      </li>
                    ))}
                  </ul>
                )}
              </CardContent>
            </Card>
          </div>

          <p className="text-sm text-muted-foreground">
            近 7 日共尝试投递到 {weekTotal} 个目标，其中今天 {trend.at(-1)?.count ?? 0} 个。
            按目标完成时间统计，尚未完成时使用最近更新时间。
          </p>
          {data.operations ? <Operations operations={data.operations} /> : null}
        </div>
      ) : null}
    </div>
  );
}
