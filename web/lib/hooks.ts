"use client";

import useSWR from "swr";

import { api, isUnauthorized, messageOf } from "./api";
import { clearApiCache } from "./swr";
import type { Channel, DeliveryAccount, Recipient } from "./types";

export interface UseApiOptions {
  /** 轮询间隔；0 表示关闭。 */
  refreshInterval?: number;
  revalidateOnFocus?: boolean;
  /** 同一路径筛选时保留旧数据；轮询不同会话 ID 时应关闭。 */
  keepPreviousData?: boolean;
}

/**
 * 读取一个 GET 接口；`path` 变化（或为 null）时重新拉取。
 *
 * 由 SWR 驱动：按请求路径去重并发、保留上一份数据避免筛选切换闪白、
 * 卸载后过期响应自动丢弃；`reload()` 绕过去重窗口强制刷新。
 * `loading` 仅表示尚无数据的首次加载，`validating` 同时覆盖已有缓存的后台刷新。
 */
export function useApi<T>(path: string | null, options: UseApiOptions = {}) {
  const {
    refreshInterval = 0,
    revalidateOnFocus = false,
    keepPreviousData = true,
  } = options;
  const { data, error, isLoading, isValidating, mutate } = useSWR<T, Error>(
    path,
    (requestPath) =>
      api<T>(requestPath).catch((err: unknown) => {
        if (isUnauthorized(err)) {
          // 会话已失效：先清空共享 SWR 缓存，避免下一账号读到上一账号的数据。
          void clearApiCache();
          window.location.replace("/login");
        }
        throw err;
      }),
    {
      shouldRetryOnError: false,
      revalidateOnFocus,
      refreshInterval,
      keepPreviousData,
    },
  );

  return {
    data: data ?? null,
    error: error ? messageOf(error) : null,
    loading: isLoading,
    validating: isValidating,
    reload: () => mutate(),
    setData: (value: T) => void mutate(value, { revalidate: false }),
  };
}

export function useDeliveryAccounts(options?: UseApiOptions) {
  return useApi<DeliveryAccount[]>("/api/delivery-accounts", options);
}

export function useRecipients(options?: UseApiOptions) {
  return useApi<Recipient[]>("/api/recipients", options);
}

export function useChannels() {
  return useApi<Channel[]>("/api/channels");
}
