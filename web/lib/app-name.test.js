import { describe, expect, test } from "bun:test";

import { DEFAULT_APP_NAME, resolveAppName } from "./app-name.ts";

describe("resolveAppName", () => {
  test("加载前或元数据缺失时回退默认名称", () => {
    expect(resolveAppName(null)).toBe("QBotMessager");
    expect(resolveAppName(undefined)).toBe("QBotMessager");
    expect(resolveAppName({})).toBe("QBotMessager");
    expect(DEFAULT_APP_NAME).toBe("QBotMessager");
    expect(resolveAppName({ app_name: "" })).toBe("QBotMessager");
    expect(resolveAppName({ app_name: "   " })).toBe("QBotMessager");
  });

  test("使用公开元数据中的应用名称并去除首尾空白", () => {
    expect(resolveAppName({ app_name: "我的推送台" })).toBe("我的推送台");
    expect(resolveAppName({ app_name: "  我的推送台  " })).toBe("我的推送台");
  });
});
