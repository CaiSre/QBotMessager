import { describe, expect, test } from "bun:test";

import { canDeleteUser } from "./users.ts";

describe("canDeleteUser", () => {
  test("管理员仅可删除非本人的普通用户", () => {
    const admin = { id: 1, role: "admin" };
    expect(canDeleteUser(admin, { id: 2, role: "user" })).toBe(true);
    expect(canDeleteUser(admin, { id: 3, role: "admin" })).toBe(false);
    expect(canDeleteUser(admin, { id: 4, role: "owner" })).toBe(false);
    expect(canDeleteUser(admin, { id: 1, role: "user" })).toBe(false);
    expect(canDeleteUser(admin, { id: 1, role: "admin" })).toBe(false);
  });

  test("所有者可删除非本人的管理员与普通用户", () => {
    const owner = { id: 10, role: "owner" };
    expect(canDeleteUser(owner, { id: 2, role: "user" })).toBe(true);
    expect(canDeleteUser(owner, { id: 3, role: "admin" })).toBe(true);
    expect(canDeleteUser(owner, { id: 4, role: "owner" })).toBe(false);
    expect(canDeleteUser(owner, { id: 10, role: "owner" })).toBe(false);
    expect(canDeleteUser(owner, { id: 10, role: "admin" })).toBe(false);
  });

  test("普通用户与未知角色均不可删除任何账号", () => {
    const user = { id: 20, role: "user" };
    expect(canDeleteUser(user, { id: 21, role: "user" })).toBe(false);
    expect(canDeleteUser(user, { id: 22, role: "admin" })).toBe(false);
    expect(canDeleteUser({ id: 30, role: "guest" }, { id: 31, role: "user" })).toBe(false);
  });
});