import { ApiError } from "./api";

/**
 * 敏感操作返回 403 时的统一处理。
 *
 * `verify` 负责弹出验证框并在成功时返回 true；验证通过后重试一次原操作。
 * 使用 `me.step_up_valid` 快照判断是否过期会漏掉进入控制台后过期的会话，
 * 因此以服务端 403 为准。
 */
export function isStepUpRequired(error: unknown): boolean {
  return error instanceof ApiError && error.status === 403;
}

export async function withStepUp<T>(
  verify: () => Promise<boolean>,
  run: () => Promise<T>,
): Promise<T> {
  try {
    return await run();
  } catch (error) {
    if (!isStepUpRequired(error)) throw error;
    if (!(await verify())) throw error;
    return run();
  }
}
