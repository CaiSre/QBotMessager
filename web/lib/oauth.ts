import type { SystemSettings } from "./types";

/** 标识字符集校验提示，与后端校验口径一致。 */
export const OAUTH_KEY_CHARSET_MESSAGE = "标识只能包含小写字母、数字、- 与 _";
/** 标识长度超限提示。 */
export const OAUTH_KEY_LENGTH_MESSAGE = "标识最多 64 个字符";
/** 标识最大长度，与后端 `key` 上限一致。 */
export const OAUTH_KEY_MAX_LENGTH = 64;

/** 回调地址基础状态：来源为运行期设置 `public_base_url`。 */
export type OAuthCallbackBase =
  | { status: "loading" }
  | { status: "error" }
  | { status: "unconfigured" }
  | { status: "configured"; origin: string };

/** 去除首尾空白与全部尾部斜杠，镜像后端 `resolve_origin`。 */
export function normalizePublicBaseUrl(value: string): string {
  return value.trim().replace(/\/+$/, "");
}

/** 拼接 OAuth 回调地址，规则与后端 `oauth::redirect_uri` 一致。 */
export function oauthCallbackUrl(baseUrl: string, key: string): string {
  return `${normalizePublicBaseUrl(baseUrl)}/api/auth/oauth/${key.trim()}/callback`;
}

/** 校验标识格式；返回中文错误消息，合法或空串返回 null。 */
export function validateOAuthKey(key: string): string | null {
  const normalized = key.trim();
  if (normalized.length > OAUTH_KEY_MAX_LENGTH) return OAUTH_KEY_LENGTH_MESSAGE;
  if (!/^[a-z0-9_-]*$/.test(normalized)) return OAUTH_KEY_CHARSET_MESSAGE;
  return null;
}

/**
 * 从 `/api/admin/settings` 的查询状态归一化回调地址基础状态。
 *
 * 已有数据优先（保留旧数据刷新时仍展示地址）；请求失败且无数据视为 error，
 * 其余未返回情况视为 loading，避免把未知状态误报为未配置。
 */
export function resolveOAuthCallbackBase(query: {
  loading: boolean;
  error: string | null;
  data: Pick<SystemSettings, "groups"> | null;
}): OAuthCallbackBase {
  if (query.data) {
    const raw = query.data.groups
      .flatMap((group) => group.items)
      .find((item) => item.key === "public_base_url")?.value;
    const origin = typeof raw === "string" ? normalizePublicBaseUrl(raw) : "";
    return origin ? { status: "configured", origin } : { status: "unconfigured" };
  }
  if (query.error) return { status: "error" };
  return { status: "loading" };
}