# Spec Delta

## MODIFIED Requirements

### Requirement: 运行模式三态

`APP_MODE` SHALL 默认 `all`，大小写不敏感接受 `all`、`web`、`worker`，非法值启动失败。`all` 模式必须单副本；`web` 只提供 HTTP；`worker` 不绑定业务 HTTP，只绑定回环健康端口：`WORKER_HEALTH_BIND` 只允许回环地址（如 `127.0.0.1`、`[::1]`），非回环地址 SHALL 拒绝启动。

#### Scenario: 非法模式

- **WHEN** `APP_MODE` 不是三个允许值之一
- **THEN** 进程拒绝启动

#### Scenario: worker 健康端口

- **WHEN** `APP_MODE=worker`
- **THEN** 进程只在 `WORKER_HEALTH_BIND`（缺省 `127.0.0.1:$PORT`）提供 `/healthz` 与 `/readyz`

#### Scenario: 非回环健康端口

- **WHEN** `APP_MODE=worker` 且 `WORKER_HEALTH_BIND` 为 `0.0.0.0:3001`、`[::]:3001` 或私网地址
- **THEN** 进程拒绝启动并报告只能绑定回环地址

#### Scenario: all 模式单副本

- **WHEN** 以 `APP_MODE=all` 部署
- **THEN** 部署 SHALL 只运行单副本，因为进程内状态不跨副本共享

### Requirement: 首次引导

首次引导 SHALL 只在 `all`/`web` 模式执行。仅当 `BOOTSTRAP_ADMIN_EMAIL` 与 `BOOTSTRAP_ADMIN_PASSWORD` 同时非空时创建或提升管理员。邮箱对应的账号已是启用超管时不改密码、不重复写入；邮箱已存在但不是启用超管（包括被停用的超管或被停用的普通账号）时，仅当系统没有其他启用超管且密码匹配时提升为 `super_admin` 并恢复为 `active`，否则保持禁用或跳过提升且不改密码。引导 SHALL NOT 创建投递账号、接收人、绑定或接入通道，重复执行必须幂等。

#### Scenario: 首次创建

- **WHEN** 数据库没有管理员且引导凭据有效
- **THEN** 系统创建启用超管，不创建投递账号、接收人、绑定或通道

#### Scenario: 已有其他启用超管

- **WHEN** 邮箱对应的普通账号不是唯一启用超管
- **THEN** 系统不提升该账号

#### Scenario: 恢复被停用的同邮箱超管

- **WHEN** 同邮箱超管被停用、系统没有其他启用超管且引导密码匹配
- **THEN** 系统把该账号恢复为 `active` 超管

#### Scenario: 提升被停用的普通账号

- **WHEN** 同邮箱普通账号被停用、系统没有其他启用超管且引导密码匹配
- **THEN** 系统同时把该账号提升为 `super_admin` 并恢复为 `active`

#### Scenario: 密码不匹配

- **WHEN** 同邮箱禁用账号存在但引导密码不匹配
- **THEN** 系统保持原状态且不提升角色

#### Scenario: 重复启动

- **WHEN** 管理员已存在且已启用
- **THEN** 引导不再写入或修改任何身份数据

### Requirement: 静态资源解析与 SPA 回退

静态资源 SHALL 按「原路径 → `{path}.html` → `{path}/index.html` → 404」顺序解析，并拒绝任何包含 `..`、反斜杠或 NUL 的路径段（即 `segment.contains("..")` 而不只是精确等于 `..`）。未匹配的 `/api/*` SHALL 返回 JSON 404 `{"detail":"接口不存在"}`；其他 404 SHALL 返回 `text/plain; charset=utf-8` 的 `Not Found`。真实 HTTP 集成测试 SHALL 覆盖安全响应头、CSP、缓存头、SPA 回退、API JSON 404 与路径穿越变体。

#### Scenario: 目录页面

- **WHEN** 请求 `/dashboard`
- **THEN** 系统返回 `dashboard.html` 或 `dashboard/index.html`

#### Scenario: 未匹配 API

- **WHEN** 请求不存在的 `/api/foo`
- **THEN** 系统返回 JSON 404

