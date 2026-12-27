"use client";

import { useMemo, useState } from "react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardAction,
  CardContent,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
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
import { DeliveryStatusBadge } from "@/components/delivery-status-badge";
import { DeliveryDetailDialog } from "@/components/logs/delivery-detail-dialog";
import { ErrorAlert, PageHeader } from "@/components/ui";
import { ListPagination } from "@/components/pagination";
import { PageState } from "@/components/page-state";
import { SelectField, type SelectOption } from "@/components/select-field";
import {
  DELIVERY_STATUS_LABELS,
  formatDateTime,
  formatDeliveryProgress,
  truncate,
} from "@/lib/format";
import { useApi, useChannels } from "@/lib/hooks";
import { isAdminOrOwner, useMe } from "@/lib/me";
import { invalidateDeliveryRecordCache } from "@/lib/swr";
import {
  CHANNEL_MODE_LABELS,
  hookTypeLabel,
  type BuiltinHookType,
  type DeliveryPage,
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
  ...Object.entries(DELIVERY_STATUS_LABELS).map(([value, label]) => ({ value, label })),
];

export default function DeliveryLogsPage() {
  const me = useMe();
  const adminOrOwner = isAdminOrOwner(me.role);
  const channels = useChannels();
  const [hookType, setHookType] = useState("all");
  const [status, setStatus] = useState("all");
  const [keyword, setKeyword] = useState("");
  const [appliedKeyword, setAppliedKeyword] = useState("");
  const [page, setPage] = useState(1);
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);

  const hookTypeOptions: SelectOption[] = [
    { value: "all", label: "全部钩子类型" },
    ...[
      ...new Set([
        ...BUILTIN_HOOK_TYPES,
        ...(channels.data ?? []).map((channel) => channel.hook_type),
      ]),
    ].map((value) => ({ value, label: hookTypeLabel(value) })),
  ];

  const query = useMemo(() => {
    const params = new URLSearchParams({
      page: String(page),
      page_size: String(PAGE_SIZE),
    });
    if (hookType !== "all") params.set("hook_type", hookType);
    if (status !== "all") params.set("status", status);
    if (appliedKeyword) params.set("keyword", appliedKeyword);
    return `/api/deliveries?${params.toString()}`;
  }, [page, hookType, status, appliedKeyword]);

  const deliveries = useApi<DeliveryPage>(query);
  const data = deliveries.data;

  function applyFilters() {
    setAppliedKeyword(keyword.trim());
    setPage(1);
  }

  return (
    <div className="flex flex-col lg:h-[calc(100dvh-4rem)]">
      <PageHeader
        description="查看消息状态，打开详情追踪各平台和接收目标的投递结果。"
        title="投递记录"
      />
      <ErrorAlert message={error} />

      <Card className="mb-4 shrink-0" size="sm">
        <CardContent>
          <div className="grid grid-cols-2 items-end gap-3 sm:flex sm:flex-wrap sm:gap-4">
            <div className="min-w-0 sm:w-44">
              <SelectField
                id="delivery-hook-type"
                label="钩子类型"
                options={hookTypeOptions}
                value={hookType}
                onChange={(value) => {
                  setHookType(value);
                  setPage(1);
                }}
              />
            </div>
            <div className="min-w-0 sm:w-48">
              <SelectField
                id="delivery-status"
                label="状态"
                options={STATUS_OPTIONS}
                value={status}
                onChange={(value) => {
                  setStatus(value);
                  setPage(1);
                }}
              />
            </div>
            <div className="col-span-2 min-w-0 flex-1 sm:min-w-56">
              <Field>
                <FieldLabel htmlFor="delivery-keyword">内容 / 请求 ID 关键字</FieldLabel>
                <Input
                  id="delivery-keyword"
                  placeholder="输入消息片段或请求 ID"
                  value={keyword}
                  onChange={(event) => setKeyword(event.target.value)}
                  onKeyDown={(event) => {
                    if (event.key === "Enter") applyFilters();
                  }}
                />
              </Field>
            </div>
            <Button className="col-span-2" variant="secondary" onClick={applyFilters}>
              筛选
            </Button>
          </div>
        </CardContent>
      </Card>

      <Card className="min-h-[24rem] flex-1">
        <CardHeader className="shrink-0">
          <CardTitle>消息列表</CardTitle>
          <CardAction>
            <Button
              disabled={deliveries.validating}
              size="sm"
              variant="outline"
              onClick={() => void deliveries.reload()}
            >
              {deliveries.validating ? "刷新中…" : "刷新"}
            </Button>
          </CardAction>
        </CardHeader>
        <CardContent className="flex min-h-0 flex-1 flex-col">
          <div className="min-h-0 flex-1 overflow-auto max-lg:max-h-[60dvh]" key={query}>
            <PageState
              empty={Boolean(data && data.items.length === 0)}
              emptyText="没有符合条件的投递记录"
              error={deliveries.error}
              loading={deliveries.loading}
            >
              {data && data.items.length > 0 ? (
                <Table stackOnMobile containerClassName="overflow-visible">
                  <TableHeader className="sticky top-0 z-10 bg-card">
                    <TableRow>
                      <TableHead>状态</TableHead>
                      <TableHead>消息详情</TableHead>
                      <TableHead>目标</TableHead>
                      <TableHead>时间</TableHead>
                      {adminOrOwner ? <TableHead>所属用户</TableHead> : null}
                      <TableHead>钩子类型</TableHead>
                      <TableHead>推送来源</TableHead>
                      <TableHead>模式</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {data.items.map((row) => (
                      <TableRow key={row.id}>
                        <TableCell data-label="状态">
                          <div className="flex flex-wrap items-center gap-1">
                            <DeliveryStatusBadge
                              label={DELIVERY_STATUS_LABELS[row.status] ?? row.status}
                              status={row.status}
                            />
                            {row.retry_of_delivery_id ? (
                              <Badge variant="outline">重试</Badge>
                            ) : null}
                          </div>
                        </TableCell>
                        <TableCell data-label="消息详情">
                          <Button
                            className="block h-auto max-w-full justify-start truncate p-0 text-left underline sm:max-w-64"
                            size="xs"
                            type="button"
                            variant="link"
                            onClick={() => {
                              setError(null);
                              setSelectedId(row.id);
                            }}
                          >
                            <span className="sr-only">查看投递详情 #{row.id} </span>
                            {row.content_preview ? truncate(row.content_preview, 50) : "查看详情"}
                          </Button>
                        </TableCell>
                        <TableCell data-label="目标">{formatDeliveryProgress(row)}</TableCell>
                        <TableCell data-label="时间">{formatDateTime(row.created_at)}</TableCell>
                        {adminOrOwner ? (
                          <TableCell data-label="所属用户">
                            <span className="text-sm">{row.owner_email ?? "—"}</span>
                          </TableCell>
                        ) : null}
                        <TableCell data-label="钩子类型">{hookTypeLabel(row.hook_type)}</TableCell>
                        <TableCell data-label="推送来源">
                          <span className="text-sm">{row.push_source || "—"}</span>
                        </TableCell>
                        <TableCell data-label="模式">
                          <span className="text-sm">
                            {row.mode
                              ? row.mode === "parallel"
                                ? "历史并行"
                                : CHANNEL_MODE_LABELS[row.mode]
                              : "—"}
                          </span>
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              ) : null}
            </PageState>
          </div>

          <ListPagination
            disabled={deliveries.loading}
            page={page}
            pageSize={data?.page_size ?? PAGE_SIZE}
            total={data?.total ?? 0}
            onPageChange={setPage}
          />
        </CardContent>
      </Card>

      <DeliveryDetailDialog
        deliveryId={selectedId}
        error={error}
        onError={setError}
        onOpenChange={(open) => {
          if (!open) setSelectedId(null);
        }}
        onRetried={async () => {
          await invalidateDeliveryRecordCache();
        }}
      />
    </div>
  );
}
