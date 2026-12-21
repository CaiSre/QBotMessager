# AGENTS.md

本文件面向在本仓库工作的编码代理，目标是在不破坏既有运行假设的前提下完成改动。

- 语言：默认中文；代码、命令、日志与外部原文保留原语言。
- 作用域：根目录约束全仓库；`web/AGENTS.md` 额外约束前端，冲突时以更具体者为准。
- 深入资料：部署与配置见 `README.md`，模块不变量见各文件头部 `//!` 注释，规格驱动变更见 `openspec/`。

## 项目速览

QBotMessager 是插件化的 Webhook → QQ / 微信 iLink 投递服务。外部平台（钉钉、企业微信、飞书、GitHub、RustFS，以及自定义插件）把消息投递到 `/webhook/*`，服务统一解析后按通道配置经 MySQL 队列投递到 QQ 或微信。

- `backend/`：Rust 2024 + Actix Web 4 + sqlx 0.9 + apalis（MySQL 队列），单二进制，AGPL-3.0。
- `web/`：Next.js 16（App Router、`output: "export"`）+ React 19 + Tailwind v4 + shadcn/ui，Bun 构建，产物由后端同服托管。
- 默认 `APP_MODE=all`：一个进程同时提供 HTTP、静态文件、`/api/*`、`/webhook/*` 并运行 worker；也可拆成 `web` + `worker`。

## 仓库地图

| 路径 | 职责 |
|---|---|
| `backend/src/main.rs` | 启动顺序、进程模式、HTTP/worker 监督与关停预算 |
| `backend/src/api/` | `health`、`auth`、`delivery`、`admin`、`webhook`、`qqbot` 路由与处理器 |
| `backend/src/plugins/` | `HookPlugin` 注册表、五个内置插件、自定义插件 |
| `backend/src/adapters/` | 各平台消息 → `UnifiedMessage` |
| `backend/src/services/` | delivery 编排、QQ / 微信 API、告警、队列、频控、运行期设置、邮件等 |
| `backend/src/db/` | 行结构、参数化查询、迁移执行、legacy 回填 |
| `backend/migrations/` | 编译期内嵌的 SQL 迁移 |
| `backend/tests/` | 八组集成测试与公共夹具 |
| `web/app/` | App Router 页面；控制台在 `(console)/` |
| `web/lib/` | `api()`、SWR hooks、类型、step-up、缓存清理 |
| `.github/workflows/` | PR/main 质量门禁与 tag 发布 |

## 常用命令

### 后端（`backend/`）

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --lib --all-features          # 单元测试，无需数据库
cargo test --all-features --no-run       # 编译全部测试
cargo test --all-features                # 单元 + 集成测试，需要 MySQL/MariaDB
```

集成测试按套件独立建库：`admin_it`、`auth_it`、`bootstrap_it`、`delivery_it`、`qqbot_it`、`retention_it`、`webhook_it`、`wechat_it`，对应 `qbot_test_<suite>`。`MYSQL_URL` 只提供服务器与凭据，库名由测试代码替换；连接本地容器时优先使用容器 IP。

```bash
MYSQL_URL='mysql://user:password@<容器IP>:3306/qbot_test_auth' \
  cargo test --test auth_it --all-features
cargo test --lib <name>
cargo test --test webhook_it <name> -- --nocapture
cargo test --test wechat_it --all-features
```

#### 本地集成测试数据库

集成测试不会自动建库，需先准备八个空库：`qbot_test_admin`、`qbot_test_auth`、`qbot_test_bootstrap`、`qbot_test_delivery`、`qbot_test_qqbot`、`qbot_test_retention`、`qbot_test_webhook`、`qbot_test_wechat`。本地可用 podman 或 docker 拉起临时容器，镜像分别使用 `mysql:latest`、`mariadb:latest`。

```bash
# 任选一种引擎，容器名与密码按需替换
podman run -d --name qbot-test-mariadb \
  -e MARIADB_ROOT_PASSWORD='<password>' mariadb:latest

docker run -d --name qbot-test-mysql \
  -e MYSQL_ROOT_PASSWORD='<password>' \
  -e MYSQL_ROOT_HOST='%' mysql:latest
