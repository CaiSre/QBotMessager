"use client";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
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
import { EmptyHint } from "@/components/ui";
import { bindingAccountName, bindingMask } from "@/lib/delivery";
import { CHANNEL_SIDE_LABELS, type DeliveryAccount, type Recipient } from "@/lib/types";
import { OwnerCell } from "./owner-cell";

function tokenStateLabel(binding: {
  provider: string;
  token_state?: string | null;
  status?: string | null;
}): string | null {
  if (binding.provider !== "wechat") return null;
  const state = (binding.token_state ?? binding.status ?? "").toLowerCase();
  if (state.includes("stale") || state.includes("expired")) return "上下文失效";
  if (state.includes("missing") || state.includes("pending")) return "待激活";
  if (state.includes("near")) return "临近失效";
  return null;
}

export function RecipientsCard({
  recipients,
  accounts,
  loading,
  superAdmin,
  onCreate,
  onEdit,
  onBind,
  onToggle,
  onDelete,
}: {
  recipients: Recipient[];
  accounts: DeliveryAccount[];
  loading: boolean;
  superAdmin: boolean;
  onCreate: () => void;
  onEdit: (recipient: Recipient) => void;
  onBind: (recipient: Recipient) => void;
  onToggle: (recipient: Recipient) => void;
  onDelete: (recipient: Recipient) => void;
}) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>逻辑接收人</CardTitle>
        <CardDescription>
          主备与并行共用目标要求同一接收人同时具备 QQ 与微信绑定；绑定按投递账号隔离。
        </CardDescription>
        <CardAction>
          <Button size="sm" onClick={onCreate}>
            新增接收人
          </Button>
        </CardAction>
      </CardHeader>
      <CardContent>
        {loading && recipients.length === 0 ? (
          <EmptyHint>加载中…</EmptyHint>
        ) : recipients.length === 0 ? (
          <EmptyHint>还没有逻辑接收人</EmptyHint>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>名称</TableHead>
                <TableHead>平台绑定</TableHead>
                <TableHead>状态</TableHead>
                {superAdmin ? <TableHead>所属用户</TableHead> : null}
                <TableHead>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {recipients.map((recipient) => {
                const bindings = Array.isArray(recipient.bindings) ? recipient.bindings : [];
                return (
                  <TableRow key={recipient.id}>
                    <TableCell>{recipient.name}</TableCell>
                    <TableCell>
                      {bindings.length === 0 ? (
                        <span className="text-sm text-muted-foreground">尚未绑定</span>
                      ) : (
                        <div className="flex max-w-[28rem] flex-col gap-1.5">
                          {bindings.map((binding) => {
                            const tokenState = tokenStateLabel(binding);
                            return (
                              <div
                                className="flex flex-wrap items-center gap-1.5 text-sm"
                                key={`${binding.provider}-${binding.delivery_account_id}`}
                              >
                                <Badge variant="outline">
                                  {CHANNEL_SIDE_LABELS[binding.provider]}
                                </Badge>
                                <span>{bindingAccountName(binding, accounts)}</span>
                                <code className="text-muted-foreground">
                                  {bindingMask(binding)}
                                </code>
                                {tokenState ? (
                                  <Badge className="bg-amber-500/15 text-amber-800 dark:bg-amber-400/15 dark:text-amber-300">
                                    {tokenState}
                                  </Badge>
                                ) : null}
                              </div>
                            );
                          })}
                        </div>
                      )}
                    </TableCell>
                    <TableCell>
                      {recipient.enabled ? (
                        <Badge className="bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400">
                          启用
                        </Badge>
                      ) : (
                        <Badge variant="outline">停用</Badge>
                      )}
                    </TableCell>
                    {superAdmin ? (
                      <TableCell>
                        <OwnerCell name={recipient.owner_name} email={recipient.owner_email} />
                      </TableCell>
                    ) : null}
                    <TableCell>
                      <div className="flex flex-wrap gap-1">
                        <Button size="sm" variant="ghost" onClick={() => onEdit(recipient)}>
                          编辑
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => onBind(recipient)}>
                          绑定/解绑
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => onToggle(recipient)}>
                          {recipient.enabled ? "停用" : "启用"}
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => onDelete(recipient)}>
                          删除
                        </Button>
                      </div>
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        )}
      </CardContent>
    </Card>
  );
}
