# Design

## Context

当前 `Config`（`backend/src/config.rs`）同时承载两类东西：必须在连接数据库前确定的环境变量（数据库地址、主密钥、运行模式、分片、端口、静态目录、连接池、引导管理员、`QQ_ALLOWED_HOSTS`）和可以数据库持久化的非敏感配置（`APP_NAME`、`COOKIE_NAME`、`TRUST_PROXY`/`TRUSTED_PROXIES`、`PUSH_QUEUE_MAX*`、`RETENTION_*`）。后者被迫和前者一样通过 `.env` 修改并重建容器。

`runtime_settings.rs` 已有 34 项 `system_settings` 配置、一次性环境变量导入、敏感项加密、PATCH 事务持久化与 worker 60 秒只读重载机制；设置页（`web/app/(console)/settings/page.tsx`）目前把全部分组平铺成两列卡片，并一次性 PATCH 所有字段。本次设计和规格见 `proposal.md` 与 `specs/`。

## Goals / Non-Goals

**Goals:**

- 让可迁移的非敏感运行配置只从数据库系统设置读取，同时兼容旧 `.env` 的一次性导入。
- 保持环境变量只承担启动前依赖、凭据与部署级安全边界。
- 让迁入项在 `all`/`web` 下保存即生效，在拆分 `worker` 下沿用 60 秒只读重载语义。
- 设置页按信息架构重做，支持分类导航、按分类保存、搜索、来源提示与只读启动信息。

**Non-Goals:**

- 不把数据库连接串/凭据、`APP_SECRET_KEY`、`ALLOW_PLAINTEXT_SECRETS`、引导超管凭据、进程/分片/端口/静态目录/worker 线程数、连接池参数与 `QQ_ALLOWED_HOSTS` 放入数据库或管理台可编辑。
- 不新增数据库表结构或迁移；不改变统一错误响应 `{"detail":"中文信息"}`。
- 不实现字段级服务端结构化错误；不引入新的前端依赖或运行时。
- 不改变 `QQ_ALLOWED_HOSTS` 对 `qq_host` 与 QQ 投递账号的主机白名单校验规则。

## Decisions

### 1. 收窄 `Config`，其余进入 `RuntimeSettings`

`Config` 只保留环境变量边界内的字段：`mysql_url`、`app_secret_key`、`app_mode`、`worker_shards`、`worker_shard_indices`、`static_dir`、`http_port`、`worker_health_addr`、`actix_workers`、`bootstrap_admin_email/password`、`qq_allowed_hosts`、`db_pool_size`、`db_max_overflow`、`db_pool_timeout`。移除 `app_name`、`cookie_name`、`trust_proxy`、`trusted_proxies`、`push_queue_max*` 与 `retention` 字段及对应的 `parse_*` 环境变量解析。

`RuntimeSettings::CATALOG` 扩展为 50 项：`SettingSpec` 增加 `section: &'static str`（无小节为空串），分组常量调整为 8 个可编辑分组（站点与访问、网络与反向代理、账号与安全、邮件服务、QQ 推送、微信 iLink、推送队列、数据保留），目录顺序即分组、小节与字段展示顺序。`SettingItem`/管理端响应增加 `section` 字段。`RetentionPolicy` 保留现有默认值与解析辅助，但由 `RuntimeSettings` 的 `retention_*` 值构造，不再在 `Config::from_env` 中读取。

替代方案是保留 `Config` 字段并把设置页当作 `Config` 的镜像缓存；这会形成两份真相且无法支持保存后生效，不采用。

### 2. 迁入项的默认值、校验与一次性导入

新增/迁移项定义：

