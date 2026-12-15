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
import type { BotProfile } from "@/lib/types";
import { OwnerCell } from "./owner-cell";

export function BotsCard({
  bots,
  loading,
  superAdmin,
  onCreate,
  onEdit,
  onBind,
  onToggle,
  onDelete,
}: {
  bots: BotProfile[];
  loading: boolean;
  superAdmin: boolean;
  onCreate: () => void;
  onEdit: (bot: BotProfile) => void;
  onBind: (bot: BotProfile) => void;
  onToggle: (bot: BotProfile) => void;
  onDelete: (bot: BotProfile) => void;
}) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>机器人配置</CardTitle>
        <CardDescription>每个用户可维护多套 QQ 机器人凭据</CardDescription>
        <CardAction>
          <Button size="sm" onClick={onCreate}>
            新增机器人
          </Button>
        </CardAction>
      </CardHeader>
      <CardContent>
        {loading && bots.length === 0 ? (
          <EmptyHint>加载中…</EmptyHint>
        ) : bots.length === 0 ? (
          <EmptyHint>还没有机器人配置</EmptyHint>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>名称</TableHead>
                <TableHead>AppID</TableHead>
                <TableHead>AppSecret</TableHead>
                <TableHead>API 域名</TableHead>
                <TableHead>默认接收方</TableHead>
                <TableHead>状态</TableHead>
                {superAdmin ? <TableHead>所属用户</TableHead> : null}
                <TableHead>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {bots.map((bot) => (
                <TableRow key={bot.id}>
                  <TableCell>{bot.name}</TableCell>
                  <TableCell>
                    <span className="block max-w-32 truncate text-sm" title={bot.qq_appid}>
                      {bot.qq_appid || "—"}
                    </span>
                  </TableCell>
                  <TableCell>
                    <span className="block max-w-32 truncate text-sm">
                      {bot.has_secret ? bot.qq_app_secret_masked : "未设置"}
                    </span>
                  </TableCell>
                  <TableCell>
                    <span className="block max-w-44 truncate text-sm" title={bot.qq_host}>
                      {bot.qq_host || "—"}
                    </span>
                  </TableCell>
                  <TableCell>
                    {bot.default_group_openid ? (
                      <span
                        className="block max-w-44 truncate text-sm"
                        title={bot.default_group_openid}
                      >
                        默认群
                      </span>
                    ) : Array.isArray(bot.default_openids) &&
                      bot.default_openids.length > 0 ? (
                      <span className="text-sm">
                        {bot.default_openids.length} 个默认用户
                      </span>
                    ) : (
                      <span className="text-sm text-muted-foreground">未设置</span>
                    )}
                  </TableCell>
                  <TableCell>
                    {bot.enabled ? (
                      <Badge className="bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400">
                        启用
                      </Badge>
                    ) : (
                      <Badge variant="outline">停用</Badge>
                    )}
                  </TableCell>
                  {superAdmin ? (
                    <TableCell>
                      <OwnerCell name={bot.owner_name} email={bot.owner_email} />
                    </TableCell>
                  ) : null}
                  <TableCell>
                    <div className="flex gap-1">
                      <Button size="sm" variant="ghost" onClick={() => onEdit(bot)}>
                        编辑
                      </Button>
                      <Button size="sm" variant="ghost" onClick={() => onBind(bot)}>
                        扫码绑定
                      </Button>
                      <Button size="sm" variant="ghost" onClick={() => onToggle(bot)}>
                        {bot.enabled ? "停用" : "启用"}
                      </Button>
                      <Button size="sm" variant="ghost" onClick={() => onDelete(bot)}>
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
