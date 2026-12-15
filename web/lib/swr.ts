"use client";

import { mutate } from "swr";

/**
 * 清空 SWR 全局缓存。
 *
 * 登录成功、登出成功或确认会话失效后调用：共享浏览器下，前一账号的列表
 * 数据不会被下一个账号的请求路径直接复用（路径相同但 owner 不同）。
 */
export function clearApiCache(): Promise<void> {
  return mutate(() => true, undefined, { revalidate: false }).then(() => undefined);
}

function matchesPath(key: unknown, prefixes: readonly string[]): boolean {
  if (typeof key !== "string") return false;
  return prefixes.some(
    (prefix) =>
      key === prefix || key.startsWith(`${prefix}?`) || key.startsWith(`${prefix}/`),
  );
}

/** 让匹配的 GET 缓存立即重新验证；用于跨资源变更后的全局刷新。 */
export function invalidateApiCache(prefixes: readonly string[]): Promise<void> {
  return mutate((key) => matchesPath(key, prefixes), undefined, {
    revalidate: true,
  }).then(() => undefined);
}

/** 投递账号、绑定或通道变化会影响彼此的目标可用性与引用关系。 */
export function invalidateDeliveryCenterCache(): Promise<void> {
  return invalidateApiCache([
    "/api/delivery-accounts",
    "/api/wechat-login-sessions",
    "/api/recipients",
    "/api/channels",
  ]);
}

/** 投递记录与概览统计共享同一批业务数据。 */
export function invalidateDeliveryRecordCache(): Promise<void> {
  return invalidateApiCache(["/api/deliveries", "/api/stats"]);
}
