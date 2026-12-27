import { describe, expect, test } from "bun:test";
import {
  buildChannelTargets,
  canCreateChannel,
  channelPatch,
  readChannelTargets,
  unavailableRecipients,
} from "./channel-form.ts";

const account = { id: 1, provider: "qq", owner_user_id: 7, enabled: true };
const plugin = { available: true, installed: true, enabled: true };
const groupA = { provider: "qq", target_kind: "qq_group", group_openid: "Group_A" };
const groupB = { provider: "qq", target_kind: "qq_group", group_openid: "Group_B" };
const recipient = { provider: "qq", target_kind: "recipient", recipient_id: 3 };
const config = {
  enabled: true,
  mode: "single",
  primary_provider: null,
  wechat_pending_ttl_seconds: 3600,
  destinations: [{ provider: "qq", delivery_account_id: 1 }],
  targets: [groupA, recipient, groupB],
};

describe("通道编辑", () => {
  test("仅有可用 QQ 账号和插件即可创建纯群通道，不能使用其他用户或停用的账号", () => {
    expect(canCreateChannel(7, [account], [plugin])).toBe(true);
    expect(canCreateChannel(8, [account], [plugin])).toBe(false);
    expect(canCreateChannel(7, [{ ...account, enabled: false }], [plugin])).toBe(false);
    expect(canCreateChannel(7, [account], [{ ...plugin, enabled: false }])).toBe(false);
    expect(buildChannelTargets("qq", [], [" Group_A ", "Group_B"])).toEqual([groupA, groupB]);
  });

  test("保留多群及接收人，兼容旧字段；启停时不重写目标", () => {
    const old = { ...config, targets: [
      groupA, recipient, { provider: "qq", target_kind: "qq_group", qq_group_openid: "Group_B" },
    ] };
    const { recipientIds, groups } = readChannelTargets(old.targets);
    const targets = buildChannelTargets("qq", recipientIds, groups);
    expect(targets).toEqual([recipient, groupA, groupB]);
    expect(channelPatch(old, { ...config, targets, enabled: false })).toEqual({ enabled: false });
    const changedWindow = channelPatch(old, { ...config, targets, wechat_pending_ttl_seconds: 120 });
    expect(changedWindow.wechat_pending_ttl_seconds).toBe(120);
    expect(JSON.parse(JSON.stringify(changedWindow))).not.toHaveProperty("targets");
    const edited = buildChannelTargets("qq", recipientIds, ["Group_B"]);
    expect(channelPatch(old, { ...config, targets: edited }).targets).toEqual([recipient, groupB]);
  });

  test("拒绝未填完、重复、非法和超上限的群目标", () => {
    expect(buildChannelTargets("qq", [], [])).toContain("至少");
    expect(buildChannelTargets("qq", [3], ["  "])).toContain("移除");
    expect(buildChannelTargets("qq", [], ["A", " a "])).toContain("重复");
    expect(buildChannelTargets("qq", [], ["A", "测试"])).toContain("第 2 个");
    const groups = Array.from({ length: 50 }, (_, i) => String(i));
    expect(buildChannelTargets("qq", [], groups)).toHaveLength(50);
    expect(buildChannelTargets("qq", [3], groups)).toContain("最多");
  });

  test("单独列出失效接收人，不移除有效目标", () => {
    const active = { id: 3, enabled: true, name: "可用" };
    const all = [active, { id: 4, enabled: false, name: "停用" }, { id: 5, enabled: true, name: "解绑" }];
    const selected = [3, 4, 5];
    expect(unavailableRecipients(selected, [active], all)).toEqual([
      { id: 4, name: "停用", reason: "已停用" },
      { id: 5, name: "解绑", reason: "缺少所选账号的绑定" },
    ]);
    expect(unavailableRecipients([3], [active], all)).toEqual([]);
    expect(buildChannelTargets("qq", [3], ["Group_A"])).toEqual([recipient, groupA]);
  });

  test("微信和主备模式不能以群代替接收人", () => {
    expect(buildChannelTargets("wechat", [], ["A"])).toContain("微信");
    expect(buildChannelTargets("both", [], ["A"])).toContain("主备");
    expect(buildChannelTargets("both", [3], [])).toEqual([{ ...recipient, provider: "both" }]);
  });
});