```

待容器就绪后建库，并优先取容器 IP 作为 `MYSQL_URL` 的主机；若 podman 或 docker 环境下无法直连容器 IP，可临时发布端口并改用主机地址。

```bash
IP=$(podman inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' qbot-test-mariadb)
podman exec qbot-test-mariadb mariadb -uroot -p'<password>' -e "
CREATE DATABASE IF NOT EXISTS qbot_test_admin;
CREATE DATABASE IF NOT EXISTS qbot_test_auth;
CREATE DATABASE IF NOT EXISTS qbot_test_bootstrap;
CREATE DATABASE IF NOT EXISTS qbot_test_delivery;
CREATE DATABASE IF NOT EXISTS qbot_test_qqbot;
CREATE DATABASE IF NOT EXISTS qbot_test_retention;
CREATE DATABASE IF NOT EXISTS qbot_test_webhook;
CREATE DATABASE IF NOT EXISTS qbot_test_wechat;"

MYSQL_URL="mysql://root:<password>@${IP}:3306/qbot_test_auth" \
  cargo test --test auth_it --all-features
```

密码含 `@`、`:` 等字符时先做 URL 编码。使用 MySQL 镜像时，把上面的 `podman` 换成 `docker`、客户端命令换成 `mysql`；需要分别验证两种数据库时，重复启动、建库、跑测试即可。测试结束后删除临时容器：

```bash
podman rm -f qbot-test-mariadb
# 或 docker rm -f qbot-test-mysql
```

本地启动（迁移、插件安装、首次引导均自动完成）：

```bash
cd backend
export MYSQL_URL='mysql://user:password@<容器IP>:3306/qbotmessager'
export APP_SECRET_KEY='<Fernet key>'   # 缺失即拒绝启动；本地可 ALLOW_PLAINTEXT_SECRETS=true
export STATIC_DIR=../web/out
export APP_MODE=all                    # all | web | worker
export WORKER_SHARDS=1                 # 1~64
export WORKER_SHARD_INDEX=0            # 可逗号分隔，如 0,2
cargo run
```

### 前端（`web/`）

```bash
bun install
bun run test
bun run typecheck
bun run build     # 静态导出到 web/out
bun run dev       # 仅调试 UI；不代理 /api 与 /webhook
```

联调请先 `bun run build`，再访问 Rust 服务的 3000 端口。

### 容器

```bash
cp .env.example .env   # 至少设置 APP_SECRET_KEY、BOOTSTRAP_OWNER_*、MYSQL_PASSWORD、MYSQL_ROOT_PASSWORD
docker compose up -d --build
```

## 关键不变量

### 启动与进程

- 启动顺序固定：`dotenvy` → tracing → 安装 rustls ring provider → `Config::from_env` → 连接池 → 迁移（命名锁串行化，最长 600s；历史迁移 → legacy 身份迁移 → cleanup 及后续迁移）→（仅 HTTP 模式）安装插件 → 加载运行期设置（HTTP 全量 load，worker 只读 load_readonly）→（仅 HTTP 模式）`bootstrap::run` → 创建 HTTP 客户端 → 队列 → `AppState` → 微信 poller supervisor → 按 `APP_MODE` 启动。
- **rustls provider 必须先于任何 reqwest / lettre 客户端安装**；依赖使用 `rustls-no-provider`，否则首次 TLS 握手会 panic。
- worker 异常退出时进程以非零码退出；`/readyz` 同时检查数据库与 `workers` 心跳，避免“HTTP 还在、队列无人消费”。
- 插件安装与首次引导只在 `all` / `web` 模式执行。
- HTTP 路由顺序：`health` → `auth` → `delivery` → `admin` → `webhook` → `qqbot`，最后是静态资源与 SPA 回退。
- 关停预算：HTTP 最多 5s，`all` 模式下 worker 最多再收尾 20s（合计 25s），与 compose 的 30s `stop_grace_period` 对齐；`worker` 模式只绑回环健康端口，最多等 25s。进程确认 worker 结束或关停预算中止后会执行幂等租约兜底释放；worker 异常退出时不释放租约。

### 配置与密钥

- `backend/src/config.rs`：只保留环境变量边界（数据库连接与凭据、`APP_SECRET_KEY`/`ALLOW_PLAINTEXT_SECRETS`、首次引导所有者 `BOOTSTRAP_OWNER_EMAIL`/`BOOTSTRAP_OWNER_PASSWORD`、`APP_MODE`、分片、端口、静态目录、worker 线程数、连接池、`QQ_ALLOWED_HOSTS`、`RUST_LOG`、`TZ`），启动后不可变；旧 `BOOTSTRAP_ADMIN_*` 不再读取。
- `backend/src/services/runtime_settings.rs`：50 项运行配置存 `system_settings`，按 8 个可编辑分类（站点与访问、网络与反向代理、账号与安全、邮件服务、QQ 推送、微信 iLink、推送队列、数据保留）组织，另有只读「启动与部署」信息由管理端从 `Config` 组装；管理台修改即时生效，敏感项加密入库、缓存保留明文。`APP_NAME`、`COOKIE_NAME`、`TRUST_PROXY`/`TRUSTED_PROXIES`、`PUSH_QUEUE_MAX*` 与 `RETENTION_*` 只由系统设置提供，同名环境变量仅在 HTTP 模式首次启动且库中尚无该项时一次性导入，之后以数据库为准。
- 迁入项均在消费时读取共享运行期设置：代理信任下一请求生效，Cookie 名改名立即生效且旧 Cookie 不再认证，队列上限下一次入队读取快照，数据保留清理首轮立即执行、天数下一轮生效、间隔约 60 秒内按观察时刻重排且不立即补跑；`apply_side_effects` 仍负责重建限流器。
- 拆分 `worker` 收不到 PATCH，每 60s 只读重载（`load_readonly`）并 `apply_side_effects` 重建限流器，不导入环境变量。
- QQ AppSecret、微信机器人 token / iLink 用户 ID / 平台用户 ID / `context_token` / 待补发正文、OAuth Client Secret、SMTP 密码用 Fernet 加密；缺少 `APP_SECRET_KEY` 默认拒绝启动，`ALLOW_PLAINTEXT_SECRETS=true` 只用于本地调试。
- Webhook token 只存 SHA-256 哈希，明文仅在创建/轮换时展示一次。

### Webhook 与插件

- `plugins/mod.rs` 定义 `HookPlugin` 与注册表；五个内置插件在 HTTP 模式启动时安装，`plugins` 表只保存安装/启停状态；自定义插件存 `custom_plugins`，管理端增删改后热重载。
- 主流程只做通用部分：查注册表 → 查启用状态 → 提取 token（路径 > `X-Webhook-Token` > Bearer > 可选 `?token=`）→ 按哈希查通道 → 校验 `Content-Length` 与 `body_limit` → 插件 `verify` → 投递防重放 → `parse` → 渲染 → 读取通道目标快照并生成 delivery/leg/target → 入队或降级。请求体顶层 `openid` / `group_openid` / `wechat_user_id` 已停用，出现时返回 400。
- 自定义插件 ID 为 `custom-{slug}`；仅接受 JSON，`delivery_headers` 按顺序取第一个非空头作为投递 ID，缺失时回退 `X-QBot-Nonce`，`message_rules` 做字段映射；`auth_mode` 为 token-only（默认）或 HMAC 签名；token-only 仅在携带投递 ID 时机会性启用防重放，未携带时放行且不去重；签名模式始终启用防重放；创建时未传 `auth_mode` 则非空 `secret` 推断为签名，否则支持 token-only 的插件默认 token；无显式 `auth_mode` 的旧通道按签名模式处理，缺密钥一律返回 401，需管理员轮换凭据后恢复。
- 平台解析统一在 `adapters/`，插件不重复转换。新增平台 = 一个 `HookPlugin` + 一个 `Adapter` + 在 `plugins::registry()` 注册，主流程无需改动。
- 队列满时 `Reject503` 插件返回 503；`SyncFallback` 插件（GitHub）仅在 `APP_MODE=all` 且通道为 `single` 时同步发送。队列不可用时同样只有 `all + single` 可同步回退；`web`/`worker` 拆分模式与 `failover` 通道一律 503，避免绕过 worker 分片内的频控。历史 `parallel` 通道已停止新投递，在规划阶段返回迁移错误，不会进入同步回退或队列。

### 队列与投递

- apalis-mysql，队列表与业务表同库；入队后广播唤醒，100ms 轮询兜底。
- 单分片队列名 `push`；多分片按投递账号稳定身份映射到 `push-{shards}-{shard}`，最多 64 片。QQ 身份为 `qq:{host}:{appid}`，微信身份为 `wechat_ilink:{ilink_bot_id}`；同一投递账号只由一个 worker 分片消费。
- worker 并发 8、任务超时 180s、失败重试 2 次（固定 5s）、入队 900s 未执行即丢弃；启动时回收崩溃残留。
- 队列任务是 `DeliveryLegJob`；启动时检测旧 `PushJob` 活跃任务并拒绝启动，升级窗口必须先用旧 worker 排空。
- 幂等两层：`jobs.idempotency_key` 去重；target 发送成功后写 `sent_guards`（`{delivery_id}:{leg_id}:{target_id}`，TTL 900s）。同步回退另用 `delivery:{sha256(channel_id:delivery_id)}` 抢占投递权。
- `services/delivery/runner.rs` 是 worker 侧 leg 执行入口，执行前重载账号与目标快照；`services/push.rs` 是同步回退与 worker 共用的 QQ / 微信发送适配。任一 target 可重试就整体重排，已成功 target 由 guard 跳过。
- `failover` 只在主 provider 失败且逻辑接收人具备备用侧绑定时生成备用 leg；历史 `parallel` 通道仅保留历史 delivery 的只读聚合展示，停止新投递并要求显式迁移为 `single` 或 `failover`。

### 数据库

- `sqlx::migrate!` 编译期内嵌，启动自动执行；记录表是 `_qbot_migrations`，不要与 apalis 的 `_sqlx_migrations` 合并。
- legacy 回填位于 `backend/src/db/backfill.rs`，只在升级窗口把 `bot_profiles` / `channels` 映射到投递账号、接收人、绑定、destination 与 target；回填失败必须中止启动。`push_logs` 兼容投影已删除，由 cleanup 后的独立迁移删表；旧 `qq_bind_sessions` 在 legacy 迁移中读取后全部丢弃并统计。
- MySQL 与 MariaDB 差异集中在初始迁移的用户名唯一索引；`db/mod.rs` 在 MariaDB 下改写为生成列 + 唯一索引，并用断言防止文本漂移。**不要重排/改格式初始迁移 SQL**。
- 查询集中在 `db/queries/` 目录（`mod.rs` 放公共分页/匹配 helper 与 `pub mod` 声明，各领域在同目录独立文件）：`?` 绑定、动态过滤用 `QueryBuilder`、对 `Executor` 泛型以支持事务。
- 分页统一用 `normalize_pagination`（默认 20，上限 200）。

### 认证、权限与错误

- 会话 Cookie + PBKDF2 + OAuth2 授权码 + WebAuthn；角色为 `owner` / `admin` / `user`，全系统最多一位 `owner`（生成列 + 唯一索引 `uq_users_single_owner` 兜底）。鉴权先要求账号 `active`，再校验角色；失败文案分别为「账号已停用」「仅管理员可操作」「仅所有者可操作」。
- 首次引导只读取 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD`：已有活跃 owner 跳过；无活跃 owner 时同邮箱停用 owner 只能密码匹配恢复且不创建第二个 owner；无 owner 行时创建或提升/恢复同邮箱账号；`BootstrapSummary` 字段为 `owner_created` / `owner_promoted`。存量迁移把启用 `super_admin` 中 `id` 最小者转 `owner`，其余 `super_admin`（含停用）转 `admin`，无启用超管不产生 owner。
- 普通用户按 `owner_user_id` 隔离；`admin` 与 `owner` 查看/操作全站投递数据，统计 scope 分别为 `all` / `mine`；判断统一用 `users::is_admin_or_owner`，越权资源返回 404。
- 用户级路由挂 `require_user_mw`；`/api/admin/*` 共用资源（plugins、custom-plugins、audit、users、invites、alerts）挂 `require_admin_step_up_mw`，所有者专属资源（settings、oauth-providers、owner/transfer）挂 `require_owner_step_up_mw`；GET/HEAD 只校验角色，写操作要求 10 分钟内 step-up。
- 用户管理规则：任何账号提交自身 `role`/`status` 返回 400；管理员对任意用户提交 `role`（即使相同）返回 403「仅所有者可任免管理员」，不能修改管理员/所有者名称或状态（403「仅所有者可修改管理员账号」）；`role: "owner"` 一律 400「所有者只能通过转让产生」。所有权只能由 owner 通过 `POST /api/admin/owner/transfer` 转让给活跃 admin，事务内先降旧 owner 为 admin 再提升目标并写 `owner.transfer` 审计，角色下一请求实时生效。
- 删除用户规则：`DELETE /api/admin/users/{user_id}` 挂 `require_admin_step_up_mw`；管理员仅可删除启用或停用的普通用户，所有者可删除管理员与普通用户；不能删除自己（400「不能删除自己的账号」），管理员删除管理员或所有者返回 403「仅所有者可删除管理员账号」，`owner` 不可直接删除（须先经 `POST /api/admin/owner/transfer` 转让所有权后由新所有者按管理员删除或保留），目标不存在返回 404「用户不存在」。事务内用 `find_by_id_for_update` 锁目标行；目标仍拥有任一 `channels`/`delivery_accounts`/`recipients` 时返回 409 列出类型与数量，不修改数据。删除为硬删除：先清理 `jobs` 中 `job_type LIKE 'push%'`、负载 `$.delivery_id` 属于目标 `deliveries` 且状态为 `Pending`/`Queued`/`Done`/`Failed`/`Killed` 的行（`jobs` 表不存在时跳过，`Running` 保留）；删除目标 `deliveries` 并级联 legs/targets/notices/outbox，兜底按 `owner_user_id` 删除 `delivery_legs` 与 `delivery_notices`（含 `delivery_id IS NULL` 纯提醒）；删除 `sessions`、`auth_identities`、`webauthn_credentials`、`wechat_login_sessions`（`owner_user_id`）、`recipient_bind_sessions`（`created_by`）与 `admin_audit_logs`（`actor_user_id = 目标`）；`invite_codes.created_by` 置 NULL 保留邀请码可用可管理；`custom_plugins.created_by` 改归执行删除的操作者；最后删除 `users` 行。提交后 best-effort 写 `user.delete` 审计（`target_type="user"`、detail 为 `email`/`name`/`role`/`status` 快照），失败不阻断；被删邮箱与用户名释放可重新邀请注册，既有会话 token 立即失效。
- 系统告警邮件收件人为状态 `active` 且有邮箱的 `owner` 与 `admin`。`deployment.bootstrap_owner_configured` 替代旧字段。
- 用户级接口为 `/api/delivery-accounts`、`/api/wechat-login-sessions`、`/api/recipients`、`/api/deliveries`、`/api/channels`、`GET /api/plugins`、`GET /api/stats`；`/api/bot-profiles` 与 `/api/logs` 已移除，请求按未匹配 `/api/*` 返回 404；`/api/stats` 业务指标来自 delivery、运维指标来自 leg/target。
- 管理写操作、OAuth 绑定/解绑、Passkey 注册/删除、无密码账号设置首个密码等要求 10 分钟内 step-up；改密/换邮箱用当前密码校验。
- OAuth 邀请码先由 `POST /api/auth/oauth/{provider_key}/prepare` 写入短时 HttpOnly Cookie，`/start` 消费后清除，不放在 URL。
- 认证与管理 API 错误统一 `{"detail": "<中文信息>"}`；前端 `detailOf()` 依赖该结构。Webhook 响应由插件决定。

### 前端

- 静态导出：不能用 Next 的 headers/rewrites/服务端 API；数据请求由浏览器走 `/api/*`，推送调试页直接 POST `/webhook/{plugin}`。安全头与按页面内联脚本哈希生成的 CSP 由 `backend/src/web.rs` 注入。
- 控制台页面全部是客户端组件；`(console)/layout.tsx` 通过 `/api/auth/me` 做登录重定向与角色菜单：管理员与所有者显示插件/用户/审计，系统设置仅所有者可见；非所有者访问系统设置显示「仅所有者可访问」且不请求设置接口。角色标签为「所有者/管理员/普通用户」，helper 为 `isOwner` / `isAdminOrOwner`。
- 统一用 `lib/api.ts` 的 `api<T>()`（`credentials: "include"`、`no-store`、`ApiError`）；列表用 `lib/hooks.ts` 的 `useApi`（SWR）；类型放 `lib/types.ts`。
- 控制台主导航为概览、投递中心、推送调试、投递记录、安全设置、个人中心；投递中心包含投递账号、逻辑接收人与 Webhook 通道三个 Tab。
- 登录/登出调用 `clearApiCache()`；敏感操作 403 走 `withStepUp`（验证后只重试一次）。
- Next.js 16 有破坏性变更：写前端代码前读 `web/node_modules/next/dist/docs/`；`web/AGENTS.md` 的 `nextjs-agent-rules` 块由 `next dev` 维护，保留不要删。

## 改动约定

- 只改任务点名的文件、符号与行为；经调用链或数据契约证明必要的关联代码才一起改。
- 沿用现有架构与抽象；不要为当前需求之外的场景预抽象，不要恢复已删除的占位类型或重复常量。
- 代码注释、提交说明、面向用户的文案用中文；标识符、日志字段保留原语言。注释只解释意图、约束与取舍。
- 改动模块前读文件头部 `//!` 注释；新增结构放所属模块，复用现有常量。
- 列表响应与查询参数遵循 `db/queries/` 的分页约定，不另造格式。
- 不引入 Node/Redis 等额外运行时依赖；设计目标是单进程、单二进制、队列表与业务表同库。
- 不弱化测试、不忽略异常、不关闭检查来让验证通过；不顺手改格式、命名、依赖、CI 或文档。

## 验证

- 纯文档改动：无需跑代码检查，人工通读 diff。
- 后端逻辑：先跑相关单元测试；涉及数据库、迁移、鉴权或队列时再跑对应集成套件。
- 后端公共改动：`cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- 前端：`bun run test`、`bun run typecheck`；改构建或路由时再 `bun run build`。
- 无法运行验证时，说明原因、未覆盖范围与剩余风险；静态检查不替代真实运行。

## CI 与发布

- `.github/workflows/ci.yml`：`changes` 按 diff 判定范围，并识别只修改版本号的 `chore(release)` 提交；`backend-audit`、`backend-check`（fmt/clippy/单测）、`backend-it`（MySQL 8.4 + MariaDB 11.8，八个套件全部执行）、`frontend` 并行；`quality-gate` 聚合，`ci-gate` 是 required check。
- release-only 提交（提交说明、文件集合、diff 内容与版本号一致性全部匹配）跳过后端与前端重检查；`quality-gate` 快速通过，`image-build` 仍必须成功。main / dispatch 提交在 `quality-gate` 后构建并直接发布 `main`，默认分支额外发布 `latest`，同时把 digest 与 commit SHA 写入保留 90 天的 `image-metadata` artifact；不再生成 `sha-*` 镜像标签。
- release-only 提交的镜像构建成功后，`release-tag` 创建 `v<version>` annotated Git tag 并通过 `workflow_dispatch` 触发发布 workflow。PR 在 `changes` 判定 `image=true` 时跑 `image-pr`；该判定覆盖镜像与构建输入、workflow 文件以及未知非文档路径兜底。
- `.github/workflows/release.yml` 处理 `vX.Y.Z` 与 `vX.Y.Z-prerelease` tag：先确认 tag commit 在 main 且其 main CI 成功，再按成功 CI run ID 下载 `image-metadata` artifact，校验 commit 后用 digest 晋升版本镜像，不重新构建；预发布只打完整版本标签，不移动 minor 标签。
- `.github/workflows/package-cleanup.yml` 仅手动触发且默认 dry-run；只允许删除超过 artifact 保留期、无 tag 且未被任何现有 tag manifest 引用的历史 untagged 版本，实际删除需要 `PACKAGE_CLEANUP_TOKEN` 与确认输入。
- `backend/.cargo/audit.toml` 的两条 advisory 是有说明的显式豁免，不要无故删除。
- 发版时同步更新 `backend/Cargo.toml`、`backend/Cargo.lock` 与 `web/package.json` 的版本号；改完 `Cargo.toml` 后运行一次 `cargo check`（不要加 `--locked`）刷新锁文件。

## 已知限制

- QQ 频控、QQ token 缓存、微信账号状态、限流器、投递防重放都是进程内状态；水平扩容前必须先重新设计。`all` 模式只能单副本。
- 拆分部署时各 worker 的 `WORKER_SHARDS` 必须一致，`WORKER_SHARD_INDEX` 必须全覆盖且不重叠。
- GitHub webhook 不自动重投；拆分模式下队列不可用会返回 503，需要人工 redeliver。
