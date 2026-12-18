# Proposal

## Why

除数据库账号密码和密钥外，仍有多个非敏感运行配置散落在环境变量中（应用名、Cookie 名、反向代理信任、推送队列上限、数据保留策略），修改必须改 `.env` 并重建容器，且同类配置在环境变量与系统设置之间割裂。同时，系统设置页已按两列卡片平铺 34 项设置，迁入后接近 50 项，缺少分类导航、搜索、来源提示与按组保存，难以查找和避免误改。现在需要收拢配置边界并重做设置页交互。

## What Changes

- 将 16 项非敏感环境变量迁入 `system_settings`：`APP_NAME`、`COOKIE_NAME`、`TRUST_PROXY`、`TRUSTED_PROXIES`、`PUSH_QUEUE_MAX`、`PUSH_QUEUE_MAX_PER_USER` 与 10 项 `RETENTION_*`；同名环境变量仅在 HTTP 模式首次启动且库中缺少该 key 时一次性导入，非法值告警忽略，之后以数据库为准。
- 明确保留在环境变量的项：数据库连接与凭据、`APP_SECRET_KEY` / `ALLOW_PLAINTEXT_SECRETS`、首次引导超管凭据、进程与部署拓扑（`APP_MODE`、分片、`PORT`、`WORKER_HEALTH_BIND`、`STATIC_DIR`、`WORKERS` 及 compose 项）、数据库连接池参数、`QQ_ALLOWED_HOSTS` 出站白名单、`RUST_LOG` / `TZ`。
- 系统设置目录从 34 项扩展到 50 项，调整为 8 个可编辑分类（站点与访问、网络与反向代理、账号与安全、邮件服务、QQ 推送、微信 iLink、推送队列、数据保留）加 1 个只读「启动与部署」分类；新增设置项元数据小节、来源/已自定义/未保存状态与只读启动配置信息。
- 迁入项保存后立即生效：反向代理信任按请求生效，推送队列上限按入队读取，Cookie 名修改后旧 Cookie 失效并强制重新登录，数据保留天数下一轮清理生效、间隔在约 60 秒内重新排期；拆分 worker 在现有 60 秒只读重载内采用新值。
- 新增校验：`APP_NAME` 非空且最多 64 字符；`COOKIE_NAME` 为 1~64 位 RFC 6265 token 且禁止 `__Host-`/`__Secure-` 前缀；`TRUST_PROXY=false` 允许保留但不启用 `TRUSTED_PROXIES`，仅校验 CIDR；队列上限均 ≥ 1 且单用户上限不大于总上限；保留天数与间隔沿用现有范围。
- `APP_NAME` 真正用于前端可见品牌：通过公开只读接口（扩展 `/api/auth/providers` 返回 `app_name`）驱动浏览器标题、登录页、控制台侧栏、兜底页标题与调试页默认文案，未加载时回退 `QBotMessager`。
- 重做系统设置页面：左侧分类导航（窄屏顶部横向滚动）一次展示一个分类，URL 记住当前分类；按分类保存且仅提交变更字段，接入 step-up，切换分类/离开前提示未保存改动；本地校验字段级提示 + 服务端 400 `detail` 就近展示；跨分类搜索并跳转高亮；非敏感项支持「恢复默认」；沿用现有设计语言，改为分区表单与小节标题。
- 更新 `.env.example`、`README.md`、`AGENTS.md`、`docker-compose.yml` 注释与相关 OpenSpec 主规格，并补齐单元与集成测试。不新增数据库迁移，继续复用 `system_settings` 表与统一错误契约 `{"detail":"中文信息"}`。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `runtime-settings`: 设置目录扩展到 50 项、新分组与小节、新校验与一次性环境变量导入、立即生效语义、只读启动配置信息与管理端响应变化。
- `service-runtime`: 环境变量边界收窄（迁入项不再由 `Config` 从环境变量解析）、代理信任改由运行期设置提供及关闭时保留代理列表的新语义。
- `data-retention`: 保留窗口与清理间隔改由系统设置提供，修改后按运行期设置重新排期与生效。
- `push-queue`: 全局与单用户积压上限改由系统设置提供并即时生效，新增两项正数与大小关系校验。
- `account-auth`: `/api/auth/providers` 返回 `app_name`；会话 Cookie 名由系统设置控制、增加命名校验与改名后现有会话失效语义。
- `frontend-console`: 系统设置页改为分类导航、按分类保存、搜索、来源徽标、恢复默认与只读启动配置；前端品牌文案改为运行时读取 `app_name`。

## Impact

- 后端：`backend/src/config.rs`、`services/runtime_settings.rs`、`api/admin/settings.rs`、`api/auth.rs`、`state.rs`、`auth/sessions.rs`、`services/queue.rs`、`services/retention.rs`、`worker.rs`、`main.rs` 及受影响测试与夹具。
- 前端：`web/app/(console)/settings/page.tsx`、`web/app/(console)/layout.tsx`、登录/兜底/调试页面、`web/lib/types.ts` 及新增设置页组件/hooks。
- 接口：`GET/PATCH /api/admin/settings` 增加新设置项、分组/小节与只读启动配置信息；`GET /api/auth/providers` 增加 `app_name`；错误响应仍为 `{"detail": "..."}`。
- 文档：`.env.example`、`README.md`、`AGENTS.md`、`docker-compose.yml` 注释、`openspec/specs/` 相关主规格。
- 无新依赖、无新表结构迁移；已有部署通过一次性环境变量导入兼容旧配置。