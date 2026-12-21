# Spec Delta

## REMOVED Requirements

### Requirement: 首次引导

**Reason**: 引导语义由“创建或提升超级管理员且其他启用超管会阻止提升”改为“创建或恢复唯一所有者，存在活跃所有者时一律跳过”。

**Migration**: 部署方改用 `BOOTSTRAP_OWNER_EMAIL` 与 `BOOTSTRAP_OWNER_PASSWORD`，旧 `BOOTSTRAP_ADMIN_*` 不再读取；已有活跃 owner 时无需重复引导，无活跃 owner 时按新规则创建或恢复 owner。

## ADDED Requirements

### Requirement: 所有者首次引导

首次引导 SHALL 只在 `all`/`web` 模式执行，仅读取 `BOOTSTRAP_OWNER_EMAIL` 与 `BOOTSTRAP_OWNER_PASSWORD`（不读取旧 `BOOTSTRAP_ADMIN_*`）。已存在活跃 `owner` 时一律跳过；无活跃 `owner` 时创建新 owner，或对同邮箱且密码匹配的既有账号提升/恢复为 `owner`，不受其他管理员数量影响。引导 SHALL NOT 创建投递账号、接收人、绑定或通道，重复执行必须幂等。

#### Scenario: 首次创建

- **WHEN** 数据库没有账号且 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD` 有效
- **THEN** 系统创建启用的 `owner` 账号，不创建投递账号、接收人、绑定或通道

#### Scenario: 已有活跃所有者

- **WHEN** 系统已存在状态为 `active` 的 `owner`，即使引导邮箱指向其他账号
- **THEN** 引导完全跳过，不创建或提升任何账号，也不修改已有 owner

#### Scenario: 无活跃所有者但已有管理员

- **WHEN** 系统没有活跃 `owner`，已有其他活跃管理员，且引导邮箱不存在
- **THEN** 系统按引导凭据创建启用的 `owner`，其他管理员角色保持不变

#### Scenario: 提升同邮箱管理员

- **WHEN** 系统没有活跃 `owner`，引导邮箱对应一个既有管理员且引导密码匹配
- **THEN** 系统把该账号提升为 `owner` 并设为 `active`

#### Scenario: 恢复被停用的同邮箱所有者

- **WHEN** 同邮箱停用 `owner` 存在、系统没有其他活跃 `owner` 且引导密码匹配
- **THEN** 系统把该账号恢复为 `active` 的 `owner`

#### Scenario: 提升被停用的普通账号

- **WHEN** 同邮箱普通账号被停用、系统没有活跃 `owner` 且引导密码匹配
- **THEN** 系统同时把该账号提升为 `owner` 并恢复为 `active`

#### Scenario: 密码不匹配

- **WHEN** 同邮箱既有账号存在但引导密码不匹配
- **THEN** 系统保持原角色与状态，不提升或恢复该账号

#### Scenario: 存在停用的所有者行

- **WHEN** 数据库存在停用或非活跃的 `owner` 行且引导邮箱与该 owner 不同
- **THEN** 系统不创建第二个 `owner`，告警并跳过

#### Scenario: 旧引导环境变量不再生效

- **WHEN** 仅设置 `BOOTSTRAP_ADMIN_EMAIL` / `BOOTSTRAP_ADMIN_PASSWORD` 而未设置 `BOOTSTRAP_OWNER_*`
- **THEN** 系统不创建或提升任何账号

#### Scenario: 重复启动

- **WHEN** `owner` 已存在且处于启用状态
- **THEN** 引导不再写入或修改任何身份数据

### Requirement: 存量角色迁移与唯一所有者约束

启动迁移 SHALL 把存量 `users.role='super_admin'` 转换：存在状态 `active` 的 `super_admin` 时，`id` 最小者转为 `owner`，其余 `super_admin`（含停用）转为 `admin`；不存在启用的 `super_admin` 时，全部 `super_admin` 转为 `admin` 且不产生 `owner`，其他账号角色不变。迁移 SHALL 添加数据库级唯一约束拒绝第二个 `owner`，并在 MySQL 与 MariaDB 上均可执行。

#### Scenario: 多个启用超管迁移

- **WHEN** 存量库存在多个 `super_admin`，其中至少一个为 `active`
- **THEN** 启用超管中 `id` 最小者变为 `owner`，其余 `super_admin`（含停用的）全部变为 `admin`

#### Scenario: 仅有停用超管迁移

- **WHEN** 存量库的 `super_admin` 全部为 `disabled`
- **THEN** 这些账号全部变为停用的 `admin`，迁移不产生 `owner`

#### Scenario: 没有超管迁移

- **WHEN** 存量库不存在任何 `super_admin`
- **THEN** 所有账号角色保持不变，迁移不产生 `owner`

#### Scenario: 双引擎执行迁移

- **WHEN** 进程分别连接 MySQL 8.4 与 MariaDB 11.8 并执行迁移
- **THEN** 两种数据库都完成角色转换并成功创建唯一所有者约束

#### Scenario: 拒绝第二个所有者

- **WHEN** 已有 `owner` 时尝试插入或更新出第二个 `role='owner'` 的账号
- **THEN** 数据库唯一约束拒绝该写入

## MODIFIED Requirements

### Requirement: 环境变量配置边界

启动环境变量 SHALL 只承载数据库连接与凭据、`APP_SECRET_KEY`/`ALLOW_PLAINTEXT_SECRETS`、首次引导所有者（`BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD`）、进程与部署拓扑（`APP_MODE`、`WORKER_SHARDS`、`WORKER_SHARD_INDEX`、`PORT`、`WORKER_HEALTH_BIND`、`STATIC_DIR`、`WORKERS`）、数据库连接池、`QQ_ALLOWED_HOSTS`、`RUST_LOG` 与 `TZ`。应用名、Cookie 名、反向代理信任、推送队列上限与数据保留策略 SHALL 仅由 `system_settings` 提供，同名环境变量只作为首次导入来源。

#### Scenario: 迁入项不再由启动配置解析

- **WHEN** 启动时设置了 `APP_NAME`、`COOKIE_NAME`、`TRUST_PROXY`、`PUSH_QUEUE_MAX` 或 `RETENTION_*`
- **THEN** 这些值不作为不可变启动配置保存在 `Config` 中，只通过系统设置加载与一次性导入生效

#### Scenario: 环境变量专属项不可在系统设置修改

- **WHEN** 所有者读取或提交系统设置
- **THEN** `APP_MODE`、分片、端口、`STATIC_DIR`、`WORKERS`、数据库连接池、`QQ_ALLOWED_HOSTS`、密钥与引导凭据不在可编辑目录中

#### Scenario: QQ 白名单仍来自环境变量

- **WHEN** 创建或修改 QQ 投递账号、保存 `qq_host` 或加载 QQ 设置
- **THEN** 主机白名单校验使用环境变量 `QQ_ALLOWED_HOSTS`，不从数据库读取

#### Scenario: 非法旧环境变量不阻止启动

- **WHEN** 启动时 `TRUST_PROXY=false` 且 `TRUSTED_PROXIES` 非空，或迁入项旧环境变量值非法
- **THEN** 进程正常启动，代理列表保留为未生效，非法迁入项告警忽略
