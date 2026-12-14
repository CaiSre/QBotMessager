# Design

## Context

控制面能力已实现并有集成测试覆盖，但 OpenSpec 尚无基线规格。本变更只做行为取证与文档修正，不引入技术决策。

## Goals / Non-Goals

- Goals: 固化控制面行为契约；建立后续 delta 的参照；修正 `CLAUDE.md` 已核实漂移。
- Non-Goals: 修改业务代码、API、数据库 schema、依赖或部署；修正 README。

## Decisions

- 事实来源取实现与集成测试，不取 README/CLAUDE 的概括性描述。
- 运行设置目录以代码 `CATALOG` 的 31 项为准。
- 推送重试语义以 `any_retryable()` 为准：任一目标可重试即整体重排，已成功目标由 `sent_guards` 跳过。
- 自定义插件默认 `auth_mode=signature`，同时支持 token-only。
- worker 不绑定业务 HTTP 端口，但绑定回环健康端口。

## Risks / Trade-offs

- 基线会记录当前实现的细节与历史取舍；未来行为变化必须通过新的 delta spec 表达。
- 文档可能再次漂移；规格作为契约，文档修正应单独跟进。

## Migration Plan

无运行时迁移。归档时把 delta 规格同步到 `openspec/specs/`。

## Open Questions

无阻塞问题。README 中已识别的漂移留待单独的文档变更处理。
