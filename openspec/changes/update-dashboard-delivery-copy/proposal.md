# Proposal

## Why

概览页仍使用「业务投递」描述消息处理结果，与「消息投递」的产品口径不一致；最近失败记录缺少消息来源，用户需要先进入投递记录才能判断失败来自哪个来源。统一术语并补充来源列可以降低排查成本。

## What Changes

- 将概览页用户可见的「业务投递」文案统一改为「消息投递」。
- 在概览页「最近失败」表格的时间列后新增「消息来源」列，展示 `push_source`，空值沿用「未设置」。
- 同步更新前端类型中的相关开发者注释，保持代码口径与界面一致。
- 不修改 API、数据库查询和后端返回结构。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `frontend-console`: 概览页消息投递文案和最近失败表格展示要求发生变化。

## Impact

- 前端概览页需要调整页面描述、区块标题和最近失败表格。
- 前端类型注释需要同步术语。
- `web/lib/types.ts` 已声明 `Stats.recent_failures[].push_source`，后端 `/api/stats` 已返回该字段；本变更不需要改动后端。
