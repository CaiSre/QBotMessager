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
