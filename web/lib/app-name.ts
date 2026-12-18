import type { AuthMeta } from "./types";

/** 读取公开元数据前或失败时的默认应用名称。 */
export const DEFAULT_APP_NAME = "QBotMessager";

/** 从 `/api/auth/providers` 的公开元数据解析应用名称；缺失或空白时回退默认值。 */
export function resolveAppName(
  meta?: Partial<Pick<AuthMeta, "app_name">> | null,
): string {
  const value = typeof meta?.app_name === "string" ? meta.app_name.trim() : "";
  return value || DEFAULT_APP_NAME;
}
