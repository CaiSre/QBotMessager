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
import { HOOK_TYPE_LABELS, type BotProfile, type Channel, type PluginInfo } from "@/lib/types";
import { OwnerCell } from "./owner-cell";

export function ChannelsCard({
  channels,
  loading,
  bots,
  plugins,
  superAdmin,
  canCreate,
  onCreate,
  onRotate,
  onToggle,
  onDelete,
}: {
  channels: Channel[];
  loading: boolean;
  bots: BotProfile[];
  plugins: PluginInfo[];
  superAdmin: boolean;
  canCreate: boolean;
  onCreate: () => void;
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

  function botName(id: number): string {
    return bots.find((item) => item.id === id)?.name ?? `#${id}`;
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>Webhook 通道</CardTitle>
        <CardDescription>
          接入地址由插件决定：例如钉钉 /webhook/dingtalk、企业微信 /webhook/wecom、飞书
          /webhook/feishu；GitHub 使用 /webhook/github/{"{token}"}，token 已包含在 Payload URL
          中，并需在 GitHub 侧配置 Secret；RustFS 使用 /webhook/rustfs，Token 通过
          Authorization 头传递。令牌只在创建/轮换时展示一次，请及时保存。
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
          <EmptyHint>还没有接入通道</EmptyHint>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>钩子类型</TableHead>
                <TableHead>推送来源</TableHead>
                <TableHead>机器人</TableHead>
                <TableHead>认证</TableHead>
                <TableHead>Webhook 地址</TableHead>
                <TableHead>状态</TableHead>
                {superAdmin ? <TableHead>所属用户</TableHead> : null}
                <TableHead>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {channels.map((channel) => (
                <TableRow key={channel.id}>
                  <TableCell>
                    <div className="flex items-center gap-1">
                      <span>{hookLabel(channel.hook_type)}</span>
                      {!channel.plugin_available ? (
                        <Badge
                          variant="destructive"
                          title="当前服务未注册该插件，通道无法接收新请求"
                        >
                          插件不可用
                        </Badge>
                      ) : null}
                    </div>
                  </TableCell>
                  <TableCell>
                    <span className="text-sm">{channel.push_source || "—"}</span>
                  </TableCell>
                  <TableCell>{botName(channel.bot_profile_id)}</TableCell>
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
                        className="min-w-0 max-w-56 truncate text-sm"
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
                    {channel.enabled ? (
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
                    <div className="flex gap-1">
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
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
    </Card>
  );
}
