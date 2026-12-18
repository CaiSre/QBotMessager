import { describe, expect, test } from "bun:test";

import { bindingStatusText, tokenStateLabel } from "./delivery.ts";

describe("tokenStateLabel", () => {
  test("仅微信绑定展示上下文状态", () => {
    expect(tokenStateLabel({ provider: "qq", token_state: "stale" })).toBeNull();
    expect(tokenStateLabel({ provider: "wechat", token_state: "active" })).toBeNull();
    expect(tokenStateLabel({ provider: "wechat" })).toBeNull();
  });

  test("stale/expired 优先映射为上下文失效", () => {
    expect(tokenStateLabel({ provider: "wechat", token_state: "stale" })).toBe("上下文失效");
    expect(tokenStateLabel({ provider: "wechat", status: "EXPIRED" })).toBe("上下文失效");
    expect(
      tokenStateLabel({ provider: "wechat", token_state: "stale_expired", status: "pending" }),
    ).toBe("上下文失效");
  });

  test("missing/pending 映射为待激活，near 映射为临近失效", () => {
    expect(tokenStateLabel({ provider: "wechat", token_state: "missing" })).toBe("待激活");
    expect(tokenStateLabel({ provider: "wechat", status: "pending" })).toBe("待激活");
    expect(tokenStateLabel({ provider: "wechat", token_state: "near_expiry" })).toBe("临近失效");
  });
});

describe("bindingStatusText", () => {
  test("pending 按平台区分指引", () => {
    expect(bindingStatusText({ id: 1, provider: "qq", status: "pending" })).toBe(
      "等待扫码并添加机器人，或在 QQ 单聊中发送绑定码。",
    );
    expect(bindingStatusText({ id: 1, provider: "wechat", status: "pending" })).toBe(
      "等待目标微信私聊机器人并发送绑定码。",
    );
  });

  test("终止态优先展示后端消息，缺省使用内置文案", () => {
    expect(bindingStatusText({ id: 1, provider: "wechat", status: "bound" })).toBe("绑定成功。");
    expect(bindingStatusText({ id: 1, provider: "wechat", status: "expired" })).toBe(
      "绑定会话已过期，请重新生成。",
    );
    expect(bindingStatusText({ id: 1, provider: "qq", status: "conflict" })).toBe(
      "该平台账号已绑定其他接收人，请先解除原绑定。",
    );
    expect(
      bindingStatusText({ id: 1, provider: "qq", status: "conflict", message: "已被占用" }),
    ).toBe("已被占用");
    expect(bindingStatusText({ id: 1, provider: "wechat", status: "blocked" })).toBe(
      "绑定错误次数过多，会话已失效，请重新生成。",
    );
    expect(bindingStatusText({ id: 1, provider: "wechat", status: "blocked", message: "x" })).toBe(
      "x",
    );
    expect(bindingStatusText({ id: 1, provider: "wechat", status: "invalidated" })).toBe(
      "绑定失败次数过多，绑定码已失效，请重新生成。",
    );
    expect(
      bindingStatusText({ id: 1, provider: "wechat", status: "invalidated", message: "y" }),
    ).toBe("y");
  });

  test("未知状态回退到 message 或通用文案", () => {
    expect(bindingStatusText({ id: 1, provider: "wechat", status: "error" })).toBe(
      "绑定状态：error",
    );
    expect(
      bindingStatusText({ id: 1, provider: "wechat", status: "error", message: "网络异常" }),
    ).toBe("网络异常");
  });
});
