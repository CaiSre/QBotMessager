"use client";

import Link from "next/link";

import { buttonVariants } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";

// 固定中文提示，不渲染 URL 中的任意文本；后端失败页只携带通用 message。
const DEFAULT_MESSAGE = "第三方授权未完成，请返回登录页重试。";

export default function OAuthFailurePage() {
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
              <AlertDescription>{DEFAULT_MESSAGE}</AlertDescription>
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
