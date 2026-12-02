import { ApiError } from "./api";

/**
 * 敏感操作返回 403 时的统一处理。
 *
 * `verify` 负责弹出验证框并在成功时返回 true；验证通过后重试一次原操作。
 * 只有服务端明确要求重新验证时才弹窗；普通 403（停用、权限不足等）直接报错。
 */
const STEP_UP_DETAIL = "请重新验证身份";

export function isStepUpRequired(error: unknown): boolean {
  return (
    error instanceof ApiError &&
    error.status === 403 &&
    error.message.includes(STEP_UP_DETAIL)
  );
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
