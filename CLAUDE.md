# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 项目概览

QBotMessager 是插件化的 Webhook → QQ 机器人推送服务：外部平台（钉钉 / 企业微信 / 飞书 / GitHub / RustFS）以入站插件接入，消息经统一转换后推送到 QQ。仓库分两部分：

- `backend/`：Rust 2024 + Actix Web 4 + sqlx 0.9 + apalis（MySQL 队列），单二进制。
- `web/`：Next.js 16（App Router、`output: "export"` 静态导出）+ React 19 + Tailwind v4 + shadcn/ui，用 Bun 构建。

运行时由 `APP_MODE` 决定：`all`（默认，单进程同时托管静态产物、`/api/*`、`/webhook/*` 并运行 worker）、`web`（仅 HTTP）、`worker`（仅消费队列，不绑定业务 HTTP 端口，但绑定回环健康端口）。HTTP 与 worker 都可按 `WORKER_SHARDS`（1~64）分片，分片键是 `bot_host + bot_appid`，同一机器人只由一个 worker 分片消费，因此 QQ 频控、token 缓存与限流器仍是进程内状态。`all` 模式要求单副本；拆分部署时各 worker 的 `WORKER_SHARDS` 必须一致，`WORKER_SHARD_INDEX` 需全覆盖且不重叠。水平扩容前仍必须先重新设计这些进程内状态。项目使用 AGPL-3.0。

## 常用命令

### 后端（在 `backend/` 下）

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --lib --all-features          # 单元测试，不需要数据库
cargo test --all-features --no-run       # 只编译集成测试
cargo test --all-features                # 单元 + 全部集成测试，需要 MySQL
```

集成测试按套件拆分（`auth_it`、`admin_it`、`webhook_it`、`bootstrap_it`、`retention_it`）。每个套件固定使用自己的库名 `qbot_test_<suite>`；`MYSQL_URL` 只提供服务器与凭据，库名由测试代码替换。本地连接测试容器时使用 `<容器IP>:3306`。运行单个套件：

```bash
MYSQL_URL='mysql://user:password@<容器IP>:3306/qbot_test_auth' \
  cargo test --test auth_it --all-features
