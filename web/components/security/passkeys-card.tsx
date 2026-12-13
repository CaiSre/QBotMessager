"use client";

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
import { formatDateTime } from "@/lib/format";
import type { Passkey } from "@/lib/types";

export function PasskeysCard({
  passkeys,
  loading,
  supported,
  busy,
  onAdd,
  onDelete,
}: {
  passkeys: Passkey[];
  loading: boolean;
  supported: boolean;
  busy: boolean;
  onAdd: () => void;
  onDelete: (item: Passkey) => void;
}) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>通行密钥</CardTitle>
        <CardDescription>
          {loading ? "正在加载通行密钥" : `当前账号已绑定 ${passkeys.length} 个凭据`}
        </CardDescription>
        <CardAction>
          <Button disabled={!supported || busy} size="sm" onClick={() => onAdd()}>
            {busy ? "等待浏览器…" : "添加通行密钥"}
          </Button>
        </CardAction>
      </CardHeader>
      <CardContent>
        {!supported ? (
          <p className="text-sm text-muted-foreground">
            当前浏览器不支持 WebAuthn，无法使用通行密钥。
          </p>
        ) : loading ? (
          <p className="py-6 text-center text-sm text-muted-foreground">正在加载通行密钥…</p>
        ) : passkeys.length === 0 ? (
          <EmptyHint>还没有绑定通行密钥</EmptyHint>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>名称</TableHead>
                <TableHead>设备类型</TableHead>
                <TableHead>创建时间</TableHead>
                <TableHead>最近使用</TableHead>
                <TableHead>操作</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {passkeys.map((item) => (
                <TableRow key={item.id}>
                  <TableCell>{item.label}</TableCell>
                  <TableCell>
                    {item.backed_up ? "可同步" : item.device_type || "本机"}
                  </TableCell>
                  <TableCell>{formatDateTime(item.created_at)}</TableCell>
                  <TableCell>{formatDateTime(item.last_used_at)}</TableCell>
                  <TableCell>
                    <Button size="sm" variant="ghost" onClick={() => onDelete(item)}>
                      删除
                    </Button>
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
