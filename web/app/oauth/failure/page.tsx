"use client";

import Link from "next/link";
import { useSearchParams } from "next/navigation";
import { Suspense } from "react";

import { buttonVariants } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";

// 只按后端可能给出的固定错误码映射中文文案；URL 中的任意文本一律不渲染，
// 避免外链通过 message/detail 注入内容。
const ERROR_MESSAGES: Record<string, string> = {
  state_invalid: "登录请求已过期，请返回登录页重试。",
  access_denied: "已取消第三方授权，如需登录请重新发起。",
  provider_error: "第三方平台返回了错误，请稍后重试。",
  email_conflict: "该第三方账号关联的邮箱已被其他账户使用，请联系管理员。",
  invite_required: "首次使用第三方登录需要有效的邀请码，请返回登录页填写。",
};

const DEFAULT_MESSAGE = "第三方授权未完成，请返回登录页重试。";

function FailureContent() {
  const searchParams = useSearchParams();
  const code = searchParams.get("code") ?? "";
  const message = ERROR_MESSAGES[code] ?? DEFAULT_MESSAGE;

  return (
    <main className="flex min-h-screen items-center justify-center px-4 py-10">
      <div className="w-full max-w-sm">
        <div className="mb-6 text-center">
          <h1 className="font-heading text-2xl font-medium tracking-tight">QBotMessager</h1>
          <p className="mt-1 text-sm text-muted-foreground">第三方账号授权</p>
        </div>

        <Card>
          <CardContent className="flex flex-col gap-4">
            <Alert variant="destructive">
              <AlertTitle>授权未完成</AlertTitle>
              <AlertDescription>{message}</AlertDescription>
            </Alert>

            <div className="flex flex-col gap-2">
              <Link className={buttonVariants({ className: "w-full" })} href="/login">
                返回登录
              </Link>
              <Link
                className={buttonVariants({ className: "w-full", variant: "outline" })}
                href="/"
              >
                回到首页
              </Link>
            </div>

            <p className="text-center text-sm text-muted-foreground">
              如果反复失败，请联系管理员，或先用账户密码登录后在
              「安全设置」中绑定该第三方账号。
            </p>
          </CardContent>
        </Card>
      </div>
    </main>
  );
}

export default function OAuthFailurePage() {
  return (
    <Suspense>
      <FailureContent />
    </Suspense>
  );
}
