# Spec Delta

## ADDED Requirements

### Requirement: Legacy 身份迁移

升级启动 SHALL 在应用接受写流量前把旧 `bot_profiles`、`qq_bind_sessions` 与 `channels.bot_profile_id` 数据一次性映射到投递账号、逻辑接收人和绑定，并核对映射完整性；未完成的旧绑定会话 SHALL 被丢弃，不转换为新的接收人绑定会话。发现旧通道缺少 destination/target、无法映射的身份或标记后的旧表写入时 SHALL 中止启动并报告计数。迁移完成后 SHALL 删除旧表与旧身份列，不保留长期双轨或旧 schema 回滚路径。

#### Scenario: 完整迁移

- **WHEN** 数据库存在旧机器人、旧通道与待处理绑定会话，且映射关系完整
- **THEN** 系统先补齐投递账号、逻辑接收人、绑定和通道目标，丢弃旧绑定会话，再在开始提供写服务前删除旧表与旧身份列

#### Scenario: 不一致数据

- **WHEN** 旧通道缺少 destination/target，或存在无法唯一映射的 legacy 身份
- **THEN** 系统中止启动并报告不一致计数，不进入可写运行状态

#### Scenario: 新数据库

- **WHEN** 数据库没有旧身份数据
- **THEN** 系统完成迁移后只保留新投递身份结构，不创建任何 legacy 行

## MODIFIED Requirements

### Requirement: 代理信任与默认目标解析

`TRUST_PROXY` SHALL 默认 false；false 时 `TRUSTED_PROXIES` 非空直接报错；true 且留空时信任回环与常见私网。只有直连对端命中 CIDR 时才读取 `X-Forwarded-For` 最右一跳与 `X-Forwarded-Proto`。系统 SHALL NOT 读取 `QQ_APPID`、`QQ_APP_SECRET` 或 `OPENID` 作为默认投递配置；这些环境变量存在时 SHALL 被忽略，不创建账号、接收人或绑定，也不阻止启动。

#### Scenario: 关闭代理信任却配置代理

- **WHEN** `TRUST_PROXY=false` 且 `TRUSTED_PROXIES` 非空
- **THEN** 进程拒绝启动

#### Scenario: 非可信对端

- **WHEN** 直连对端不在可信 CIDR 内
- **THEN** 系统忽略转发头

#### Scenario: 配置旧默认目标环境变量

- **WHEN** 启动时设置了 `QQ_APPID`、`QQ_APP_SECRET` 或 `OPENID`
- **THEN** 系统忽略这些变量，不创建投递账号、逻辑接收人、绑定或通道

### Requirement: 首次引导

首次引导 SHALL 只在 `all`/`web` 模式执行。仅当 `BOOTSTRAP_ADMIN_EMAIL` 与 `BOOTSTRAP_ADMIN_PASSWORD` 同时非空时创建或提升管理员。邮箱已存在时不改密码；仅当系统没有其他启用超管且密码匹配时提升该账号。引导 SHALL NOT 创建投递账号、接收人、绑定或接入通道，重复执行必须幂等。

#### Scenario: 首次创建

- **WHEN** 数据库没有管理员且引导凭据有效
- **THEN** 系统创建启用超管，不创建投递账号、接收人、绑定或通道

#### Scenario: 已有其他启用超管

- **WHEN** 邮箱对应的普通账号不是唯一启用超管
- **THEN** 系统不提升该账号

#### Scenario: 重复启动

- **WHEN** 管理员已存在
- **THEN** 引导不再写入或修改任何身份数据
