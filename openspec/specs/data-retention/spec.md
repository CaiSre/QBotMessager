# data-retention Specification

<!-- 基线证据：backend/src/services/retention.rs、backend/src/worker.rs、backend/src/config.rs、backend/tests/retention_it.rs（HEAD 7930841） -->

## Purpose

按可配置的保留窗口清理过期会话、邮箱验证码、发码守卫、审计日志与推送日志，并在保留期内清除推送日志预览，控制数据库长期增长。

## Requirements

### Requirement: 保留窗口可配置

系统 SHALL 支持以下默认保留窗口：会话 30 天、邮箱验证码 7 天、发码守卫 7 天、审计 180 天、推送日志 90 天、推送预览 7 天、清理间隔 24 小时。任一天数为 0 SHALL 关闭对应清理；天数上限 36500，间隔范围 1..8760 小时。

#### Scenario: 关闭单表清理

- **WHEN** 某类数据的保留天数设为 0
- **THEN** 该表不再被清理，其他表继续按各自窗口执行

#### Scenario: 全部关闭

- **WHEN** 所有保留天数都为 0
- **THEN** 清理循环直接返回，不执行任何删除

### Requirement: 清理判据按数据类型区分

会话 SHALL 删除 `expires_at < cutoff OR revoked_at < cutoff` 的行；邮箱验证码 SHALL 删除 `created_at < cutoff` 的行；发码守卫 SHALL 删除 `updated_at < cutoff` 的行；审计与推送日志 SHALL 删除 `created_at < cutoff` 的行；推送预览 SHALL 只清空 `created_at < preview_cutoff AND content_preview <> ''` 的行，不删除日志。

#### Scenario: 撤销的会话

- **WHEN** 会话在保留窗口之前被撤销
- **THEN** 清理任务删除该会话

#### Scenario: 推送日志预览

- **WHEN** 推送日志超过预览窗口但仍在日志保留窗口内
- **THEN** 系统只清空 `content_preview`，保留日志行

### Requirement: 分批删除并统计结果

系统 SHALL 每批删除 1000 行，批间让出执行权，避免长事务。每轮 SHALL 统计各表删除数与预览清空数，并提供合计。

#### Scenario: 大批量清理

- **WHEN** 待清理行数超过 1000
- **THEN** 系统分多批删除并在批间让出执行权

#### Scenario: 统计报告

- **WHEN** 一轮清理完成
- **THEN** 报告包含各表删除数、预览清空数与合计

### Requirement: 清理调度与失败处理

清理 SHALL 随 worker 启动；`all` 模式与 `worker` 模式执行，纯 `web` 模式不执行。循环 SHALL 按配置小时间隔运行，首个 tick 立即执行；单轮失败 SHALL 只告警并继续后续轮次。

#### Scenario: web 模式

- **WHEN** `APP_MODE=web`
- **THEN** 本进程不执行数据清理

#### Scenario: 单轮失败

- **WHEN** 某轮清理遇到数据库错误
- **THEN** 系统记录告警，下一轮继续执行

### Requirement: 清理幂等

同一轮清理重复执行 SHALL 不产生额外删除；已清理的数据再次统计 SHALL 为 0。

#### Scenario: 重复执行

- **WHEN** 在没有新增过期数据的情况下立即再次执行清理
- **THEN** 各表删除数与预览清空数均为 0