| key | 类型 | 默认 | 约束 |
|---|---|---|---|
| `app_name` | str | `QBotMessager` | 最长 64，去除首尾空白后非空 |
| `cookie_name` | str | `sid` | 1..64 位 RFC 6265 token 字符，禁止 `__Host-`/`__Secure-` 前缀 |
| `trust_proxy` | bool | `false` | 无 |
| `trusted_proxies` | str | `""` | 逗号分隔的 IP/CIDR 列表，最长 2048；空合法 |
| `push_queue_max` | int | `200` | 1..1000000 |
| `push_queue_max_per_user` | int | `20` | 1..1000000，且不大于 `push_queue_max` |
| `retention_sessions_days` | int | `30` | 0..36500 |
| `retention_email_codes_days` | int | `7` | 0..36500 |
| `retention_email_guards_days` | int | `7` | 0..36500 |
| `retention_audit_days` | int | `180` | 0..36500 |
| `retention_push_logs_days` | int | `90` | 0..36500 |
| `retention_push_preview_days` | int | `7` | 0..36500 |
| `retention_delivery_notice_days` | int | `30` | 0..36500 |
| `retention_system_alert_days` | int | `30` | 0..36500 |
| `retention_wechat_pending_days` | int | `7` | 0..36500 |
| `retention_interval_hours` | int | `24` | 1..8760 |

- 复用 `IpCidr::parse` 校验 `trusted_proxies`，保存时规范化为去空白后逗号连接的列表；`trust_proxy=false` 时不要求列表为空，仅作为未生效配置保留；`trust_proxy=true` 且列表为空时使用现有回环 + 常见私网默认列表（抽为共享函数，避免环境变量与系统设置两套默认值）。
- `PATCH` 校验在 `validate` 内增加语义检查：`app_name`、`cookie_name`、`trusted_proxies`、队列上下限与保留范围；队列两个上限与现有 `wechat_context_token_*` 一样做跨字段联合校验（只提交其中一项时与当前缓存值比较）。失败返回 400 中文 `detail`，不写入数据库。
- 环境变量一次性导入仍由 HTTP 模式启动的 `load` 执行，`load_readonly` 不导入。导入前用与 PATCH 相同的语义校验（`coerce_text` 负责类型/范围，新增语义钩子负责 `cookie_name`、`trusted_proxies`、`app_name`、队列关系等）；非法单值告警忽略。队列两项在候选值与已有库值合并后若仍不满足大小关系，告警并忽略环境变量候选、退回默认值，避免写入非法组合。数据库加载后同样校验队列关系，非法时两项回退默认值并保持来源 `database`。
- 旧环境变量名恰好是新 key 的大写形式，无需别名映射。

### 3. 迁入项的运行期读取与立即生效

不新增独立的“重启生效”配置；所有消费者改为读取当前 `RuntimeSettings` 缓存，而不是启动时复制的 `Config`：

- **反向代理信任**：`AppState::client_ip`/`trusted_proxy`/`forwarded_https` 从 `state.settings()` 读取 `trust_proxy` 与 `trusted_proxies`，在请求内完成 CIDR 解析/匹配（列表很短；解析结果可缓存在 `RuntimeSettings` 中随加载/应用刷新）。默认列表与 `trust_proxy=false` 语义与旧实现一致。
- **队列上限**：`PushQueue` 不再持有固定上限；入队在 `dispatch_leg` 等调用点先从 `state.settings()` 取快照（持锁只做值拷贝，释放后再 await），把 `(push_queue_max, push_queue_max_per_user)` 传给入队检查；测试直接构造 `PushQueue` 时显式传入上限或使用辅助默认值。`all`/`web` 保存后立即生效；拆分 worker 的补派任务使用其 60 秒重载后的值。
- **Cookie 名**：`auth/sessions.rs` 的 Cookie 构造/读取/清理辅助改为接收解析后的 Cookie 名（由调用方从 `state.settings().cookie_name()` 取值）或接收 `&RuntimeSettings`；不再依赖 `Config.cookie_name`。HTTPS 下统一追加 `__Host-` 前缀，读取只认当前规范名。修改后旧名称 Cookie 不再通过认证，下一次请求返回 401。
- **数据保留**：`worker::spawn_retention` 启动的监督循环改为从共享 `RuntimeSettings` 读取保留策略。调度采用最长约 30 秒的轮询检查“当前间隔/到期时间”：启动后首个清理立即执行；每次清理完成以下次到期时间 = 当前时间 + 当前间隔；发现 `retention_interval_hours` 变更时从观察时刻重新计算下次到期时间（不补跑一次清理）；每轮清理读取当时的 9 项天数。`retention::cleanup_once` 保持纯函数，便于现有 `retention_it` 测试。拆分 worker 在 60 秒只读重载后自然采用新值。
- **应用名称**：`GET /api/auth/providers` 增加 `app_name`（`settings.app_name()`），启动日志仍输出应用名；前端运行时读取公开元数据。
- `apply_side_effects` 继续负责频控器重建；新增设置不需要额外重建进程内对象，因为它们都在使用时从缓存读取。`worker::refresh_runtime_settings` 的克隆-加载-副作用-写锁替换流程保持，保证 60 秒内采用新值。

