import { describe, expect, test } from "bun:test";

import {
  bindingStatusText,
  deliveryAccountState,
  isDeliveryAccountUsable,
  tokenStateLabel,
  wechatContextsByAccount,
  wechatPollerLabel,
} from "./delivery.ts";

describe("微信投递健康", () => {
  const account = {
    id: 4, provider: "wechat_ilink", enabled: true, ilink_bot_id: "bot",
    status: "active", poller_status: "running",
  };
  const binding = { provider: "wechat", delivery_account_id: 4 };

  test("轮询中仍可有失效绑定，不阻断同账号其他接收人", () => {
    const contexts = wechatContextsByAccount([
      { name: "小林", enabled: true, bindings: [
        { ...binding, token_state: "stale" },
        { ...binding, delivery_account_id: 5, token_state: "active" },
      ] },
      { name: "小王", enabled: true, bindings: [{ ...binding, token_state: "active" }] },
      { name: "小陈", enabled: true, bindings: [{ ...binding, token_state: "stale" }] },
      { name: "停用", enabled: false, bindings: [{ ...binding, token_state: "missing" }] },
      { name: "其他", enabled: true, bindings: [{ ...binding, provider: "qq" }] },
    ]);
    expect(contexts.get(4)).toEqual({
      total: 3, warnings: new Map([["上下文失效", ["小林", "小陈"]]]),
    });
    expect(contexts.get(5)).toEqual({ total: 1, warnings: new Map() });
    expect(wechatPollerLabel(account.poller_status)).toBe("轮询中");
    expect(isDeliveryAccountUsable(account)).toBe(true);
  });

  test("待恢复确认和预计过期均不同于登录失效", () => {
    expect(tokenStateLabel({ ...binding, token_state: "recovery_pending" })).toBe("待恢复确认");
    expect(tokenStateLabel({ ...binding, token_state: "estimated_expired" })).toBe("预计已过期");
    expect(deliveryAccountState({ ...account, status: "login_expired" })).toBe("login_expired");
    expect(deliveryAccountState({ ...account, status: "pending_login" })).toBe("pending_login");
    expect(deliveryAccountState({ ...account, enabled: false })).toBe("disabled");
    expect(wechatPollerLabel("error")).toBe("轮询异常");
    expect(wechatPollerLabel(null)).toBe("轮询状态未知");
  });
});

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
