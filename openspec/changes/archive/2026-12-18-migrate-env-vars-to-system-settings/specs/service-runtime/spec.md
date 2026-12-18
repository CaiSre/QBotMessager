# Spec Delta

## MODIFIED Requirements

### Requirement: 启动配置默认值

系统 SHALL 要求 `MYSQL_URL` 必填，并 SHALL 使用 `DB_POOL_SIZE + DB_MAX_OVERFLOW`（默认 10+20）作为连接池最大连接数，获取超时默认 10 秒。推送队列总积压与单用户积压上限默认值（200/20）由系统设置提供。`STATIC_DIR` 在 `web`/`all` 默认 `./web/out`，`worker` 默认空；`PORT` 默认 3000，非法值告警回退，0 表示随机端口；`WORKERS` 默认 `min(CPU,2)`。

#### Scenario: 缺少数据库地址

- **WHEN** 未设置 `MYSQL_URL`
- **THEN** 进程拒绝启动

#### Scenario: 随机端口

- **WHEN** `PORT=0`
- **THEN** 系统绑定随机可用端口

#### Scenario: worker 健康端口配置

- **WHEN** 非 worker 模式设置 `WORKER_HEALTH_BIND`
- **THEN** 进程拒绝启动

### Requirement: 代理信任与默认目标解析

`TRUST_PROXY` 与 `TRUSTED_PROXIES` SHALL 来自系统设置而非环境变量直接解析：`trust_proxy` 默认 false，false 时允许保留 `trusted_proxies` 但不生效；true 且列表为空时信任回环与常见私网。只有直连对端命中 CIDR 时才读取 `X-Forwarded-For` 最右一跳与 `X-Forwarded-Proto`。系统 SHALL NOT 读取 `QQ_APPID`、`QQ_APP_SECRET` 或 `OPENID` 作为默认投递配置；这些环境变量存在时 SHALL 被忽略，不创建账号、接收人或绑定，也不阻止启动。

#### Scenario: 关闭代理信任却配置代理

- **WHEN** `trust_proxy=false` 且 `trusted_proxies` 为非空合法列表
- **THEN** 进程正常启动，转发头不被信任，列表保持保存

#### Scenario: 非可信对端

- **WHEN** 直连对端不在可信 CIDR 内
- **THEN** 系统忽略转发头

#### Scenario: 配置旧默认目标环境变量

- **WHEN** 启动时设置了 `QQ_APPID`、`QQ_APP_SECRET` 或 `OPENID`
- **THEN** 系统忽略这些变量，不创建投递账号、逻辑接收人、绑定或通道

## ADDED Requirements

### Requirement: 环境变量配置边界

启动环境变量 SHALL 只承载数据库连接与凭据、`APP_SECRET_KEY`/`ALLOW_PLAINTEXT_SECRETS`、首次引导超管、进程与部署拓扑（`APP_MODE`、`WORKER_SHARDS`、`WORKER_SHARD_INDEX`、`PORT`、`WORKER_HEALTH_BIND`、`STATIC_DIR`、`WORKERS`）、数据库连接池、`QQ_ALLOWED_HOSTS`、`RUST_LOG` 与 `TZ`。应用名、Cookie 名、反向代理信任、推送队列上限与数据保留策略 SHALL 仅由 `system_settings` 提供，同名环境变量只作为首次导入来源。

#### Scenario: 迁入项不再由启动配置解析

- **WHEN** 启动时设置了 `APP_NAME`、`COOKIE_NAME`、`TRUST_PROXY`、`PUSH_QUEUE_MAX` 或 `RETENTION_*`
- **THEN** 这些值不作为不可变启动配置保存在 `Config` 中，只通过系统设置加载与一次性导入生效

#### Scenario: 环境变量专属项不可在系统设置修改

- **WHEN** 超管读取或提交系统设置
- **THEN** `APP_MODE`、分片、端口、`STATIC_DIR`、`WORKERS`、数据库连接池、`QQ_ALLOWED_HOSTS`、密钥与引导凭据不在可编辑目录中

#### Scenario: QQ 白名单仍来自环境变量

- **WHEN** 创建或修改 QQ 投递账号、保存 `qq_host` 或加载 QQ 设置
- **THEN** 主机白名单校验使用环境变量 `QQ_ALLOWED_HOSTS`，不从数据库读取

#### Scenario: 非法旧环境变量不阻止启动

- **WHEN** 启动时 `TRUST_PROXY=false` 且 `TRUSTED_PROXIES` 非空，或迁入项旧环境变量值非法
- **THEN** 进程正常启动，代理列表保留为未生效，非法迁入项告警忽略