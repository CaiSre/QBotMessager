# Spec Delta

## MODIFIED Requirements

### Requirement: 清理调度与失败处理

清理 SHALL 随 worker 启动；`all` 模式与 `worker` 模式执行，纯 `web` 模式不执行。循环 SHALL 使用当前运行期设置中的保留策略执行清理；首个 tick 立即执行；修改保留天数后下一轮清理采用新值，修改 `retention_interval_hours` 后 SHALL 在约 60 秒内按新间隔重新排期，但不因缩短间隔立即补跑一次清理。拆分 worker 通过每 60 秒只读重载采用新值；单轮成功 SHALL 在日志中输出完整清理报告或各表合计，单轮失败 SHALL 只告警并继续后续轮次。

#### Scenario: web 模式

- **WHEN** `APP_MODE=web`
- **THEN** 本进程不执行数据清理

#### Scenario: 单轮失败

- **WHEN** 某轮清理遇到数据库错误
- **THEN** 系统记录告警，下一轮继续执行

#### Scenario: 完整报告

- **WHEN** 某轮清理成功完成
- **THEN** 日志包含各表清理计数与合计

#### Scenario: 修改清理间隔

- **WHEN** 所有者把 `retention_interval_hours` 从 24 改为 1
- **THEN** 调度在约 60 秒内按新间隔重新排期，不立即执行一次清理

#### Scenario: 修改保留天数

- **WHEN** 所有者把 `retention_audit_days` 改为 90
- **THEN** 下一次清理使用 90 天作为审计日志窗口
