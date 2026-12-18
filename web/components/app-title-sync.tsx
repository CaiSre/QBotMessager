"use client";

import { useEffect } from "react";

import { useAppName } from "@/hooks/use-app-name";

/** 将浏览器标签页标题同步为当前应用名称；首屏静态 metadata 仍作为加载前回退。 */
export function AppTitleSync() {
  const appName = useAppName();
  useEffect(() => {
    document.title = appName;
  }, [appName]);
  return null;
}
