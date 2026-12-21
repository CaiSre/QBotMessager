# Spec Delta

## MODIFIED Requirements

### Requirement: 入队执行全局与单用户背压

系统 SHALL 在入队前串行执行「清理过期排队任务、统计积压、写入任务」。全局积压只统计各分片 `Pending` 任务，单用户积压按 `job.owner_user_id` 统计。全局上限 `push_queue_max` 默认 200、单用户上限 `push_queue_max_per_user` 默认 20，均要求 ≥1 且单用户上限不大于总上限；PATCH 非法关系返回 400，旧环境变量或数据库中的非法组合告警并回退默认值。入队 SHALL 读取当前运行期系统设置中的上限，修改后下一次入队立即生效；超限 SHALL 分别返回 `Full` 或 `OwnerFull`。

#### Scenario: 全局队列满

- **WHEN** 所有分片的 `Pending` 任务总数达到当前 `push_queue_max`
- **THEN** 入队返回 `Full`，由插件决定 503 或同步降级

#### Scenario: 单用户配额满

- **WHEN** 某用户的任务数达到当前 `push_queue_max_per_user`
- **THEN** 该用户的新任务返回 `OwnerFull`，其他用户不受影响

#### Scenario: 修改上限立即生效

- **WHEN** 所有者 PATCH `push_queue_max` 为 50 后触发入队
- **THEN** 下一次入队按 50 判定全局积压

#### Scenario: 拒绝非法上限关系

- **WHEN** PATCH `push_queue_max_per_user` 大于当前或同批的总上限
- **THEN** 系统返回 400，不写入数据库
