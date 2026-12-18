"use client";

import { useApi } from "@/lib/hooks";
import { resolveAppName } from "@/lib/app-name";
import type { AuthMeta } from "@/lib/types";

/**
 * 共享应用名称：从公开只读 `/api/auth/providers` 读取 `app_name`，
 * 加载前或请求失败时回退默认名称。
 */
export function useAppName(): string {
  const meta = useApi<AuthMeta>("/api/auth/providers");
  // 旧版本后端可能没有 app_name 字段，resolveAppName 统一兜底。
  return resolveAppName(meta.data as Partial<AuthMeta> | null);
}