```

单个测试：`cargo test --lib <name>` 或 `cargo test --test webhook_it <name> -- --nocapture`。

本地启动后端（迁移、内置插件安装、引导都在启动时自动完成）：

```bash
cd backend
export MYSQL_URL='mysql://user:password@<容器IP>:3306/qbotmessager'
export APP_SECRET_KEY='<Fernet key>'      # 缺少时拒绝启动；本地可用 ALLOW_PLAINTEXT_SECRETS=true
export STATIC_DIR=../web/out
export APP_MODE=all                       # all / web / worker
export WORKER_SHARDS=1                    # 1~64
export WORKER_SHARD_INDEX=0               # 可逗号分隔多个，如 0,2
cargo run
```

### 前端（在 `web/` 下）

```bash
bun install
bun run typecheck
bun run build          # 静态导出到 web/out，由 Rust 同服托管
bun run dev            # 仅调试界面；不反代 /api 与 /webhook，联调需 build 后访问 Rust 的 3000 端口
```

### 整体 / 镜像

```bash
cp .env.example .env   # 至少设置 APP_SECRET_KEY、BOOTSTRAP_ADMIN_*、MYSQL_PASSWORD、MYSQL_ROOT_PASSWORD
docker compose up -d --build
```

Dockerfile 是多阶段构建：Bun 构建 `web/out` → Rust musl 静态二进制 → Alpine 运行时。运行时只读、无 Node/Python/Redis。

## 架构

### 启动与进程模型（`backend/src/main.rs`）

启动顺序固定：`dotenvy` → tracing → 安装 rustls ring provider → `Config::from_env` → MySQL 连接池 → `db::run_migrations` →（仅 HTTP 模式）`plugins::install_builtins` / `install_custom` → 加载 `RuntimeSettings` →（仅 HTTP 模式）`bootstrap::run` → 建 `PushQueue` → `AppState` → 按 `APP_MODE` 启动 → 绑定 HTTP 和/或启动 worker。

关键约束：

- **rustls provider 必须先于任何 reqwest / lettre 客户端安装**，否则首次 TLS 握手运行期 panic（依赖使用 `rustls-no-provider`）。
- worker 异常退出时进程以非零码退出（交给容器重启），避免「HTTP 还在、队列无人消费」的半死状态。`/readyz` 也会检查 `workers` 表心跳。
- 插件安装与首次引导只在 `all` / `web` 模式执行，避免多个 worker 进程重复执行。
- HTTP 路由注册顺序：`health` → `auth` → `admin` → `webhook`，最后由 `web::default_service` 做静态资源与 SPA 回退。`admin::configure` 同时挂载用户级 `/api/bot-profiles`、`/api/channels`、`/api/logs`、`/api/stats` 与超管级 `/api/admin/*`。
- 关停时先停 HTTP（优雅关闭最多 5s），再最多等 worker 收尾 20s，合计 25s，与 compose 的 30s `stop_grace_period` 对齐；`worker` 模式不绑业务端口，仅绑定回环健康端口，收到信号后最多等 25s。

### 两层配置

- `backend/src/config.rs`：仅来自环境变量、启动后不可变的配置（数据库、密钥、保留策略、代理、静态目录等）。
- `backend/src/services/runtime_settings.rs`：31 项运行配置持久化在 `system_settings` 表，管理台修改后立即生效（敏感项如 SMTP 密码仍加密入库，缓存中保留明文）。同名环境变量只在库内尚无该项时**一次性**导入，之后以数据库为准。`all` / `web` 模式下 worker 与 HTTP 共享同一份 `AppState`，PATCH 即时生效、不做周期 reload；拆分 `worker` 进程收不到 PATCH，每 60s 重新加载并 `apply_side_effects` 重建限流器。
- 敏感字段（QQ AppSecret、OAuth Client Secret、SMTP 密码）用 Fernet 加密入库（`crypto.rs`）；缺少 `APP_SECRET_KEY` 默认拒绝启动，`ALLOW_PLAINTEXT_SECRETS=true` 仅用于本地调试。

### Webhook 入站与插件模型

`plugins/mod.rs` 定义 `HookPlugin` trait 与注册表；五个内置插件在 HTTP 模式启动时自动安装，插件元数据来自代码；`plugins` 表只保存内置与自定义插件的安装/启停状态。自定义插件定义存于 `custom_plugins` 表，启动时安装，管理端增删改后热重载注册表。

**自定义插件**（`plugins/custom.rs`）ID 固定为 `custom-{slug}`，与内置插件共用同一条 Webhook 主流程：凭据通过 `X-Webhook-Token`、Bearer 或（开启时）查询参数传递，未轮换通道仍兼容路径第二段；仅接受 JSON，按 `delivery_headers` 中首个非空请求头作为投递 ID 并启用防重放，用 `message_rules` 做字段映射；`auth_mode` 可选默认的 HMAC 签名校验或 token-only，token-only 只校验通道 token。管理接口为 `/api/admin/custom-plugins`（超管）。

`api/webhook.rs` 的主流程只做通用部分：

1. 按 `plugin_id` 查注册表 → 检查 `plugins` 表是否启用。
2. 提取 token（路径 > `X-Webhook-Token` > `Authorization: Bearer` > 可选的 `?token=`），用 SHA-256 哈希查通道；GitHub 的凭据在路径第二段，RustFS 的凭据由 `Authorization` 头携带。
3. 读体前检查 `Content-Length`，再按插件 `body_limit` 限流读取。
4. 调用插件的 `verify`（GitHub 校验 `X-Hub-Signature-256`，RustFS 不做签名校验）、投递防重放（内存窗口 1h）、`parse`。
5. 解析目标（请求体 `openid` / `group_openid`，否则机器人默认目标），渲染成 QQ 消息体。
6. 入队；队列满时按插件策略返回 503 或同步发送；队列不可用也同步降级。

平台消息解析统一由 `backend/src/adapters/` 完成（`Adapter` → `UnifiedMessage`），插件不重复实现转换。**新增平台** = 实现一个 `HookPlugin`（路由/验签/响应/队列策略）+ 一个 `Adapter`，并在 `plugins::registry()` 注册；主 Webhook 流程无需改动。

### 推送队列与 worker

- `services/queue.rs`：apalis-mysql，队列表与业务表同库。入队成功即广播唤醒 worker，100ms 间隔轮询兜底。单分片队列名沿用 `push`；多分片按 `bot_host + bot_appid` 的 SHA-256 映射到 `push-{shards}-{shard}`（最多 64 片），同一机器人只由一个 worker 分片消费。
- `APP_MODE=all` 在队列满/不可用时降级同步发送（GitHub 不重投，始终同步回退）；`web` / `worker` 拆分模式不做同步回退，队列不可用直接返回 503。
- 幂等分两层：`jobs.idempotency_key` 用 `sha256("push:<hook>:<channel_id>:<delivery_id>")` 前 36 位；发送成功后写 `sent_guards`（key = `request_id:target`，TTL 900s），保证至少一次语义下不重复推送。
- `worker.rs`：并发 8、任务超时 180s、失败重试 2 次（固定 5s）、入队 900s 未执行即丢弃；启动时回收崩溃残留的注册行与 Running 任务。定时任务负责设置刷新、guard 清理、终态任务 vacuum 与数据保留清理。
- `services/push.rs`：一次推送的执行逻辑（Webhook 同步回退与 worker 共用），逐目标发送并写 `push_logs`；只要任一目标可重试就整体重排，已成功目标由 `sent_guards` 跳过。
- `services/qq.rs` / `throttle.rs`：token 缓存（按 AppID + 密钥指纹）、账号级 QPS/QPM/最小间隔频控、401 刷新、超频与 5xx 退避。

### 数据库与迁移

- 迁移通过 `sqlx::migrate!` 编译期内嵌，启动自动执行。记录表刻意使用 `_qbot_migrations`，避免与 apalis 的 `_sqlx_migrations` 冲突。
- MySQL 与 MariaDB 的差异集中在初始迁移的用户名唯一索引：MariaDB 不支持函数索引，`db/mod.rs` 在迁移执行前把它改写为生成列 + 唯一索引，并用断言防止文本漂移导致改写静默失效。**不要重排/改格式初始迁移 SQL**。
- `db/queries.rs` 按领域集中可复用 SQL：全部使用 `?` 绑定，动态过滤用 `QueryBuilder`，函数对 `Executor` 泛型以支持事务。
- 分页统一走 `normalize_pagination`（默认 20，上限 200）。

### 认证、权限与错误约定

- 会话 Cookie + PBKDF2 密码 + OAuth2 授权码 + WebAuthn 通行密钥（`auth/`）。
- 角色只有 `super_admin` 与 `user`；普通用户按 `owner_user_id` 隔离资源，超管可管理全部资源、用户、邀请码、OAuth 提供方、插件与系统设置。
- 用户级资源走 `/api/bot-profiles`、`/api/channels`、`/api/logs`、`/api/stats`、`GET /api/plugins`，进程内用 `require_user_mw` 中间件；超管资源保留在 `/api/admin/*`（users、invites、settings、audit、oauth-providers、plugins、custom-plugins），用 `require_super_admin_mw`。插件元数据另由 `/api/plugins` 提供，供普通用户创建通道时选择。
- OAuth 登录的邀请码不再放 URL：登录页先 `POST /api/auth/oauth/{provider_key}/prepare` 写入短时 HttpOnly Cookie，`/start` 消费后清除。
- 超管非 GET 写操作、OAuth 绑定/解绑、Passkey 注册/删除、无密码账号设置首个密码等高风险操作要求最近 10 分钟内完成过身份验证（step-up）；改密与换邮箱改用当前密码校验。
- Webhook token 只存 SHA-256 哈希，明文仅在创建/轮换时展示一次。
- 认证与管理 API 的错误响应统一为 `{"detail": "<中文信息>"}`（`error.rs`）；前端 `lib/api.ts` 的 `detailOf()` 依赖该结构。Webhook 响应形状由插件决定（钉钉/企业微信为 `errcode`/`errmsg`，GitHub 与 RustFS 为 `{"ok": true}`）。

### 前端（`web/`）

- 静态导出：不能使用 Next 的 headers/rewrites/服务端 API 调用；控制台数据接口由浏览器经 `/api/*` 访问，「推送调试」页则直接向 `/webhook/{plugin}` POST（携带通道 token）。安全响应头与按页面内联脚本 SHA-256 生成的 CSP 由 `backend/src/web.rs` 注入。
- 控制台页面在 `app/(console)/`，全部是 `"use client"`；`(console)/layout.tsx` 通过 `/api/auth/me` 获取用户并做登录重定向与超管菜单分支。
- 请求统一走 `lib/api.ts` 的 `api<T>()`（`credentials: "include"`、`cache: "no-store"`、`ApiError`）；列表数据用 `lib/hooks.ts` 的 `useApi`（SWR）。类型集中在 `lib/types.ts`。
- 登录成功/登出时调用 `lib/swr.ts` 的 `clearApiCache()`，避免共享浏览器残留上一账号数据；敏感操作的 403 统一走 `lib/stepup.ts` 的 `withStepUp`（验证后只重试一次）。
- **Next.js 16 有破坏性变更**：写 Next 代码前先读 `web/node_modules/next/dist/docs/` 中的相关指南。`web/AGENTS.md` 中的 `nextjs-agent-rules` 块由 `next dev` 自动生成/重加，提交时保留，不要手动删除。

## CI 与发布

`.github/workflows/ci.yml` 是 PR 与 main 的质量门禁：

1. `changes` 根据 diff 输出 `run_ci` / `backend` / `web` / `image`：纯文档提交跳过重门禁，backend-only 不跑前端，web-only 不跑 Rust 与数据库测试，未知非文档路径回退全量门禁。
2. `backend-audit`、`backend-check`（fmt、clippy、单元测试）、`backend-it`（MySQL 8.4 与 MariaDB 11.8 矩阵，六个集成测试套件）和 `frontend` 独立并行；`backend-it` 不再被依赖审计阻塞。
3. `quality-gate` 按范围输出聚合测试类任务；未触发的组件允许 `skipped`。
4. main / dispatch 上 `image-build` 与测试并行，只推送 `sha-*`；`quality-gate` 成功后才由 `image-promote` 晋升 `main` / `latest`，非默认分支只打分支名。PR 仅在 Dockerfile、compose、依赖锁文件或前端构建配置变化时运行 `image-pr`。
5. 不再保留 `test-mysql` / `test-mariadb` / `build-pr` 兼容 job；branch protection 只需把 `ci-gate` 设为 required check。
6. 合并前先更新 branch protection，再合并 workflow；回滚时恢复旧 workflow 并把三个旧 check 加回，无数据迁移。

`.github/workflows/release.yml` 处理 `v*` tag：不重复跑质量门禁，先确认 tag commit 位于 main 且该 commit 的 main CI 已成功，再把已有的 `sha-*` 镜像晋升为版本标签（`1.3.0` / `1.3`），不重新构建。

依赖审计使用 `backend/.cargo/audit.toml`，其中两条 advisory 是有说明的显式豁免，不要无故删除。发布时版本号需同步更新 `backend/Cargo.toml` 与 `web/package.json`。

## 项目约定

- 代码注释、提交说明与面向用户的文案均使用中文；标识符、日志字段保留原语言。
- 后端模块头部的 `//!` 注释解释了各层职责与不变量，改动相关模块前先读。
- 早期「契约层」空实现与死代码已删除（如 `renderer.rs` 中未使用的 `QqRequestBody`/`MarkdownBody`、`db/models.rs` 的重复响应结构、重复的域名/hex/Cookie 前缀常量）；新增结构放在所属模块，复用现有常量，不要恢复占位类型或复制常量。
- 列表响应与查询参数遵循 `db/queries.rs` 的分页约定，不要另造分页格式。
- 不要引入 Node/Redis 等额外运行时依赖：设计目标是单进程、单二进制、队列表与业务表同库。
