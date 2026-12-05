"use client";

import { useMemo, useState } from "react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Field, FieldLabel } from "@/components/ui/field";
import { Input } from "@/components/ui/input";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { PageHeader } from "@/components/ui";
import { ListPagination } from "@/components/pagination";
import { PageState } from "@/components/page-state";
import { SelectField, type SelectOption } from "@/components/select-field";
import { STATUS_LABELS, STATUS_VARIANTS, formatDateTime, truncate } from "@/lib/format";
import { useApi } from "@/lib/hooks";
import { isSuperAdmin, useMe } from "@/lib/me";
import {
  hookTypeLabel,
  type BuiltinHookType,
  type Channel,
  type LogPage,
  type PushLog,
} from "@/lib/types";

const PAGE_SIZE = 20;

const BUILTIN_HOOK_TYPES: BuiltinHookType[] = [
  "dingtalk",
  "wecom",
  "feishu",
  "github",
  "rustfs",
];

const STATUS_OPTIONS: SelectOption[] = [
  { value: "all", label: "全部状态" },
  { value: "success", label: "成功" },
  { value: "partial", label: "部分成功" },
  { value: "failed", label: "失败" },
];

export default function LogsPage() {
  const me = useMe();
  const superAdmin = isSuperAdmin(me.role);
  const [hookType, setHookType] = useState("all");
  const [status, setStatus] = useState("all");
  const [keyword, setKeyword] = useState("");
  const [appliedKeyword, setAppliedKeyword] = useState("");
  const [page, setPage] = useState(1);
  const [detail, setDetail] = useState<PushLog | null>(null);

  // 钩子类型是开放字符串（自定义插件为 custom-{slug}），筛选项要跟随当前用户的通道；
  // 内置四项固定在前，保证还没有任何通道时选项也稳定。
  const channels = useApi<Channel[]>("/api/channels");
  const hookTypeOptions: SelectOption[] = [
    { value: "all", label: "全部钩子类型" },
    ...[
      ...new Set([...BUILTIN_HOOK_TYPES, ...(channels.data ?? []).map((item) => item.hook_type)]),
    ].map((value) => ({ value, label: hookTypeLabel(value) })),
  ];

  const query = useMemo(() => {
    const params = new URLSearchParams({ page: String(page), page_size: String(PAGE_SIZE) });
    if (hookType !== "all") params.set("hook_type", hookType);
    if (status !== "all") params.set("status", status);
    if (appliedKeyword) params.set("keyword", appliedKeyword);
    return `/api/logs?${params.toString()}`;
  }, [page, hookType, status, appliedKeyword]);

  const { data, error, loading } = useApi<LogPage>(query);

  const currentPage = data?.page ?? page;

  function applyFilters() {
    setAppliedKeyword(keyword.trim());
    setPage(1);
  }

  return (
    <div className="flex flex-col lg:h-[calc(100dvh-4rem)]">
      <PageHeader title="推送日志" description="记录每一次 Webhook 转换与 QQ 推送的结果" />

      <Card className="mb-4 shrink-0" size="sm">
        <CardContent>
          <div className="flex flex-row flex-wrap items-end gap-4">
            <div className="w-44">
              <SelectField
                id="log-hook-type"
                label="钩子类型"
                options={hookTypeOptions}
                value={hookType}
                onChange={(value) => {
                  setHookType(value);
                  setPage(1);
                }}
              />
            </div>
            <div className="w-44">
              <SelectField
                id="log-status"
                label="状态"
                options={STATUS_OPTIONS}
                value={status}
                onChange={(value) => {
                  setStatus(value);
                  setPage(1);
                }}
              />
            </div>
            <div className="min-w-56 flex-1">
              <Field>
                <FieldLabel htmlFor="keyword">内容关键字</FieldLabel>
                <Input
                  id="keyword"
                  placeholder="按消息内容片段筛选"
                  value={keyword}
                  onChange={(event) => setKeyword(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") applyFilters();
                  }}
                />
              </Field>
            </div>
            <Button variant="secondary" onClick={applyFilters}>
              筛选
            </Button>
          </div>
        </CardContent>
      </Card>

      <Card className="min-h-[24rem] flex-1">
        <CardHeader className="shrink-0">
          <CardTitle>记录</CardTitle>
        </CardHeader>
        <CardContent className="flex min-h-0 flex-1 flex-col">
          <div className="min-h-0 flex-1 overflow-auto max-lg:max-h-[60dvh]">
            <PageState
              empty={Boolean(data && data.items.length === 0)}
              emptyText="没有符合条件的日志"
              error={error}
              loading={loading}
            >
              {data && data.items.length > 0 ? (
                <Table containerClassName="overflow-visible">
                <TableHeader className="sticky top-0 z-10 bg-card">
                  <TableRow>
                    <TableHead>时间</TableHead>
                    {superAdmin ? <TableHead>所属用户</TableHead> : null}
                    <TableHead>钩子类型</TableHead>
                    <TableHead>推送来源</TableHead>
                    <TableHead>状态</TableHead>
                    <TableHead>目标</TableHead>
                    <TableHead>内容</TableHead>
                    <TableHead>耗时</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {data.items.map((row) => (
                    <TableRow key={row.id}>
                      <TableCell>{formatDateTime(row.created_at)}</TableCell>
                      {superAdmin ? (
                        <TableCell>
                          <span className="text-sm">{row.owner_email ?? "—"}</span>
                        </TableCell>
                      ) : null}
                      <TableCell>
                        {hookTypeLabel(row.hook_type)}
                      </TableCell>
                      <TableCell>
                        <span className="text-sm">{row.push_source || "—"}</span>
                      </TableCell>
                      <TableCell>
                        <Badge variant={STATUS_VARIANTS[row.status] ?? "outline"}>
                          {STATUS_LABELS[row.status] ?? row.status}
                        </Badge>
                      </TableCell>
                      <TableCell>{row.target ?? "—"}</TableCell>
                      <TableCell>
                        <Button
                          className="block h-auto max-w-80 justify-start truncate p-0 text-left"
                          size="xs"
                          type="button"
                          variant="link"
                          onClick={() => setDetail(row)}
                        >
                          {truncate(row.content_preview, 50)}
                        </Button>
                      </TableCell>
                      <TableCell>
                        {row.duration_ms != null ? `${row.duration_ms.toFixed(1)} ms` : "—"}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
              ) : null}
            </PageState>
          </div>

          <ListPagination
            page={currentPage}
            pageSize={data?.page_size ?? PAGE_SIZE}
            total={data?.total ?? 0}
            onPageChange={setPage}
          />
        </CardContent>
      </Card>

      <Dialog open={detail !== null} onOpenChange={(open) => !open && setDetail(null)}>
        <DialogContent className="grid-cols-[minmax(0,1fr)] sm:max-w-lg">
          <DialogHeader>
            <DialogTitle>推送详情 #{detail?.id}</DialogTitle>
          </DialogHeader>
          {detail ? (
            <>
              <dl className="grid grid-cols-[7rem_minmax(0,1fr)] gap-y-3 text-sm">
                <dt className="text-muted-foreground">时间</dt>
                <dd>{formatDateTime(detail.created_at)}</dd>
                <dt className="text-muted-foreground">钩子类型</dt>
                <dd>{hookTypeLabel(detail.hook_type)}</dd>
                <dt className="text-muted-foreground">推送来源</dt>
                <dd>{detail.push_source || "—"}</dd>
                <dt className="text-muted-foreground">来源类型</dt>
                <dd>{detail.source_msgtype ?? "—"}</dd>
                <dt className="text-muted-foreground">状态</dt>
                <dd>{STATUS_LABELS[detail.status] ?? detail.status}</dd>
                <dt className="text-muted-foreground">接收目标</dt>
                <dd className="break-all">{detail.target ?? "—"}</dd>
                <dt className="text-muted-foreground">QQ msg_type</dt>
                <dd>{detail.qq_msg_type ?? "—"}</dd>
                <dt className="text-muted-foreground">内容长度</dt>
                <dd>{detail.content_len ?? "—"}</dd>
                <dt className="text-muted-foreground">耗时</dt>
                <dd>{detail.duration_ms != null ? `${detail.duration_ms.toFixed(1)} ms` : "—"}</dd>
                <dt className="text-muted-foreground">错误码</dt>
                <dd>{detail.error_code ?? "—"}</dd>
                <dt className="text-muted-foreground">错误信息</dt>
                <dd className="break-all">{detail.error_message ?? "—"}</dd>
                <dt className="text-muted-foreground">请求 ID</dt>
                <dd className="break-all text-sm">{detail.request_id ?? "—"}</dd>
              </dl>
              <Field className="min-w-0 gap-2">
                <FieldLabel>内容预览</FieldLabel>
                <div className="max-h-64 overflow-y-auto rounded-2xl border bg-muted/20 p-3 text-sm whitespace-pre-wrap wrap-anywhere">
                  {detail.content_preview ?? "—"}
                </div>
              </Field>
            </>
          ) : null}
        </DialogContent>
      </Dialog>
    </div>
  );
}
