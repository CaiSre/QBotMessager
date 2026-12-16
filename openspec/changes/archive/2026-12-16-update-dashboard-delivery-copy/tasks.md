# Tasks

## 1. 概览展示与术语

- [x] 1.1 更新概览页页面描述、区块标题和最近失败表格，在时间列后展示消息来源，并通过 `bun run typecheck` 验证
- [x] 1.2 将 `Stats.business` 的开发者注释改为「消息投递统计」，并通过 `rg -n '业务投递|消息投递' web` 检查术语范围

## 2. 前端验证

- [x] 2.1 执行 `bun run typecheck` 和 `git diff --check`，并人工确认概览页不再出现「业务投递」
