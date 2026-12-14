# runtime-settings Specification

## Purpose

管理数据库持久化的 31 项运行设置，支持环境变量首次导入、管理端校验、敏感项脱敏、限流器重建与即时生效。

## Requirements

### Requirement: 两层配置模型
启动配置 MUST 来自环境变量且在进程内不可变；运行设置 MUST 以 `system_settings` 表为准并缓存。同名环境变量 MUST 只在库中无该键、值非空且不同于默认值时执行一次导入，此后数据库优先。

证据：`backend/src/services/runtime_settings.rs:689-848`、`backend/src/config.rs:1`。

#### Scenario: 数据库已有键
- **WHEN** 库中已存在该键
- **THEN** 同名环境变量被忽略

#### Scenario: 首次导入
- **WHEN** 键缺失且环境值有效、非空、非默认
- **THEN** 写入数据库并标记来源为 environment

#### Scenario: 非法环境值
- **WHEN** 环境值非法或等于默认值
- **THEN** 跳过导入

### Requirement: 设置目录
系统 MUST 维护 31 项设置，分为站点与访问（5）、注册与会话（6）、登录保护（3）、邮件服务（11）、QQ 推送（6）五组；每项 MUST 声明类型、默认值与上下限，枚举项 MUST 只接受声明值。

证据：`backend/src/services/runtime_settings.rs:202-610`。

#### Scenario: 读取目录
- **WHEN** 读取设置
- **THEN** 返回 31 项及来源、默认值与是否敏感

#### Scenario: 非法枚举
- **WHEN** `smtp_security` 不是 starttls、ssl 或 none
- **THEN** 返回 400

#### Scenario: 数值越界
- **WHEN** `qq_qps` 为 0 或超出范围
- **THEN** 返回 400

### Requirement: 设置读取与脱敏
`GET /api/admin/settings` MUST 仅超管可读；敏感项 MUST 返回空值并以 `has_value` 表示是否已配置，MUST NOT 返回明文或密文。

证据：`backend/src/api/admin.rs:2617-2643`、`backend/src/services/runtime_settings.rs:906`。

#### Scenario: 读取敏感项
- **WHEN** 读取设置
- **THEN** `smtp_password` 值为空且 `has_value` 正确

### Requirement: 设置更新校验
`PATCH /api/admin/settings` MUST 仅超管可用且要求 step-up；MUST 拒绝未知键、错误类型、越界值、非法枚举与超长文本，整批写入 MUST 在事务中完成。敏感项传空串 MUST 保持原值。

证据：`backend/src/api/admin.rs:2624-2723`、`backend/src/services/runtime_settings.rs:1235-1348`。

#### Scenario: 未知键
- **WHEN** 提交未知 key
- **THEN** 返回 400

#### Scenario: 事务回滚
- **WHEN** 任一键非法
- **THEN** 整批设置均不写入

#### Scenario: 敏感项为空
- **WHEN** 敏感项提交空串
- **THEN** 保持原值，响应不回显

### Requirement: URL 与时区校验
`public_base_url` MUST 只接受 origin（含 scheme、host、port，不含路径、查询或锚点）；`timezone` MUST 可被识别。合法值 MUST 立即用于 Webhook 地址、OAuth 回调与 Cookie 策略。

证据：`backend/src/api/admin.rs:2643-2655`、`backend/src/services/runtime_settings.rs:1273-1318`。

#### Scenario: 非法 base URL
- **WHEN** `public_base_url` 包含路径或查询参数
- **THEN** 返回 400

#### Scenario: 非法时区
- **WHEN** `timezone` 不可识别
- **THEN** 返回 400

### Requirement: 生效与重载
`all` 与 `web` 模式 MUST 在 PATCH 成功后立即更新共享缓存并重建 QQ、登录与发码限流器；独立 `worker` 进程 MUST 每 60 秒重载数据库设置并应用副作用。重载失败 MUST 保留旧值。多 Web 副本之间 MUST 视为没有广播失效机制。

证据：`backend/src/worker.rs:40,190,405-423`、`backend/src/services/runtime_settings.rs:856`。

#### Scenario: all 模式即时生效
- **WHEN** `all` 模式 PATCH 成功
- **THEN** 当前进程立即使用新值

#### Scenario: worker 周期重载
- **WHEN** 独立 `worker` 进程运行
- **THEN** 最多 60 秒后使用新值

#### Scenario: 重载失败
- **WHEN** 重载数据库设置失败
- **THEN** 继续使用旧快照
