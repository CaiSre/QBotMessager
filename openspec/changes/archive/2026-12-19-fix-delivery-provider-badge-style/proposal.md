# Proposal

## Why

投递中心「投递账号」Tab 的「类型」列中，QQ 与微信 iLink 的徽章样式不一致：QQ 使用 `outline`（透明底 + 边框），微信 iLink 使用 `secondary`（实心填充）。这是 #41 移除微信「实验性」徽章后遗留的视觉分叉，也让投递账号表格与接收人、通道中的同平台徽章风格不统一。

## What Changes

- 将 `web/components/bots/delivery-accounts-card.tsx` 类型列中按 `wechat` 切换 `Badge` variant 的写法改为固定 `variant="outline"`，使 QQ 与微信 iLink 徽章一致。
- 不修改 `wechat` 判断本身，账号标识、健康状态与操作列逻辑保持不变；不涉及后端、API、数据、配置与文档。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。本次仅统一前端徽章视觉样式，不改变任何规格级行为；在 `.openspec.yaml` 中设置 `skip_specs: true`。

## Impact

- 前端：`web/components/bots/delivery-accounts-card.tsx`。
- 无后端、接口、数据模型、运行时配置与文档影响。