### 4. 管理端响应增加只读启动配置

`settings_payload` 保持现有 `register_enabled`、`register_enabled_source`、`env_default`、`groups`（每项增加 `section`），并新增只读 `deployment` 对象：

- 运行值：`app_mode`、`worker_shards`、`worker_shard_indices`、`http_port`、`worker_health_bind`、`actix_workers`、`static_dir`、`db_pool_size`、`db_max_overflow`、`db_pool_timeout`、`qq_allowed_hosts`
- 配置状态：`mysql_configured`（连接串非空）、`app_secret_key_configured`、`plaintext_secrets`（无主密钥且允许明文时为 true）、`bootstrap_admin_configured`（邮箱与密码同时非空）

`deployment` 绝不包含 `mysql_url`、`app_secret_key`、引导邮箱/密码原文。`PATCH /api/admin/settings` 仍只接受目录内的 key，`deployment` 与任何环境变量专属项都不可提交。

### 5. 前端设置页结构

- 在 `web/lib` 提取纯函数与类型：分类 slug 与顺序、字段默认/草稿表示转换（数字与开关统一为可编辑草稿）、脏字段 diff、本地校验（必填、数值范围、字符串长度、Cookie 名格式）、跨分类搜索、徽标状态计算；供页面与 `bun test` 单元测试复用。
- 页面使用现有 shadcn/ui 组件与设计 token：左侧分类导航（`lg` 以上纵向，窄屏横向滚动），右侧当前分类表单；分类切换写入 URL hash（稳定英文 slug），初始化读取 hash，`hashchange` 同步；分类内用小节标题和分隔线组织字段，不再每字段套一张独立卡片。
- 草稿按分类保存：`draft` 与 `saved` 对比得到脏字段；保存按钮仅在有改动时可用，只 PATCH 当前分类脏字段，并复用 `withStepUp`；成功后用响应更新 `settings.setData` 并重置基线。切换分类、点击搜索结果或 `beforeunload` 时若有未保存改动，用现有对话框组件（`alert-dialog`/`dialog`）确认留下或放弃；放弃时重置该分类草稿。
- 字段旁仅显示例外徽标：`source === "environment"` 显示「来自环境变量」；当前已保存值不等于默认值显示「已自定义」；草稿偏离已保存值显示未保存提示，分类导航显示小圆点。默认项不显示徽标。
- 本地校验错误显示在字段下方并阻止发送；服务端 400 `detail` 显示在分类标题/保存操作区附近，保留草稿。
- 搜索框非空时跨 8 个可编辑分类平铺匹配项（名称、key、说明）并带分类名标签；点击结果清空搜索、切换分类、滚动到字段并短时高亮；切换前遵守未保存确认。
- 非敏感项显示「恢复默认」，仅把草稿改成该字段 `default` 的表示值，不自动保存；`secret` 项不显示，仍以留空表示不修改。
- 「启动与部署」分类只读渲染 `deployment`：字段使用中文标签，配置状态显示「已配置/未配置」，明文模式显示「明文模式」，列表以标签或逗号展示；不渲染保存按钮。页面底部原「仍由环境变量提供」提示可由该分类的信息承担。

