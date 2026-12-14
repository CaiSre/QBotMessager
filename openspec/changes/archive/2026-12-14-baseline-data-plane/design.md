# Design

## Context

数据面覆盖 Webhook 入站、消息转换、QQ 推送与 MySQL 队列，已有实现和部分集成测试，但 OpenSpec 尚无基线规格。本变更只做行为取证，不引入技术决策。

## Goals / Non-Goals

- Goals: 固化数据面行为契约；建立后续 delta 的参照。
- Non-Goals: 修改业务代码、API、数据库 schema、依赖或部署。

## Decisions

- 事实来源取实现与集成测试，不取 README/CLAUDE 的概括性描述。
- 投递去重是有限窗口，不是永久去重：任务完成态受 vacuum 影响，`sent_guards` TTL 为 900 秒，同步占位 TTL 为 300 秒。
- 队列重试以任一目标可重试为准；已成功目标由 `sent_guards` 跳过。
- 分片路由以 `bot_host + bot_appid` 的 SHA-256 前 8 字节对分片数取模。
- worker 只绑定回环健康端口，不绑定业务 HTTP 端口。

## Risks / Trade-offs

- 基线会记录当前实现的边界条件与已知低概率窗口；这些是契约的一部分，不应被静默改变。
- 多副本容量与频控限制必须显式保留在规格中，避免误判为可水平扩展。

## Migration Plan

无运行时迁移。归档时把 delta 规格同步到 `openspec/specs/`。

## Open Questions

无阻塞问题。
