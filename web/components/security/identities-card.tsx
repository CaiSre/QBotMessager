"use client";

import { Button } from "@/components/ui/button";
import {
  Card,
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
import { formatDateTime } from "@/lib/format";
import type { OAuthIdentity, OAuthProviderBrief } from "@/lib/types";

export function IdentitiesCard({
  providerOptions,
  providerLoading,
  identities,
  identitiesLoading,
  onBind,
  onUnbind,
}: {
  providerOptions: OAuthProviderBrief[];
  providerLoading: boolean;
  identities: OAuthIdentity[];
  identitiesLoading: boolean;
  onBind: (providerKey: string) => void;
  onUnbind: (identity: OAuthIdentity) => void;
}) {
  function providerNameOf(key: string) {
    return providerOptions.find((provider) => provider.key === key)?.display_name ?? key;
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>第三方账号</CardTitle>
        <CardDescription>
          {identitiesLoading
            ? "正在加载已绑定账号"
            : `绑定后可直接使用第三方账号登录；当前已绑定 ${identities.length} 个`}
        </CardDescription>
      </CardHeader>
      <CardContent>
        {providerLoading ? (
          <EmptyHint>正在加载第三方登录…</EmptyHint>
        ) : providerOptions.length === 0 ? (
          <EmptyHint>管理员尚未配置任何第三方登录</EmptyHint>
        ) : (
          <div className="flex flex-col gap-3">
            <div className="flex flex-wrap gap-2">
              {providerOptions.map((provider) => (
                <Button
                  key={provider.key}
                  size="sm"
                  variant="outline"
                  onClick={() => onBind(provider.key)}
                >
                  绑定 {provider.display_name}
                </Button>
              ))}
            </div>
            {identitiesLoading ? (
              <EmptyHint>正在加载已绑定账号…</EmptyHint>
            ) : identities.length > 0 ? (
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>提供方</TableHead>
                    <TableHead>第三方账号</TableHead>
                    <TableHead>绑定时间</TableHead>
                    <TableHead>操作</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {identities.map((item) => (
                    <TableRow key={item.id}>
                      <TableCell>{providerNameOf(item.provider)}</TableCell>
                      <TableCell>{item.provider_login || "-"}</TableCell>
                      <TableCell>{formatDateTime(item.created_at)}</TableCell>
                      <TableCell>
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() => onUnbind(item)}
                        >
                          解绑
                        </Button>
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            ) : (
              <EmptyHint>还没有绑定第三方账号</EmptyHint>
            )}
          </div>
        )}
      </CardContent>
    </Card>
  );
}
