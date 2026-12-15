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
import {
  deliveryAccountIdentifier,
  deliveryAccountState,
} from "@/lib/delivery";
import { formatDateTime } from "@/lib/format";
import {
  DELIVERY_ACCOUNT_STATE_LABELS,
  DELIVERY_PROVIDER_LABELS,
  type DeliveryAccount,
  type DeliveryAccountState,
} from "@/lib/types";
import { OwnerCell } from "./owner-cell";

const STATE_CLASSES: Record<DeliveryAccountState, string> = {
  active:
    "bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400",
  disabled: "border-border text-muted-foreground",
  pending_login:
    "bg-sky-500/10 text-sky-700 dark:bg-sky-400/15 dark:text-sky-300",
  login_expired:
    "bg-destructive/10 text-destructive dark:bg-destructive/20 dark:text-destructive",
  error: "bg-amber-500/15 text-amber-800 dark:bg-amber-400/15 dark:text-amber-300",
};

function AccountStateBadge({ account }: { account: DeliveryAccount }) {
  const state = deliveryAccountState(account);
  return (
    <Badge className={STATE_CLASSES[state]} variant={state === "disabled" ? "outline" : "secondary"}>
      {DELIVERY_ACCOUNT_STATE_LABELS[state]}
    </Badge>
  );
}

export function DeliveryAccountsCard({
  accounts,
  loading,
  superAdmin,
  onCreateQQ,
  onCreateWechat,
  onEdit,
  onToggle,
  onDelete,
  onWechatLogin,
  onWechatGuide,
}: {
  accounts: DeliveryAccount[];
  loading: boolean;
  superAdmin: boolean;
  onCreateQQ: () => void;
  onCreateWechat: () => void;
  onEdit: (account: DeliveryAccount) => void;
  onToggle: (account: DeliveryAccount) => void;
  onDelete: (account: DeliveryAccount) => void;
  onWechatLogin: (account: DeliveryAccount) => void;
  onWechatGuide: (account: DeliveryAccount) => void;
}) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>投递账号</CardTitle>
        <CardDescription>
          统一维护 QQ 与微信 iLink 凭据。微信登录状态、最近轮询时间会在这里展示。
        </CardDescription>
        <CardAction>
          <div className="flex flex-wrap justify-end gap-2">
            <Button size="sm" variant="outline" onClick={onCreateQQ}>
              新增 QQ 账号
            </Button>
            <Button size="sm" onClick={onCreateWechat}>
              新增微信账号
            </Button>
          </div>
        </CardAction>
      </CardHeader>
      <CardContent>
        {loading && accounts.length === 0 ? (
          <EmptyHint>加载中…</EmptyHint>
        ) : accounts.length === 0 ? (
          <EmptyHint>还没有投递账号，请先创建 QQ 或微信账号</EmptyHint>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>名称</TableHead>
                <TableHead>类型</TableHead>
                <TableHead>账号标识</TableHead>
                <TableHead>状态</TableHead>
                <TableHead>健康</TableHead>
                {superAdmin ? <TableHead>所属用户</TableHead> : null}
                <TableHead>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {accounts.map((account) => {
                const wechat = account.provider === "wechat_ilink";
                const state = deliveryAccountState(account);
                return (
                  <TableRow key={account.id}>
                    <TableCell>{account.name}</TableCell>
                    <TableCell>
                      <div className="flex items-center gap-1">
                        <Badge variant={wechat ? "secondary" : "outline"}>
                          {DELIVERY_PROVIDER_LABELS[account.provider]}
                        </Badge>
                        {wechat ? <Badge variant="outline">实验性</Badge> : null}
                      </div>
                    </TableCell>
                    <TableCell>
                      <div className="flex max-w-56 flex-col gap-1">
                        <span className="truncate font-mono text-sm" title={deliveryAccountIdentifier(account)}>
                          {deliveryAccountIdentifier(account)}
                        </span>
                        {wechat && account.ilink_user_id_masked ? (
                          <span className="truncate text-sm text-muted-foreground">
                            扫码人 {account.ilink_user_id_masked}
                          </span>
                        ) : null}
                        {!wechat && account.qq_app_secret_masked ? (
                          <span className="truncate text-sm text-muted-foreground">
                            Secret {account.qq_app_secret_masked}
                          </span>
                        ) : null}
                      </div>
                    </TableCell>
                    <TableCell>
                      <AccountStateBadge account={account} />
                    </TableCell>
                    <TableCell>
                      {wechat ? (
                        <div className="flex max-w-48 flex-col gap-1 text-sm">
                          <span>{account.poller_status || "—"}</span>
                          <span className="text-muted-foreground">
                            最近成功：{formatDateTime(account.last_success_poll_at ?? account.last_poll_at)}
                          </span>
                        </div>
                      ) : (
                        <span className="text-sm text-muted-foreground">—</span>
                      )}
                    </TableCell>
                    {superAdmin ? (
                      <TableCell>
                        <OwnerCell name={account.owner_name} email={account.owner_email} />
                      </TableCell>
                    ) : null}
                    <TableCell>
                      <div className="flex flex-wrap gap-1">
                        <Button size="sm" variant="ghost" onClick={() => onEdit(account)}>
                          编辑
                        </Button>
                        {wechat ? (
                          <>
                            <Button
                              disabled={!account.enabled}
                              size="sm"
                              variant="ghost"
                              onClick={() => onWechatLogin(account)}
                            >
                              {state === "login_expired" || state === "pending_login"
                                ? "扫码登录"
                                : "重新登录"}
                            </Button>
                            <Button
                              size="sm"
                              variant="ghost"
                              onClick={() => onWechatGuide(account)}
                            >
                              测试与指引
                            </Button>
                          </>
                        ) : null}
                        <Button size="sm" variant="ghost" onClick={() => onToggle(account)}>
                          {account.enabled ? "停用" : "启用"}
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => onDelete(account)}>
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
