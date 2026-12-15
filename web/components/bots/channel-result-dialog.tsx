"use client";

import Link from "next/link";

import { Button, buttonVariants } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { FieldDescription } from "@/components/ui/field";
import { CopyButton } from "@/components/ui";
import { HOOK_TYPE_LABELS, type PluginInfo } from "@/lib/types";

export interface ChannelResultState {
  webhookUrl: string;
  token: string;
  authMode?: "signature" | "token" | undefined;
  secret?: string | undefined;
  hookType: string;
  rotated: boolean;
}

function CopyField({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex flex-col gap-2">
      <p className="text-sm font-medium">{label}</p>
      <div className="flex min-w-0 items-center gap-2 rounded-2xl bg-muted py-1.5 pr-1.5 pl-4">
        <code className="min-w-0 flex-1 overflow-hidden font-mono text-sm whitespace-nowrap [mask-image:linear-gradient(to_right,black_80%,transparent)]">
          {value}
        </code>
        <CopyButton value={value} />
      </div>
    </div>
  );
}

export function ChannelResultDialog({
  result,
  plugins,
  onClose,
}: {
  result: ChannelResultState | null;
  plugins: PluginInfo[];
  onClose: () => void;
}) {
  function hookLabel(id: string): string {
    return (
      plugins.find((plugin) => plugin.id === id)?.name ??
      (HOOK_TYPE_LABELS as Record<string, string>)[id] ??
      id
    );
  }

  return (
    <Dialog
      open={result !== null}
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
    >
      <DialogContent className="grid-cols-[minmax(0,1fr)] sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>
            {result?.rotated ? "通道已轮换" : "通道已创建"}（
            {result ? hookLabel(result.hookType) : ""}）
          </DialogTitle>
        </DialogHeader>
        <div className="flex min-w-0 flex-col gap-4 text-sm">
          {result?.hookType === "github" ? (
            <p className="text-muted-foreground">
              请在 GitHub 仓库 Settings → Webhooks → Add webhook 中填写以下两项，Content type
              选择 application/json，SSL verification 保持启用，再选择要订阅的事件。
            </p>
          ) : null}
          {result?.hookType === "rustfs" ? (
            <p className="text-muted-foreground">
              请在 RustFS 桶通知中填写下面的 Webhook 地址，并把 Webhook Token 设为
              RUSTFS_NOTIFY_WEBHOOK_AUTH_TOKEN_PRIMARY 的值；私网部署时需在
              RUSTFS_OUTBOUND_ALLOW_ORIGINS 中放行本服务源。
            </p>
          ) : null}
          <CopyField label="Webhook 地址" value={result?.webhookUrl ?? ""} />
          <CopyField label="Webhook Token" value={result?.token ?? ""} />
          {result?.secret ? <CopyField label="Secret" value={result.secret} /> : null}
          {result?.authMode === "token" ? (
            <FieldDescription>
              当前通道为仅 Token 模式：只校验 Webhook Token，不校验请求体签名。
            </FieldDescription>
          ) : null}
          <FieldDescription>
            令牌只显示这一次，关闭后无法再次查看；如需更换请使用通道列表中的「轮换」。
          </FieldDescription>
          <FieldDescription>
            投递目标由通道配置决定。可前往「推送调试」发送测试消息；请求体中的
            openid、group_openid、wechat_user_id 会返回 400。
          </FieldDescription>
          <div className="flex flex-wrap justify-end gap-2">
            <Link
              className={buttonVariants({ variant: "outline" })}
              href="/debug"
              onClick={() => onClose()}
            >
              发送测试消息
            </Link>
            <Button onClick={() => onClose()}>知道了</Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
