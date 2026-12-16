"use client";

import Link from "next/link";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { buttonVariants } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import type { DeliveryAccount } from "@/lib/types";

export function WechatGuideDialog({
  open,
  account,
  onOpenChange,
}: {
  open: boolean;
  account: DeliveryAccount | null;
  onOpenChange: (open: boolean) => void;
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="grid-cols-[minmax(0,1fr)] sm:max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex flex-wrap items-center gap-2">
            微信投递测试与验证指引
            <Badge variant="outline">实验性</Badge>
          </DialogTitle>
          <DialogDescription>
            {account ? `账号「${account.name}」` : "微信 iLink"}需要真实微信扫码、私聊和收消息共同验证。
          </DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-4 text-sm">
          <Alert>
            <AlertTitle>先完成微信上下文</AlertTitle>
            <AlertDescription>
              微信主动发送依赖接收人最近一次私聊机器人时捕获的
              <code className="mx-1">context_token</code>。首次绑定、后续保活和上下文失效恢复都要求用户主动私聊机器人。
            </AlertDescription>
          </Alert>
          <ol className="flex list-decimal flex-col gap-3 pl-5">
            <li>
              确认账号状态为“正常”。若显示登录失效，回到投递账号列表重新扫码。
            </li>
            <li>
              到“接收人”页创建逻辑接收人，选择该微信账号生成绑定码，再用目标微信私聊机器人发送绑定码。
            </li>
            <li>
              到“Webhook 通道”页选择单通道或主备；主备要求 QQ 与微信双边绑定，QQ 群只能用于单通道。
            </li>
            <li>
              创建通道后保存一次性 Webhook Token，到“推送调试”页选择该通道发送测试消息。
            </li>
            <li>
              在“投递记录”详情时间线检查 QQ/微信 leg 与每个接收人的目标状态；微信未确认成功时显示黄色“已送达（未确认）”。
            </li>
          </ol>
          <Alert>
            <AlertTitle>测试消息结果判读</AlertTitle>
            <AlertDescription>
              <ul className="mt-2 flex list-disc flex-col gap-1 pl-4">
                <li><code>delivered</code>：微信返回成功且包含消息 ID。</li>
                <li><code>delivered_unconfirmed</code>：返回成功但无消息 ID，按黄色状态展示且不会自动重试。</li>
                <li><code>waiting_token</code>：上下文已过期，等待目标微信再次私聊机器人后补发。</li>
                <li><code>failed</code> / <code>expired</code>：展开 target 错误码；确认通道目标后可从详情手动重试失败目标。</li>
              </ul>
            </AlertDescription>
          </Alert>
          <Alert>
            <AlertTitle>测试消息入口</AlertTitle>
            <AlertDescription>
              调试页不再接受请求体目标字段；`openid`、`group_openid`、`wechat_user_id`
              会返回 400，投递目标完全由通道配置决定。
            </AlertDescription>
          </Alert>
        </div>
        <DialogFooter>
          <Link className={buttonVariants()} href="/debug" onClick={() => onOpenChange(false)}>
            发送测试消息
          </Link>
          <Link
            className={buttonVariants({ variant: "outline" })}
            href="/logs"
            onClick={() => onOpenChange(false)}
          >
            查看投递记录
          </Link>
          <button
            className={buttonVariants({ variant: "outline" })}
            onClick={() => onOpenChange(false)}
            type="button"
          >
            关闭
          </button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
