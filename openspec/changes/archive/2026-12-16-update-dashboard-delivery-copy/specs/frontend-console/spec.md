# Spec Delta

## ADDED Requirements

### Requirement: 概览页消息投递术语

概览页面向用户的消息投递统计区块 SHALL 使用「消息投递」作为展示名称，并且 SHALL 不再向用户展示「业务投递」。

#### Scenario: 查看概览页

- **WHEN** 用户打开概览页
- **THEN** 页面描述和消息投递统计区块使用「消息投递」表述

### Requirement: 最近失败展示消息来源

概览页最近失败表格 SHALL 在时间列后展示消息来源列，并 SHALL 显示每条失败记录的推送来源。

#### Scenario: 查看最近失败

- **WHEN** 概览页存在失败记录
- **THEN** 最近失败表格的列顺序为时间、消息来源、后续既有列

#### Scenario: 消息来源为空

- **WHEN** 失败记录没有推送来源
- **THEN** 消息来源列显示「未设置」
