# Spec Delta

## ADDED Requirements

### Requirement: 推送调试入口术语

控制台侧边栏、推送调试页标题以及指向该页的用户可见提示 SHALL 统一使用「推送调试」，不得向用户展示「消息调试」。

#### Scenario: 查看侧边栏

- **WHEN** 用户打开控制台侧边栏
- **THEN** 调试入口显示为「推送调试」

#### Scenario: 打开调试页

- **WHEN** 用户进入 `/debug`
- **THEN** 页面标题显示为「推送调试」

### Requirement: 插件管理页面文案

插件管理页 SHALL 说明页面同时管理内置插件与自定义插件；内置插件描述 SHALL 与通道可配置的 QQ / 微信投递能力一致，不得暗示仅支持 QQ 投递。

#### Scenario: 查看插件管理页

- **WHEN** 超级管理员打开插件管理页
- **THEN** 页面说明同时覆盖内置插件与自定义插件的管理

#### Scenario: 查看内置插件描述

- **WHEN** 插件管理页展示钉钉、企业微信、飞书、GitHub 或 RustFS 插件
- **THEN** 插件描述按通道配置说明 QQ / 微信投递，不出现仅转换到 QQ 的表述
