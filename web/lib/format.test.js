import { describe, expect, test } from "bun:test";

import { formatDeliveryProgress } from "./format.ts";

describe("formatDeliveryProgress", () => {
  test("送达总数已经包含未确认目标", () => {
    expect(formatDeliveryProgress({
      delivered_count: 1, unconfirmed_count: 1, targets_total: 1,
    })).toBe("送达 1/1（含未确认 1）");
  });

  test("分母保留待处理和过期目标，总数缺失时不推断", () => {
    const row = { delivered_count: 2, failed_count: 1, unconfirmed_count: 0 };
    expect(formatDeliveryProgress({ ...row, targets_total: 5 })).toBe("送达 2/5");
    expect(formatDeliveryProgress(row)).toBe("送达 2/—");
  });
});
