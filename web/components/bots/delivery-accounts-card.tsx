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
  wechatContextsByAccount,
  wechatPollerLabel,
} from "@/lib/delivery";
import { formatDateTime } from "@/lib/format";
import {
  DELIVERY_ACCOUNT_STATE_LABELS,
  DELIVERY_PROVIDER_LABELS,
  type DeliveryAccount,
  type DeliveryAccountState,
  type Recipient,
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
  if (account.provider === "wechat_ilink" && state === "active") {
    return <Badge variant="outline">已登录</Badge>;
  }
  return (
    <Badge className={STATE_CLASSES[state]} variant={state === "disabled" ? "outline" : "secondary"}>
      {DELIVERY_ACCOUNT_STATE_LABELS[state]}
    </Badge>
  );
}

export function DeliveryAccountsCard({
  accounts,
  recipients,
  checkingContexts,
  refreshing,
  onRefresh,
  loading,
  adminOrOwner,
  onCreateQQ,
  onCreateWechat,
  onEdit,
  onToggle,
  onDelete,
  onWechatLogin,
  onWechatGuide,
}: {
  accounts: DeliveryAccount[];
  recipients: Recipient[] | null;
  checkingContexts: boolean;
  refreshing: boolean;
  onRefresh: () => void;
  loading: boolean;
  adminOrOwner: boolean;
  onCreateQQ: () => void;
  onCreateWechat: () => void;
  onEdit: (account: DeliveryAccount) => void;
  onToggle: (account: DeliveryAccount) => void;
  onDelete: (account: DeliveryAccount) => void;
  onWechatLogin: (account: DeliveryAccount) => void;
  onWechatGuide: (account: DeliveryAccount) => void;
}) {
  const contexts = recipients && wechatContextsByAccount(recipients);
  return (
    <Card>
      <CardHeader className="max-sm:flex max-sm:flex-col max-sm:items-stretch">
        <CardTitle>投递账号</CardTitle>
        <CardDescription>
          微信上下文按已启用的接收人统计，展开提示可查看受影响的接收人。
        </CardDescription>
        <CardAction className="max-sm:self-stretch">
          <div className="flex flex-wrap gap-2 sm:justify-end">
            <Button size="sm" variant="outline" disabled={refreshing} onClick={onRefresh}>
              {refreshing ? "刷新中…" : "刷新状态"}
            </Button>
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
          <Table stackOnMobile>
            <TableHeader>
              <TableRow>
                <TableHead>名称</TableHead>
                <TableHead>类型</TableHead>
                <TableHead>账号标识</TableHead>
                <TableHead>状态</TableHead>
                <TableHead>健康</TableHead>
                {adminOrOwner ? <TableHead>所属用户</TableHead> : null}
                <TableHead>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {accounts.map((account) => {
                const wechat = account.provider === "wechat_ilink";
                const state = deliveryAccountState(account);
                const context = contexts?.get(account.id);
                return (
                  <TableRow key={account.id}>
                    <TableCell data-label="名称">{account.name}</TableCell>
                    <TableCell data-label="类型">
                      <div className="flex items-center gap-1">
                        <Badge variant="outline">
                          {DELIVERY_PROVIDER_LABELS[account.provider]}
                        </Badge>
                      </div>
                    </TableCell>
                    <TableCell data-label="账号标识">
                      <div className="flex flex-col gap-1 sm:max-w-56">
                        <span className="font-mono text-sm sm:truncate" title={deliveryAccountIdentifier(account)}>
                          {deliveryAccountIdentifier(account)}
                        </span>
                        {wechat && account.ilink_user_id_masked ? (
                          <span className="text-sm text-muted-foreground sm:truncate">
                            扫码人 {account.ilink_user_id_masked}
                          </span>
                        ) : null}
                        {!wechat && account.qq_app_secret_masked ? (
                          <span className="text-sm text-muted-foreground sm:truncate">
                            Secret {account.qq_app_secret_masked}
                          </span>
                        ) : null}
                      </div>
                    </TableCell>
                    <TableCell data-label="状态">
                      <AccountStateBadge account={account} />
                    </TableCell>
                    <TableCell data-label="健康">
                      {wechat && state === "active" ? (
                        <div className="flex flex-col gap-1 text-sm whitespace-normal sm:max-w-56">
                          {!contexts ? (
                            <span>{checkingContexts ? "正在检查上下文…" : "上下文状态获取失败"}</span>
                          ) : !context ? (
                            <span>暂无启用的接收人</span>
                          ) : context.warnings.size ? (
                            Array.from(context.warnings, ([label, names]) => (
                              <details key={label}>
                                <summary className="cursor-pointer font-medium text-amber-800 dark:text-amber-300">
                                  {label}（{names.length}/{context.total} 人）
                                </summary>
                                <p className="wrap-anywhere">{names.join("、")}</p>
                                <p className="text-muted-foreground">
                                  请接收人私聊机器人，再点“刷新状态”。
                                </p>
                              </details>
                            ))
                          ) : (
                            <span>上下文正常（{context.total} 人）</span>
                          )}
                          <span className={account.poller_status === "running" ? "text-muted-foreground" : "font-medium"}>
                            {wechatPollerLabel(account.poller_status)}
                          </span>
                          {account.last_success_poll_at ? (
                            <span className="text-muted-foreground">
                              最近轮询成功：{formatDateTime(account.last_success_poll_at)}
                            </span>
                          ) : null}
                        </div>
                      ) : (
                        <span className="text-sm text-muted-foreground">—</span>
                      )}
                    </TableCell>
                    {adminOrOwner ? (
                      <TableCell data-label="所属用户">
                        <OwnerCell name={account.owner_name} email={account.owner_email} />
                      </TableCell>
                    ) : null}
                    <TableCell data-label="操作">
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
                              使用指引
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
