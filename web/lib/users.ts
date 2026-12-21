import type { Role } from "./types";

/** 用户管理页删除按钮的可见性判断；`me` 仅依赖 `id` 与 `role`。 */
export function canDeleteUser(
  me: { id: number; role: Role },
  user: { id: number; role: Role },
): boolean {
  if (me.id === user.id) return false;
  if (user.role === "owner") return false;
  if (me.role === "owner") return user.role === "admin" || user.role === "user";
  if (me.role === "admin") return user.role === "user";
  return false;
}