#### Scenario: 路径穿越

- **WHEN** 路径段包含 `..`（如 `../etc/passwd` 或 `notes..txt`）、反斜杠或 NUL
- **THEN** 系统拒绝该路径

#### Scenario: 安全头与缓存

- **WHEN** 通过真实 HTTP 请求首页、静态资源或 API
- **THEN** 系统返回规格要求的安全头、按内联脚本生成的 CSP 与对应缓存策略

### Requirement: 数据库迁移

迁移 SHALL 通过 `sqlx::migrate!` 编译期内嵌并在启动时自动执行，记录表为 `_qbot_migrations`，不得与 apalis 的 `_sqlx_migrations` 合并。三段迁移（pre-cleanup 迁移、legacy 身份迁移、cleanup 及后续迁移）SHALL 由跨实例的数据库会话级命名锁 `GET_LOCK` 串行化，锁名按当前数据库在应用侧哈希隔离（不依赖数据库内置哈希函数），最长等待 600 秒；锁 SHALL 持有在连接池外的独立连接上，覆盖全部三段成功或失败路径，释放失败时记录告警并关闭连接兜底释放。等待超时 SHALL 返回迁移锁超时错误并中止启动。MariaDB 下 SHALL 把初始迁移的用户名函数索引改写为生成列加唯一索引，并用断言防止文本漂移；MySQL 保持原 SQL。

#### Scenario: 首次启动

- **WHEN** 数据库没有迁移记录
- **THEN** 系统获取迁移锁后按版本顺序执行内嵌迁移

#### Scenario: MariaDB

- **WHEN** 数据库版本包含 `MariaDB`
- **THEN** 系统应用生成列加唯一索引的改写

#### Scenario: 迁移文本漂移

- **WHEN** 初始迁移 SQL 与断言预期不一致
- **THEN** 进程启动失败

#### Scenario: 多实例并发启动

- **WHEN** 两个实例同时启动并对同一数据库执行迁移
- **THEN** 先到者持有命名锁执行完整三段迁移，后到者等待；先到者释放后后到者继续且不产生交叉写或 DDL 冲突

#### Scenario: 等待迁移锁超时

- **WHEN** 其他实例持有迁移锁超过 600 秒
- **THEN** 等待实例返回锁超时错误并中止启动

### Requirement: Legacy 身份迁移

升级启动 SHALL 在应用接受写流量前把旧 `bot_profiles`、`qq_bind_sessions` 与 `channels.bot_profile_id` 数据一次性映射到投递账号、逻辑接收人和绑定，并核对映射完整性；未完成的旧绑定会话 SHALL 被丢弃，不转换为新的接收人绑定会话。迁移 SHALL 检测当前 schema 是否存在旧表/旧身份列并重映射剩余数据，不信任旧 `delivery_legacy_backfill_v1` 完成标记；发现旧通道缺少 destination/target 或无法映射的身份时 SHALL 中止启动并报告计数。迁移完成后 SHALL 删除旧表与旧身份列，并清理旧回填标记，不保留长期双轨或旧 schema 回滚路径。

#### Scenario: 完整迁移

- **WHEN** 数据库存在旧机器人、旧通道与待处理绑定会话，且映射关系完整
- **THEN** 系统先补齐投递账号、逻辑接收人、绑定和通道目标，丢弃旧绑定会话，再在开始提供写服务前删除旧表与旧身份列

#### Scenario: 旧完成标记与实际数据不一致

- **WHEN** 旧回填标记已标记完成但旧表/旧身份列仍存在且有剩余数据
- **THEN** 系统检测当前 schema 并重映射剩余数据，核对一致后完成清理，不因旧标记跳过迁移

#### Scenario: 不一致数据

- **WHEN** 旧通道缺少 destination/target，或存在无法唯一映射的 legacy 身份
- **THEN** 系统中止启动并报告不一致计数，不进入可写运行状态

#### Scenario: 新数据库

- **WHEN** 数据库没有旧身份数据
- **THEN** 系统完成迁移后只保留新投递身份结构，不创建任何 legacy 行
