# Tasks

## 1. 类型徽章样式统一

- [x] 1.1 修改 `web/components/bots/delivery-accounts-card.tsx`：将类型列的 `<Badge variant={wechat ? "secondary" : "outline"}>` 改为固定 `variant="outline"`，保留 `wechat` 判断供下方账号标识、健康状态与操作列继续使用；验证该文件不再出现按 `wechat` 切换 `Badge` variant 的写法，且 QQ 与微信 iLink 类型徽章共用同一 `outline` 样式
- [x] 1.2 在 `web/` 执行 `bun run test`、`bun run typecheck` 与 `bun run build`，确认前端测试、类型检查与静态导出构建全部通过

## Workflow follow-up

- 归档 `fix-delivery-provider-badge-style` 变更并确认归档目录保留 proposal 与 tasks 记录。