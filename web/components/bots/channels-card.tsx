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
import { CopyButton, EmptyHint } from "@/components/ui";
import {
  CHANNEL_MODE_LABELS,
  CHANNEL_SIDE_LABELS,
  CHANNEL_TARGET_PROVIDER_LABELS,
  HOOK_TYPE_LABELS,
  type Channel,
  type DeliveryAccount,
  type PluginInfo,
  type Recipient,
} from "@/lib/types";
import { OwnerCell } from "./owner-cell";

function targetSummary(
  channel: Channel,
  recipients: Recipient[],
): string {
  const targets = channel.targets ?? [];
  if (targets.length === 0) return "未配置";
  return targets
    .map((target) => {
      if (target.target_kind === "qq_group") return "QQ 群";
      const recipient =
        target.recipient_id != null
          ? recipients.find((item) => item.id === target.recipient_id)
          : undefined;
      const name = target.recipient_name ?? recipient?.name ?? "接收人";
      return `${CHANNEL_TARGET_PROVIDER_LABELS[target.provider]} · ${name}`;
    })
    .join("；");
}

export function ChannelsCard({
  channels,
  loading,
  accounts,
  recipients,
  plugins,
  superAdmin,
  canCreate,
  onCreate,
  onEdit,
  onRotate,
  onToggle,
  onDelete,
}: {
  channels: Channel[];
  loading: boolean;
  accounts: DeliveryAccount[];
  recipients: Recipient[];
  plugins: PluginInfo[];
  superAdmin: boolean;
  canCreate: boolean;
  onCreate: () => void;
  onEdit: (channel: Channel) => void;
  onRotate: (channel: Channel) => void;
  onToggle: (channel: Channel) => void;
  onDelete: (channel: Channel) => void;
}) {
  function hookLabel(id: string): string {
    return (
      plugins.find((plugin) => plugin.id === id)?.name ??
      (HOOK_TYPE_LABELS as Record<string, string>)[id] ??
      id
    );
  }

  function destinationSummary(channel: Channel): string {
    const destinations = channel.destinations ?? [];
    if (destinations.length === 0) return "未配置";
    return destinations
      .map((destination) => {
        const account = accounts.find(
          (item) => item.id === destination.delivery_account_id,
        );
        return `${destination.provider === "qq" ? "QQ" : "微信"} · ${
          account?.name ?? destination.delivery_account_name ?? `#${destination.delivery_account_id}`
        }`;
      })
      .join(" / ");
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Webhook 通道</CardTitle>
        <CardDescription>
          接入地址由插件决定；投递模式、账号与目标由通道快照固定。令牌只在创建或轮换时展示一次。
        </CardDescription>
        <CardAction>
          <Button disabled={!canCreate} size="sm" onClick={onCreate}>
            新增通道
          </Button>
        </CardAction>
      </CardHeader>
      <CardContent>
        {loading && channels.length === 0 ? (
          <EmptyHint>加载中…</EmptyHint>
        ) : channels.length === 0 ? (
          <EmptyHint>
            {canCreate
              ? "还没有接入通道"
              : "创建通道前请先准备可用投递账号、接收人和已启用插件"}
          </EmptyHint>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>钩子类型</TableHead>
                <TableHead>推送来源</TableHead>
                <TableHead>模式</TableHead>
                <TableHead>投递账号</TableHead>
                <TableHead>目标</TableHead>
                <TableHead>认证</TableHead>
                <TableHead>Webhook 地址</TableHead>
                <TableHead>状态</TableHead>
                {superAdmin ? <TableHead>所属用户</TableHead> : null}
                <TableHead>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {channels.map((channel) => {
                const mode = channel.mode ?? "single";
                const migrationRequired =
                  channel.migration_required === true || mode === "parallel";
                const modeLabel =
                  mode === "parallel" ? "历史并行" : CHANNEL_MODE_LABELS[mode];
                const includesWechat = (channel.destinations ?? []).some(
                  (destination) => destination.provider === "wechat_ilink",
                );
                return (
                  <TableRow key={channel.id}>
                    <TableCell>
                      <div className="flex flex-wrap items-center gap-1">
                        <span>{hookLabel(channel.hook_type)}</span>
                        {!channel.plugin_available ? (
                          <Badge
                            title="当前服务未注册该插件，通道无法接收新请求"
                            variant="destructive"
                          >
                            插件不可用
                          </Badge>
                        ) : null}
                        {includesWechat ? <Badge variant="outline">实验性</Badge> : null}
                      </div>
                    </TableCell>
                    <TableCell>
                      <span className="text-sm">{channel.push_source || "—"}</span>
                    </TableCell>
                    <TableCell>
                      <div className="flex flex-col gap-1">
                        {migrationRequired ? (
                          <Badge variant="destructive">旧并行模式，需迁移</Badge>
                        ) : (
                          <Badge variant="secondary">{modeLabel}</Badge>
                        )}
                        {mode === "failover" && channel.primary_provider ? (
                          <span className="text-sm text-muted-foreground">
                            主：{CHANNEL_SIDE_LABELS[channel.primary_provider]}
                          </span>
                        ) : null}
                      </div>
                    </TableCell>
                    <TableCell>
                      <span
                        className="block max-w-52 truncate text-sm"
                        title={destinationSummary(channel)}
                      >
                        {destinationSummary(channel)}
                      </span>
                    </TableCell>
                    <TableCell>
                      <span
                        className="block max-w-64 truncate text-sm"
                        title={targetSummary(channel, recipients)}
                      >
                        {targetSummary(channel, recipients)}
                      </span>
                    </TableCell>
                    <TableCell>
                      <Badge
                        variant={
                          channel.auth_mode === "signature" && !channel.has_secret
                            ? "destructive"
                            : channel.auth_mode === "signature"
                              ? "outline"
                              : "secondary"
                        }
                      >
                        {channel.auth_mode === "signature"
                          ? channel.has_secret
                            ? "签名"
                            : "签名（缺密钥）"
                          : "Token"}
                      </Badge>
                    </TableCell>
                    <TableCell>
                      <div className="flex items-center gap-1">
                        <span
                          className="min-w-0 max-w-52 truncate text-sm"
                          title={channel.webhook_url}
                        >
                          {channel.webhook_url}
                        </span>
                        {channel.webhook_url.includes("{token}") ? null : (
                          <CopyButton value={channel.webhook_url} />
                        )}
                      </div>
                    </TableCell>
                    <TableCell>
                      {migrationRequired ? (
                        <Badge variant="destructive">已停止投递</Badge>
                      ) : channel.enabled ? (
                        <Badge className="bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400">
                          启用
                        </Badge>
                      ) : (
                        <Badge variant="outline">停用</Badge>
                      )}
                    </TableCell>
                    {superAdmin ? (
                      <TableCell>
                        <OwnerCell name={channel.owner_name} email={channel.owner_email} />
                      </TableCell>
                    ) : null}
                    <TableCell>
                      <div className="flex flex-wrap gap-1">
                        <Button size="sm" variant="ghost" onClick={() => onEdit(channel)}>
                          配置
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => onRotate(channel)}>
                          轮换
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => onToggle(channel)}>
                          {channel.enabled ? "停用" : "启用"}
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => onDelete(channel)}>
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
