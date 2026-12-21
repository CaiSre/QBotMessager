"use client";

import Link from "next/link";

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
import { oauthCallbackUrl, type OAuthCallbackBase } from "@/lib/oauth";
import type { OAuthProvider } from "@/lib/types";

function CallbackCell({
  providerKey,
  callbackBase,
}: {
  providerKey: string;
  callbackBase: OAuthCallbackBase;
}) {
  if (callbackBase.status === "configured") {
    const callbackUrl = oauthCallbackUrl(callbackBase.origin, providerKey);
    return (
      <div className="flex items-center gap-1">
        <span className="min-w-0 max-w-56 truncate text-sm" title={callbackUrl}>
          {callbackUrl}
        </span>
        <CopyButton value={callbackUrl} />
      </div>
    );
  }
  if (callbackBase.status === "unconfigured") {
    return (
      <div className="max-w-64 text-sm text-muted-foreground">
        尚未配置对外访问地址，请先在「系统设置 → 站点与访问」中填写「对外访问地址」
        <Link className="mt-1 block underline underline-offset-2" href="/settings#site">
          前往系统设置
        </Link>
      </div>
    );
  }
  return (
    <span className="text-sm text-muted-foreground">
      {callbackBase.status === "error"
        ? "无法读取对外访问地址配置"
        : "正在读取对外访问地址…"}
    </span>
  );
}

export function OAuthProvidersCard({
  providers,
  loading,
  callbackBase,
  onCreate,
  onEdit,
  onDelete,
}: {
  providers: OAuthProvider[];
  loading: boolean;
  callbackBase: OAuthCallbackBase;
  onCreate: () => void;
  onEdit: (provider: OAuthProvider) => void;
  onDelete: (provider: OAuthProvider) => void;
}) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>OAuth2 提供方</CardTitle>
        <CardDescription>
          采用授权码模式；新增或编辑提供方时可直接复制回调地址填入平台后台
        </CardDescription>
        <CardAction>
          <Button size="sm" onClick={onCreate}>
            新增提供方
          </Button>
        </CardAction>
      </CardHeader>
      <CardContent>
        {loading ? (
          <EmptyHint>正在加载 OAuth2 提供方…</EmptyHint>
        ) : providers.length === 0 ? (
          <EmptyHint>还没有配置 OAuth2 登录</EmptyHint>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>标识</TableHead>
                <TableHead>显示名称</TableHead>
                <TableHead>Client ID</TableHead>
                <TableHead>回调地址</TableHead>
                <TableHead>邮箱可信</TableHead>
                <TableHead>状态</TableHead>
                <TableHead>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {providers.map((provider) => (
                <TableRow key={provider.id}>
                  <TableCell>
                    <code className="text-sm">{provider.key}</code>
                  </TableCell>
                  <TableCell>{provider.display_name}</TableCell>
                  <TableCell>
                    <span className="block max-w-56 truncate text-sm">
                      {provider.client_id}
                    </span>
                  </TableCell>
                  <TableCell>
                    <CallbackCell
                      callbackBase={callbackBase}
                      providerKey={provider.key}
                    />
                  </TableCell>
                  <TableCell>
                    {provider.email_verified ? (
                      <Badge className="bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400">
                        可信
                      </Badge>
                    ) : (
                      <Badge variant="outline">不可信</Badge>
                    )}
                  </TableCell>
                  <TableCell>
                    {provider.enabled ? (
                      <Badge className="bg-emerald-600/10 text-emerald-700 dark:bg-emerald-500/15 dark:text-emerald-400">
                        启用
                      </Badge>
                    ) : (
                      <Badge variant="outline">停用</Badge>
                    )}
                  </TableCell>
                  <TableCell>
                    <div className="flex gap-1">
                      <Button size="sm" variant="ghost" onClick={() => onEdit(provider)}>
                        编辑
                      </Button>
                      <Button size="sm" variant="ghost" onClick={() => onDelete(provider)}>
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