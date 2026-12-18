"use client";

import Link from "next/link";

import { useAppName } from "@/hooks/use-app-name";

export default function NotFound() {
  const appName = useAppName();
  return (
    <main className="flex min-h-screen items-center justify-center px-4">
      <div className="max-w-md text-center">
        <h1 className="font-heading text-lg font-medium">{appName}</h1>
        <p className="mt-2 font-heading text-3xl font-medium tracking-tight">404</p>
        <p className="mt-2 text-sm text-muted-foreground">
          页面不存在，可能已被移除或链接有误。
        </p>
        <Link
          className="mt-5 inline-block text-sm font-medium text-primary underline-offset-4 hover:underline"
          href="/"
        >
          返回首页
        </Link>
      </div>
    </main>
  );
}
