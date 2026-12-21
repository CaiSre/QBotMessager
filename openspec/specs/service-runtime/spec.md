# service-runtime Specification

<!-- 基线证据：backend/src/main.rs、config.rs、state.rs、web.rs、api/health.rs、error.rs、db/mod.rs、backend/migrations/*.sql、README.md（HEAD 7930841） -->

## Purpose

定义进程启动顺序、运行模式与分片配置、健康探针、静态资源与安全响应头、缓存策略、优雅关停、数据库迁移和应用错误映射。

## Requirements

### Requirement: 启动顺序固定

启动 SHALL 依次执行：加载 `.env`、初始化 tracing（`RUST_LOG` 缺省 info）、安装 rustls ring provider、读取配置、建立 MySQL 连接池、执行迁移、仅 HTTP 模式安装插件、加载运行期设置（HTTP 模式执行环境变量默认值导入，worker 模式只读加载数据库设置）、仅 HTTP 模式执行首次引导、创建共享 HTTP 客户端、连接队列、构建 `AppState`，最后按 `APP_MODE` 启动。

#### Scenario: all 模式启动

- **WHEN** `APP_MODE=all`
- **THEN** 进程完成迁移、插件安装、含环境变量导入的设置初始化与引导后，同时提供 HTTP 并消费队列

#### Scenario: worker 模式启动

- **WHEN** `APP_MODE=worker`
- **THEN** 进程不安装插件、不执行引导与环境变量默认值导入写库，只读加载数据库运行期设置后消费队列并提供回环健康端口

### Requirement: rustls provider 必须先安装

进程 SHALL 在创建任何 reqwest 或 lettre 客户端之前安装 rustls ring provider；重复安装只记录 debug 日志。未安装时首次 TLS 握手不得发生运行期 panic。

#### Scenario: 首次 TLS 请求

- **WHEN** 进程发起第一个 HTTPS 请求
- **THEN** rustls provider 已就绪，握手正常完成

#### Scenario: 重复安装

- **WHEN** provider 已安装后再次调用安装
- **THEN** 进程记录 debug 日志并继续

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

### Requirement: 分片配置校验

`WORKER_SHARDS` SHALL 默认 1，范围 1..64。`WORKER_SHARD_INDEX` SHALL 默认 `0`，可逗号分隔，每项必须小于分片数、不得重复且不得为空。多分片未显式设置索引时 SHALL 告警并只消费分片 0。跨进程的分片全覆盖与不重叠由部署保证。

#### Scenario: 索引越界

- **WHEN** `WORKER_SHARD_INDEX` 中的值不小于 `WORKER_SHARDS`
- **THEN** 进程拒绝启动

#### Scenario: 重复索引

- **WHEN** 索引列表包含重复值
- **THEN** 进程拒绝启动

#### Scenario: 多分片未指定索引

- **WHEN** `WORKER_SHARDS>1` 且未设置索引
- **THEN** 进程告警并只消费分片 0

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

### Requirement: 健康探针

`GET /healthz` SHALL 固定返回 200 `{"status":"ok","version":"<ver>"}`，不查询数据库。`GET /readyz` SHALL 先执行 `SELECT 1`，再检查 `workers.last_seen` 是否在 60 秒内；`all`/`web` 检查全部分片 worker，`worker` 只检查本进程负责的分片。数据库失败、心跳查询失败或任一 worker 缺失 SHALL 返回 503 与中文 `detail`。

#### Scenario: 数据库不可用

- **WHEN** `SELECT 1` 失败
- **THEN** `/readyz` 返回 503

#### Scenario: worker 心跳过期

- **WHEN** 预期 worker 的 `last_seen` 超过 60 秒
- **THEN** `/readyz` 返回 503

#### Scenario: 进程存活但队列无人消费

- **WHEN** HTTP 正常但 worker 心跳缺失
- **THEN** `/readyz` 仍返回 503，避免误判就绪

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

### Requirement: 安全响应头

所有响应 SHALL 添加 `x-content-type-options: nosniff`、`x-frame-options: DENY`、`referrer-policy: strict-origin-when-cross-origin`、`permissions-policy: camera=(), microphone=(), geolocation=()`、基线 CSP 与 `strict-transport-security: max-age=31536000; includeSubDomains`。

#### Scenario: 普通响应

- **WHEN** 返回任意静态资源或 API 响应
- **THEN** 六个安全头均存在

#### Scenario: API 响应

- **WHEN** 返回 `/api/*`
- **THEN** 响应同时带 `Cache-Control: no-store`

### Requirement: HTML 按内联脚本生成 CSP

HTML 响应的 CSP SHALL 扫描页面内联 `<script>` 正文，按 SHA-256 生成 `script-src 'self' 'sha256-...'`，不得使用 `unsafe-inline`。正文为空的外链脚本 SHALL 跳过。

#### Scenario: 内联脚本

- **WHEN** HTML 包含内联脚本
- **THEN** CSP 包含对应正文的 SHA-256 哈希

#### Scenario: 外链脚本

- **WHEN** `<script>` 只有 `src` 且正文为空
- **THEN** 该标签不产生额外哈希

### Requirement: 缓存策略

`/api/*` SHALL 使用 `Cache-Control: no-store`；`_next/static/` 资源 SHALL 使用 1 年 `immutable`；HTML SHALL 使用 `no-cache`；其他静态资源 SHALL 缓存 1 小时。

#### Scenario: 前端构建资源

- **WHEN** 请求 `_next/static/` 下的文件
- **THEN** 响应缓存 1 年且标记 immutable

#### Scenario: HTML 页面

- **WHEN** 请求 HTML
- **THEN** 响应使用 `no-cache`

### Requirement: 优雅关停预算

HTTP 服务 SHALL 最多用 5 秒收尾。`all` 模式 HTTP 停止后 SHALL 最多再等 worker 20 秒（合计 25 秒），超时主动 abort 并释放租约。`web` 模式只等 HTTP 5 秒。`worker` 模式健康端口最多 1 秒，worker 最多 25 秒。worker 异常退出、panic 或取消 SHALL 使进程以非零码退出。

#### Scenario: 收到 SIGTERM

- **WHEN** 进程收到 SIGTERM 或 SIGINT
- **THEN** 按当前模式在预算内停止 HTTP 与 worker

#### Scenario: worker 异常退出

- **WHEN** `all` 模式 worker 异常结束
- **THEN** 进程以非零码退出，不由 HTTP 单独存活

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

### Requirement: 应用错误映射

应用错误 SHALL 返回 `{"detail":"中文信息"}`，状态码覆盖 400、401、403、404、409、422、429、502、503、500；429 SHALL 带 `Retry-After`。连接池超时、SQLSTATE `40001`、MySQL `1205`/`1213` SHALL 映射为 503「数据库繁忙，请稍后重试」，其他数据库错误映射为 500。

#### Scenario: 数据库锁冲突

- **WHEN** 查询返回 MySQL `1213`
- **THEN** 系统返回 503「数据库繁忙，请稍后重试」

#### Scenario: 限流

- **WHEN** 应用返回 429
- **THEN** 响应包含 `Retry-After`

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