### 6. 应用名称品牌化

- 后端 `GET /api/auth/providers` 的响应增加 `app_name`（当前运行期设置的字符串），保持公开只读。
- 前端新增共享 hook（如 `useAppName`），基于 `useApi<AuthMeta>("/api/auth/providers")` 读取 `app_name`，请求未完成或失败时回退 `QBotMessager`。在根布局增加客户端组件同步 `document.title`（保留静态 `metadata.title` 作为初始回退）；登录页、控制台侧栏、OAuth 失败/错误/兜底页与调试页默认文案改用该值。设置页保存 `app_name` 后，刷新或重新获取公开元数据即可看到新名称（不清空全站 SWR 缓存）。

### 7. 错误响应与校验边界

不扩展 `AppError` 响应结构；前端本地校验负责常见输入错误定位到字段，服务端保留权威语义校验（如 CIDR、Cookie 名、队列上限关系、`qq_host` 白名单）并在保存区展示 `detail`。这样可以避免改动全局错误映射、现有 `api()` 与大量集成测试契约。

## Risks / Trade-offs

- **[Cookie 改名导致全员掉线]** → 字段描述明确警告，UI 在保存前提示；服务端严格校验名称，旧 Cookie 不再被读取，用户重新登录即可。
- **[环境变量与数据库双轨残留]** → 仅首次缺少 key 时导入一次，之后环境变量彻底被忽略；`.env.example`、`README.md` 与设置页只读区说明边界。
- **[TRUST_PROXY 组合放宽的行为变化]** → 旧环境变量 `TRUST_PROXY=false` + 非空 `TRUSTED_PROXIES` 不再启动失败，导入为未生效并告警；更新规格与测试覆盖。
- **[保留间隔轮询最多延迟约 60 秒]** → 调度按不超过 30 秒的轮询检查到期时间；修改间隔从观察时刻重算下次清理，不意外立即大批删除。
- **[动态读取运行期设置与锁竞争]** → 每次从 `RuntimeSettings` 只复制所需字段（字符串/数值）后再 await；不跨异步等待持读锁。
- **[APP_NAME 过长影响布局]** → 校验 64 字符上限，侧栏标题使用截断/换行策略；前端公开元数据失败时回退默认名。
- **[只读启动信息泄露敏感值]** → 响应只返回白名单非敏感运行值与布尔配置状态；测试断言响应中不出现连接串、密钥或引导邮箱/密码。
- **[旧版本回滚]** → 新版本把迁入值保存在数据库；回滚到旧二进制会重新读取旧环境变量，若已从 `.env` 删除需恢复对应变量。迁移说明中提示保留 `.env` 的迁移项直到确认稳定。

## Migration Plan

1. 无数据库结构迁移；升级并在 HTTP 模式首次启动时自动把仍存在且库中缺失的旧环境变量导入 `system_settings`（来源 `environment`），已有数据库值保持不变。
2. 升级后登录控制台检查系统设置各分类，确认导入值正确；之后可从 `.env` 删除已迁入变量（保留数据库/密钥、引导管理员、拓扑、连接池、`QQ_ALLOWED_HOSTS`、日志/时区）。
3. 拆分部署需同时升级 web 与 worker 二进制；worker 启动只读加载，随后每 60 秒同步设置。
4. 回滚前若旧版仍依赖 `.env`，需恢复对应变量；`trusted_proxies` 在旧版 `TRUST_PROXY=false` 下非空会导致旧版拒绝启动，回滚时按旧版规则清理该组合。新数据库表结构未变，无需数据回滚。