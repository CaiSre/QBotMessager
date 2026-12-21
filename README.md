<h1 align="center">QBotMessager</h1>

<p align="center">
  <a href="https://www.rust-lang.org/"><img alt="Rust" src="https://img.shields.io/badge/Rust-1.100-000000?logo=rust&logoColor=white"></a>
  <a href="https://actix.rs/"><img alt="Actix Web" src="https://img.shields.io/badge/Actix_Web-4-2E7D32"></a>
  <a href="https://bun.sh/"><img alt="Bun" src="https://img.shields.io/badge/Bun-1.4-000000?logo=bun&logoColor=white"></a>
  <a href="https://nextjs.org/"><img alt="Next.js" src="https://img.shields.io/badge/Next.js-16-000000?logo=nextdotjs&logoColor=white"></a>
  <a href="https://www.mysql.com/"><img alt="MySQL" src="https://img.shields.io/badge/MySQL-8.4-4479A1?logo=mysql&logoColor=white"></a>
  <a href="https://mariadb.org/"><img alt="MariaDB" src="https://img.shields.io/badge/MariaDB-11.8%2B-003545?logo=mariadb&logoColor=white"></a>
  <a href="https://docs.docker.com/compose/"><img alt="Docker Compose" src="https://img.shields.io/badge/Docker-Compose-2496ED?logo=docker&logoColor=white"></a>
  <a href="https://www.gnu.org/licenses/agpl-3.0"><img alt="License: AGPL v3" src="https://img.shields.io/badge/License-AGPL_v3-blue"></a>
</p>

<p align="center">统一的插件化消息接入与投递层：外部平台以独立入站插件接入，插件自行定义路由、鉴权、验签、响应与队列策略；服务按通道配置投递到 QQ 机器人或微信 iLink。全 Rust 原生异步架构（Actix Web + Tokio），单二进制托管 API 与控制台；账号级频控与退避重试，多用户资源隔离，敏感凭据 Fernet 加密入库。</p>

## 目录

<p align="center">
  <a href="#功能特性">功能特性</a> ·
  <a href="#技术栈">技术栈</a> ·
  <a href="#系统架构">系统架构</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#配置说明">配置说明</a> ·
  <a href="#使用指南">使用指南</a> ·
  <a href="#接口一览">接口一览</a> ·
  <a href="#本地开发">本地开发</a> ·
  <a href="#目录结构">目录结构</a> ·
  <a href="#安全建议">安全建议</a> ·
  <a href="#已知限制">已知限制</a> ·
  <a href="#社区支持">社区支持</a> ·
  <a href="#许可证">许可证</a>
</p>

## 功能特性

- **可插拔外部接口**：`HookPlugin` 负责路由、请求体上限、凭据提取、签名校验、投递去重、响应体与队列策略；主流程只做通道鉴权、投递计划、入队与 provider 执行。新增平台只需实现契约并注册。
- **内置插件**：钉钉、企业微信、飞书、GitHub、RustFS 五个插件随首次启动自动安装，管理员与所有者可在「插件管理」页独立启停；停用只阻止新请求，不删除通道与历史日志。入口分别为 `/webhook/dingtalk`、`/webhook/wecom`、`/webhook/feishu`、`/webhook/github/{token}` 与 `/webhook/rustfs`：GitHub 强制校验 `X-Hub-Signature-256`，RustFS 复用统一凭据提取（路径兼容形态、`X-Webhook-Token`、Bearer、受开关控制的 `?token=`）。
- **自定义插件**：管理员与所有者可在「插件管理」页创建插件，填写 slug、名称、请求体上限与用于去重的请求头，并用 JSON Pointer 规则映射请求体字段；入口为 `/webhook/custom-{slug}`，凭据通过 `X-Webhook-Token` 或 `Authorization: Bearer` 传递（兼容旧路径凭据与受开关控制的查询参数）。通道默认使用 token-only 模式：只校验 Webhook Token，不要求签名或防重放请求头；也可在创建时展开「高级选项」显式选择 HMAC-SHA256 签名模式。token-only 模式仅在请求携带配置的投递请求头或 `X-QBot-Nonce` 时按该投递 ID 防重放，均未携带则直接放行且不去重；签名模式始终要求防重放。未传 `auth_mode` 时，提交了非空 `secret` 按签名模式处理，否则自定义插件默认 token-only；无显式 `auth_mode` 的旧通道按签名模式处理，缺少签名密钥时返回 401，需在管理端轮换凭据后按签名规则发送。
- **消息转换**：
  - 钉钉：text / markdown / link / actionCard / feedCard
  - 企业微信：text / markdown / markdown_v2 / news / image / file / voice / template_card
  - 飞书：text / post / image / file / share_chat / interactive
  - GitHub：全部事件类型；ping / push / pull_request / issues / release / workflow_run / workflow_job 使用专门格式，其余事件使用通用格式
  - RustFS：桶事件通知（上传 / 删除 / 读取 / 生命周期等），统一转换为 Markdown
- **多通道投递**：支持 QQ 机器人与微信 iLink。通道可选择单通道或主备（按接收人切换）；主备只对失败且具备另一侧绑定的接收人生成备用 leg。旧 `parallel` 通道已停止新投递，仅保留历史记录只读展示并要求显式迁移为 `single` 或 `failover`。
- **QQ 推送**：支持 `msg_type=0` 纯文本与 `msg_type=2` Markdown，支持用户与群目标、账号级频控、401 自动刷新、5xx 与超频退避重试。
- **投递队列**：队列与业务库内嵌在同一 MySQL（apalis），Webhook 入队即确认，worker 按 provider 账号频控节奏发送，推送方不会因等待 QQ / 微信响应而超时重投；重复投递按插件、通道与投递 ID 去重。
- **轻量单进程**：后端全 Rust 原生实现，单二进制同时托管 API、Webhook 与 Next.js 静态产物；默认 `APP_MODE=all` 单副本运行，也可拆分为仅 HTTP 与仅消费队列的进程；无需 Node、Redis 或 supervisord，Alpine 运行时内存占用低，启动即就绪。
- **多用户隔离**：每个用户独立管理自己的投递账号、逻辑接收人、通道与投递记录，数据按 `owner_user_id` 隔离。
- **明暗主题**：默认跟随系统，控制台侧边栏与登录页可手动切换，并记住选择。
- **三级权限**：所有者（全系统唯一）负责系统设置、OAuth2 提供方、管理员任免与所有权转让；管理员与所有者共用全站投递数据、插件、邀请码、审计、系统告警与用户列表（管理员仅可管理、删除普通用户；所有者可删除管理员，须先清理目标名下活跃资源并将历史记录一并删除）；普通用户仅管理本人资源。
- **多种登录方式**：用户名或邮箱密码、OAuth2 授权码、通行密钥（WebAuthn），服务端会话 Cookie。
- **邮箱验证码**：配置 SMTP 后，注册、找回密码、修改邮箱与 OAuth 账号首次设置密码需邮箱验证码；验证码邮件与站点风格一致。
- **投递审计**：delivery、leg 与 target 三层记录插件、推送来源、来源类型、状态、错误码、耗时与请求 ID；控制台提供投递记录与详情时间线，支持分页、筛选与失败目标重试。
- **敏感数据加密**：QQ AppSecret、微信机器人凭据、平台用户 ID、`context_token`、待补发正文、OAuth Client Secret 与 SMTP 密码以 Fernet 密文入库。

## 技术栈

| 层次 | 选型 |
|---|---|
| 后端 | Rust 1.100、Actix Web 4、sqlx 0.9（MySQL、运行期参数化查询与编译期内嵌迁移）、reqwest + rustls（ring，无 OpenSSL） |
| 数据库 | MySQL 8.4 或 MariaDB 11.8+；队列表与业务表同库 |
| 队列 | apalis + apalis-mysql；进程内 worker，无额外中间件 |
| 前端 | Next.js 16（App Router、静态导出）、React 19、Tailwind CSS v4、shadcn/ui；Bun 构建 |
| 部署 | 多阶段构建：Bun 构建前端 → Rust musl 静态二进制 → Alpine 运行时单进程 |
| 测试 | `cargo test`（单元 + 八个 MySQL 集成测试套件，含真实 ES256 签名的 Passkey 全路径）、`bun run test` / `bun run typecheck` / `bun run build` |

## 系统架构

默认单容器单进程：静态链接的 Rust 二进制监听 3000 端口，同服托管控制台与 API。Actix worker 线程默认按 CPU 核数自适应（最多 2）。推送 worker 收到停止信号后不再拉取新任务，先等待在跑任务收尾；超过关停预算则中止任务并幂等释放 worker 租约。

```text
浏览器 / 外部平台
  | /api/* + 静态控制台，或 /webhook/*
  v
Rust HTTP 层（APP_MODE=all/web）
  |- /                Next.js 静态导出与 SPA 回退
  |- /api/*           登录、投递中心、投递记录、系统设置与告警
  +- /webhook/*       HookPlugin 凭据校验 / 验签 / 防重放
        |
        | Adapter: 平台原始消息 -> UnifiedMessage
        | Renderer: 渲染正文，可附带微信上下文提醒
        | Channel snapshot: 模式 / 投递账号 / 接收人 / 目标
        | Delivery planner: delivery -> provider leg -> target
        v
MySQL 8.4 / MariaDB 11.8+
  |- 业务表：账号、接收人、绑定、通道、投递明细
  |- apalis 队列表：DeliveryLegJob
  +- 守卫表：入队幂等、target 成功守卫、同步回退占位
        |
        | worker 读取任务与快照 / 写回执行结果
        v
Rust worker 层（APP_MODE=all/worker）
  |- 按投递账号稳定分片与账号级频控
  |- QQ sender -----> QQ 机器人 API
  |- WeChat sender --> 微信 iLink / ClawBot
  +- 微信待补发、恢复确认与失败重试

微信 poller（APP_MODE=all/web）
  | 长轮询入站私聊
  | 处理绑定码 / 刷新 context_token
  +- 写入接收人绑定、上下文与 poller 健康
```

- 启动时按版本边界执行 `sqlx::migrate!` 内嵌迁移（幂等），无需额外迁移容器或命令；三段迁移由数据库会话级命名锁串行化（最长等待 600 秒，超时中止启动）；升级时先完成一次性、fail-closed 的旧投递身份迁移并校验，通过后才执行清理旧表与旧列的 destructive DDL。
- 入队与幂等守卫均落在 MySQL；worker 按 provider 账号频控节奏发送并写入 delivery/leg/target 投递聚合，全链路无外部中间件。
- 运行模式由 `APP_MODE` 决定：默认 `all`；拆分部署时 `web` 只提供 HTTP，`worker` 只消费队列，不绑定业务 HTTP 端口，仅提供回环健康探针。消费端按投递账号稳定身份分片（`WORKER_SHARDS` 1~64）：QQ 为 `qq:{host}:{appid}`，微信为 `wechat_ilink:{ilink_bot_id}`；同一账号只由一个分片消费，`all` 模式要求单副本。
- 微信 poller 只在 `all` / `web` 模式运行，`worker` 模式不启动 poller；单个 poller 失败不阻塞 QQ 投递，也不使 `/readyz` 失败。
- 启动时执行幂等引导：仅在提供 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD` 时创建或恢复唯一所有者，不创建投递账号、逻辑接收人、绑定或通道；已存在启用所有者时跳过，重复执行不修改身份数据。

### 插件模型

内置插件在编译期注册，自定义插件在启动或管理端增删改后从 `custom_plugins` 表热加载；`plugins` 表只保存安装与启停状态。每个插件自行负责路由、请求体上限、凭据提取、签名校验、投递去重、响应体与队列策略；Webhook 主流程只保留注册表查找、启用门禁、通道鉴权、通道快照读取、投递计划、入队与 provider 执行。自定义插件按配置的请求头顺序取第一个非空值作为投递 ID，缺失时回退 `X-QBot-Nonce`，并用 `message_rules` 中的 `title` / `content` / `source` / `url` JSON Pointer 映射消息；未配置规则时整段请求体作为文本下发。

## 快速开始

### 前置条件

- Docker
- MySQL 8.4 或 MariaDB 11.8+（预构建镜像需自行提供；源码构建由 compose 自带 MySQL）
- Docker Compose v2（仅源码构建方式需要）

### 1. 准备配置

```bash
cp .env.example .env
```

编辑 `.env`，至少设置以下项（两种部署方式通用）：

```dotenv
APP_SECRET_KEY=请填入 Fernet 密钥
BOOTSTRAP_OWNER_EMAIL=owner@example.com
BOOTSTRAP_OWNER_PASSWORD=请替换为至少8位的强密码
```

> 对外地址、应用名称、Cookie 名、代理信任、队列上限、数据保留、会话、限速与 QQ 推送等非敏感配置持久化在数据库中，登录后在「系统设置」修改，保存即生效，重建容器无需再提供 env。旧 `.env` 中同名变量只在 HTTP 模式首次启动且库中缺少该设置时一次性导入。

生成 `APP_SECRET_KEY`（32 字节随机数的 base64url 形式）：

```bash
openssl rand -base64 32 | tr '+/' '-_'
```

### 2. 启动

#### 方式一：使用预构建镜像（推荐）

镜像发布在 GitHub Container Registry：`latest` / `main` 对应 `main` 分支最新通过门禁的构建，`vX.Y.Z` 对应稳定版本，`vX.Y.Z-rc.1` 这类 tag 对应预发布版本；不再提供 `sha-<短哈希>` 提交标签。

```bash
docker pull ghcr.io/caisre/qbotmessager:latest
```

预构建镜像不内置数据库，需在 `.env` 中显式指定连接串（sqlx 的协议前缀是 `mysql://`）：

```dotenv
MYSQL_URL=mysql://qbotmessager:<密码>@<数据库IP>:3306/qbotmessager
```

启动容器：

```bash
docker run -d --name qbotmessager --restart unless-stopped \
  --env-file .env -p 3000:3000 \
  --stop-timeout 30 \
  ghcr.io/caisre/qbotmessager:latest
```

> 镜像仅提供 `linux/amd64`；首次启动会自动完成迁移。MySQL 若也在 Docker 中，请让两个容器加入同一网络，并用服务名作为连接主机。

#### 方式二：源码构建（compose 自带 MySQL）

在 `.env` 中补充 MySQL 密码：

```dotenv
MYSQL_PASSWORD=请替换为强密码
MYSQL_ROOT_PASSWORD=请替换为强密码
```

不要保留示例占位值；`docker compose` 会拒绝空的 MySQL 密码。构建并启动：

```bash
docker compose up -d --build
```

compose 默认以只读根文件系统、移除全部 Linux capabilities 并启用 `no-new-privileges` 运行应用，仅 `/tmp` 可写。

> 端口默认只发布到宿主机 `127.0.0.1`。后端不提供 TLS，需要从其他机器直连时设 `APP_BIND=0.0.0.0`，生产环境应在此之前加 HTTPS 反向代理；此前用 `IP:3000` 直连的部署升级后需显式补上该变量，否则外部无法访问。

> 构建阶段依次使用 `oven/bun` 与 `rust:alpine` 镜像；国内网络可先把基础镜像同步到本地仓库，再通过 `ALPINE_VERSION` / `BUN_VERSION` / `RUST_VERSION` 构建参数锁定版本。

#### 镜像运行自检

构建镜像时通过 `readelf` 断言产物为 musl 静态二进制（无 `INTERP` 段）；`image-pr` 工作流会加载镜像并检查运行用户与 `HEALTHCHECK` 配置。真实运行后可用以下命令复核：

```bash
APP_ID=$(docker compose ps -q app)
docker exec "$APP_ID" id -u                                  # 期望 10001
docker inspect --format '{{.State.Health.Status}}' "$APP_ID" # 期望 healthy
docker inspect --format '{{json .Config.Healthcheck.Test}}' "$APP_ID"
docker exec "$APP_ID" sh -c 'test -z "$(grep ld-musl /proc/1/maps)" && echo static'
```

### 3. 首次登录

访问 `http://localhost:3000`，使用 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD` 登录。首次启动会：

1. 创建启用的所有者（`owner`）账号；
2. 首次引导只创建或恢复所有者，不创建投递账号、逻辑接收人、绑定或通道；登录后请在「投递中心」创建投递账号与逻辑接收人；
3. 默认关闭注册入口，需要时由所有者在「安全设置」中开启，并在「用户管理」中生成邀请码或任免管理员。

如需邮箱验证码（注册验证、找回密码、修改邮箱），先在「系统设置 → 邮件服务」填写 SMTP 服务器与发件人；注册发码前需先校验邀请码。

## 配置说明

### 环境变量（敏感与启动依赖）

| 变量 | 说明 | 默认 |
|---|---|---|
| `MYSQL_URL` | 数据库连接串（`mysql://`）；源码 compose 自动注入为 `db` 服务的 `qbotmessager` 库，预构建镜像需在 `.env` 中显式设置 | 空 |
| `MYSQL_PASSWORD` / `MYSQL_ROOT_PASSWORD` | MySQL 业务账号与 root 密码（compose 必填） | 无 |
| `APP_SECRET_KEY` | Fernet 主密钥，用于加密库内敏感字段；缺失时默认拒绝启动 | 空（必须设置） |
| `ALLOW_PLAINTEXT_SECRETS` | 仅本地调试使用：设为 `true` 时允许缺少主密钥并以明文保存敏感字段 | `false` |
| `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD` | 初始所有者；已存在启用所有者时跳过，无启用所有者时按邮箱创建，或同邮箱且密码匹配时提升/恢复为所有者；旧 `BOOTSTRAP_ADMIN_*` 不再读取 | 空 |
| `QQ_ALLOWED_HOSTS` | 允许的 QQ 接口主机白名单（逗号分隔）；`qq_host` 设置与 QQ 投递账号校验始终使用它，不从数据库读取 | `api.bot.qq.com` |
| `STATIC_DIR` | 前端静态产物目录；镜像默认为 `/app/web`，仅本地直跑时设为 `../web/out`。**不要写进 `.env`**：compose 整体注入后相对路径会覆盖镜像默认值，导致控制台全部 404 | `/app/web`（镜像内） |
| `APP_MODE` | 运行模式：`all` 单进程、`web` 仅 HTTP、`worker` 仅消费队列（不绑定业务 HTTP 端口，仅本地健康探针） | `all` |
| `WORKER_SHARDS` / `WORKER_SHARD_INDEX` | 消费分片数与本进程分片索引（1~64，索引可逗号分隔多个）；拆分部署时各 worker 分片数需一致，索引需全覆盖且不重叠 | `1` / `0` |
| `WORKER_HEALTH_BIND` | worker-only 模式本地健康探针地址；缺省绑定 `127.0.0.1:$PORT` | `127.0.0.1:3000` |
| `WORKERS` | Actix worker 线程数；留空按 CPU 核数但最多 2，降低容器常驻内存 | 最多 2 |
| `PORT` / `APP_PORT` | 容器内监听端口 / 宿主机映射端口 | `3000` / `3000` |
| `APP_BIND` | compose 发布端口时绑定的宿主机地址；默认只绑回环，需要从其他机器直连时设为 `0.0.0.0`（后端无 TLS，生产应前置 HTTPS 反代） | `127.0.0.1` |
| `ALPINE_VERSION` / `BUN_VERSION` / `RUST_VERSION` | 构建阶段基础镜像版本（compose 构建参数） | `3.24` / `1.4.5` / `1.100` |
| `RUST_LOG` / `TZ` | 日志级别与容器时区（仍由运行环境提供） | 默认日志级别 / 容器时区 |

> 数据库连接池参数（`DB_POOL_SIZE` / `DB_MAX_OVERFLOW` / `DB_POOL_TIMEOUT`）仍由环境变量提供，仅在「系统设置 → 启动与部署」只读展示。
> QQ / 微信投递账号与逻辑接收人由登录后的用户在「投递中心」创建。

### 系统设置（数据库内持久化）

系统设置共 50 项，按 8 个可编辑分类（站点与访问、网络与反向代理、账号与安全、邮件服务、QQ 推送、微信 iLink、推送队列、数据保留）组织；管理台另有一个只读「启动与部署」分类，展示启动模式、分片、端口、静态目录、worker 线程数、连接池参数、`QQ_ALLOWED_HOSTS` 与数据库/主密钥/引导所有者是否已配置（不展示敏感原文）。以下配置在管理台「系统设置」页面修改，保存后立即生效；拆分部署的 worker 最多 60 秒内只读重载采用新值。同名环境变量仅在 HTTP 模式首次启动且库内尚无该设置时一次性导入，非法值告警忽略，之后以数据库为准；数据库连接、主密钥、引导所有者、进程与分片、端口、静态目录、worker 线程数与连接池参数不在可编辑目录中。

| 设置项 | 说明 | 默认 |
|---|---|---|
| 对外访问地址（`PUBLIC_BASE_URL`） | 用于生成 Webhook URL 与 OAuth 回调；留空时 Webhook 地址只返回相对路径（不信任请求头推导），OAuth 与通行密钥必须填写该地址，留空会返回 503 | 空（Webhook 使用相对路径） |
| 应用名称（`APP_NAME`） | 浏览器标题、登录页、控制台侧栏、错误页与调试页默认名称；通过公开 `/api/auth/providers` 返回 | `QBotMessager` |
| 网络与反向代理（`TRUST_PROXY` / `TRUSTED_PROXIES`） | `trust_proxy` 是否信任上游转发头，`trusted_proxies` 为逗号分隔的允许代理 CIDR；`trust_proxy=false` 时允许保留列表但不生效，`true` 且留空时信任回环与常见私网；修改后下一请求立即生效。由 Nginx/Caddy 转发时**必须**启用，否则所有用户共用一个来源 IP 额度 | `false` / 空 |
| 推送队列上限（`PUSH_QUEUE_MAX` / `PUSH_QUEUE_MAX_PER_USER`） | 全局积压上限 / 单用户积压上限，均 ≥1 且单用户不大于全局；下一次入队立即生效，单用户超额只阻塞该用户 | `200` / `20` |
| 数据保留（`RETENTION_*`） | `RETENTION_SESSIONS_DAYS`（30）/ `EMAIL_CODES_DAYS`（7）/ `EMAIL_GUARDS_DAYS`（7）/ `AUDIT_DAYS`（180）/ `PUSH_LOGS_DAYS`（90，投递明细）/ `PUSH_PREVIEW_DAYS`（7，delivery 正文与 payload）/ `DELIVERY_NOTICE_DAYS`（30）/ `SYSTEM_ALERT_DAYS`（30）/ `WECHAT_PENDING_DAYS`（7）；天数范围 `0..36500`，`0` 关闭对应清理，修改后下一轮清理生效。`RETENTION_INTERVAL_HOURS`（24，范围 `1..8760`）为清理间隔，变更后约 60 秒内按观察时刻重新排期且不立即补跑 | 见说明 |
| 统计时区（`TIMEZONE`） | 留空取容器 `TZ`，再退回本机时区 | 空 |
| 请求体上限（`MAX_BODY_BYTES`） | Webhook 单次请求体上限（字节） | `65536` |
| GitHub 请求体上限（`GITHUB_MAX_BODY_BYTES`） | GitHub Webhook 单次请求体上限（字节）；GitHub 自身负载上限为 25MB | `2097152` |
| 允许 URL 传凭据（`WEBHOOK_ALLOW_QUERY_TOKEN`） | 是否允许 `?token=`（会落入访问日志） | `false` |
| 允许邀请注册（`REGISTER_ENABLED`） | 也可在「安全设置」中切换 | `false` |
| 会话有效期（`SESSION_TTL_HOURS`） | 对新登录生效 | `72` |
| 会话 Cookie 名称（`COOKIE_NAME`） | 1..64 位 RFC 6265 token 字符，禁止 `__Host-`/`__Secure-` 前缀；修改后立即以新名称签发与读取，旧 Cookie 不再被认证（现有登录需重新登录），HTTPS 下自动加 `__Host-` 前缀 | `sid` |
| Cookie 仅限 HTTPS（`COOKIE_SECURE`） | 对外地址为 https 时自动开启 | `false` |
| 通行密钥 RP ID / 名称（`RP_ID` / `RP_NAME`） | WebAuthn 依赖方标识与展示名 | 空 / 项目名 |
| 通行密钥强制 UV（`PASSKEY_REQUIRE_UV`） | 要求生物识别或设备 PIN；关闭后允许仅用户在场，历史 `required` 凭据仍按注册策略校验 | `true` |
| 登录失败限速（`LOGIN_MAX_FAILURES` / `LOGIN_IP_MAX_FAILURES` / `LOGIN_WINDOW_SECONDS`） | 同一 (IP, 账号) / 同一 IP 的失败上限与统计窗口 | `5` / `30` / `900` |
| SMTP 服务器（`SMTP_HOST` / `SMTP_PORT` / `SMTP_SECURITY`） | 验证码邮件服务器；连接方式可选 STARTTLS / SSL / 明文 | 空 / `587` / `starttls` |
| SMTP 账号（`SMTP_USERNAME` / `SMTP_PASSWORD` / `SMTP_FROM`） | 登录凭据与发件人；密码以 Fernet 密文入库，留空保持不变 | 空 |
| SMTP 超时（`SMTP_TIMEOUT`） | 连接与发送邮件的超时秒数 | `15` |
| 验证码策略（`EMAIL_CODE_TTL_MINUTES` / `EMAIL_CODE_RESEND_SECONDS` / `EMAIL_CODE_HOURLY_LIMIT`） | 有效期、重发间隔与同一邮箱每小时上限 | `10` / `60` / `5` |
| 单来源发码上限（`EMAIL_CODE_IP_HOURLY_LIMIT`） | 同一来源地址每小时最多发起的验证码请求数，防止对大量邮箱触发邮件发送 | `30` |
| QQ API 域名（`QQ_HOST`） | 引导创建机器人及历史空域名机器人使用的默认地址；新建或保存账号时写入显式域名，不受该设置影响 | `https://api.bot.qq.com` |
| QQ 频控（`QQ_QPS` / `QQ_QPM` / `QQ_MIN_INTERVAL`） | 按 `host + AppID` 的账号级频控，保存后更新参数并保留已有滑动窗口 | `5` / `30` / `0.21` |
| 内容长度上限（`MARKDOWN_MAX_LEN` / `TEXT_MAX_LEN`） | 下发内容长度上限 | `4000` / `2000` |
| 微信渠道版本（`WECHAT_ILINK_CHANNEL_VERSION`） | iLink 请求的 `base_info.channel_version`，三段数字、可带 `v` 前缀；新请求立即生效 | `2.4.10` |
| context_token 推送额度（`WECHAT_CONTEXT_TOKEN_SEND_LIMIT`） | 单个 `context_token` 估算可成功出站消息数，范围 `1..100` | `10` |
| 额度提醒时机（`WECHAT_CONTEXT_TOKEN_REMINDER_AT`） | 在第几条成功出站消息末尾追加额度提醒，须小于推送额度 | `9` |

### 升级与回滚

微信 iLink 通过渠道版本适配协议；当前没有全站功能开关，止损方式是停用对应微信账号或通道。

`wechat_ilink_channel_version` 默认 `2.4.10`，可在「系统设置 → 微信 iLink」修改；`WECHAT_ILINK_CHANNEL_VERSION` 只在库中尚无该设置时作为初始值导入。版本号必须包含三段数字，可带 `v` 前缀，非法值会被拒绝。

本版本一次性退役旧投递身份模型。升级窗口：

1. 完成全库冷备份，并在 staging 用生产备份演练升级。冷备份仅作为运维安全手段，应用不提供旧 schema 或旧二进制的原地回滚路径。
2. 由部署层停止外部 HTTP/写流量，保留旧 worker 消费旧 `PushJob` 队列，最多等待 20 分钟；未排空则重启旧版本并中止升级。
3. 停止旧 worker，确认旧队列为空，再做一次最终冷备份。
4. 保持对外入口停止，启动新二进制；迁移窗口的停写由部署层停止入口或停止 `all`/`web` 实例完成，应用不提供维护开关。启动先执行清理边界之前的迁移，再运行一次性、fail-closed 的旧投递身份迁移：把剩余旧机器人、默认目标、旧通道映射到投递账号、逻辑接收人、绑定与通道目标，读取旧绑定会话后全部丢弃并统计，并核对映射数量与唯一性。只有该阶段成功提交后，才执行删除旧表、旧身份列与已退役 `push_logs` 表的 destructive DDL；任何映射缺失、冲突或校验不一致都会中止启动，不执行 destructive DDL，也不开始提供写服务。三段迁移由数据库会话级命名锁串行化（最长等待 600 秒，超时中止启动）：同一数据库上的多个实例同时启动时，后到实例等待先到实例完成全部迁移。启动成功后微信 poller 按 `APP_MODE` 运行，入口流量仍应保持停止。
5. 启动失败时不要跳过校验：按日志修正旧数据后，从同一版本重新启动。迁移成功后核对投递账号数、QQ 账号数、通道 destination 数、用户/群目标数，并确认 `push_logs` 表已删除；检查 `/healthz`、`/readyz` 与迁移记录，不一致立即停止。
6. 核对无误后恢复入口流量，先启用一个测试微信账号/通道，验证后再逐步放开用户。此前依赖环境变量导入的用户，需要登录后在「投递中心」创建投递账号与逻辑接收人。

本版本同时移除 `push_logs` 兼容投影与 `/api/logs`、`/api/logs/{log_id}` 接口；投递记录统一通过 `/api/deliveries` 查询。`/api/stats` 保持 JSON 字段形状与 `business`/`operations` 口径不变，但 `today`、`success_rate`、`by_source`、`trend`、`recent_failures` 改由 `delivery_leg_targets` 最终结果按 target 计数（窗口按完成时间/更新时间且仅计已尝试 target）。

本版本权限模型升级为 `owner` / `admin` / `user` 三级角色，移除 `super_admin`。升级前请备份并把部署环境中的 `BOOTSTRAP_ADMIN_EMAIL` / `BOOTSTRAP_ADMIN_PASSWORD` 改名为 `BOOTSTRAP_OWNER_EMAIL` / `BOOTSTRAP_OWNER_PASSWORD`（旧变量不再读取）。启动迁移会自动转换存量角色：启用 `super_admin` 中 `id` 最小者成为 `owner`，其余 `super_admin`（含停用）转为 `admin`；没有启用 `super_admin` 时不产生 `owner`，随后由引导按新变量创建或恢复。原 `super_admin` 若未被选为所有者，升级后立即失去系统设置、OAuth2 提供方与管理员任免权限，但保留管理员的全站投递与运维权限。

回滚边界：

1. 身份迁移通过并执行 destructive DDL 后，旧表与旧列已被删除，无法原地回滚到旧 schema 或旧二进制，应用不提供降级路径。
2. 确需回退时，停止新实例与 worker（确认没有新的 delivery 正在执行），恢复升级前全库冷备份，再回退旧二进制与旧 worker/web；旧队列格式与旧版本必须匹配。
3. 这是冷回滚。冷备份只承载升级前的数据；切换后到回滚前写入的新 delivery、账号、绑定与设置不会保留，发布说明和值班手册必须明确该数据丢失边界。

## 使用指南

### 创建投递账号、接收人与通道

1. 在「插件管理」页确认目标插件已启用；停用只阻止该类型的新请求，重新启用后立即恢复。自定义插件由管理员与所有者在此页创建，创建后同样需要保持启用。
2. 在「投递中心 → 投递账号」新增 QQ 账号，填写 AppID 与 AppSecret；同一账号下 AppID 不可重复，QQ 频控按 `host + AppID` 共享。新增微信 iLink 账号后需扫码完成登录；登录失效或待登录的账号不会参与投递。
3. 在「投递中心 → 接收人」创建逻辑接收人，并分别绑定 QQ 或微信账号。QQ 可扫码或在单聊中发送绑定码；微信必须由目标用户私聊机器人发送绑定码，绑定与后续上下文恢复都依赖这次私聊产生的 `context_token`。微信绑定支持每绑定保活提醒开关（默认关闭），提醒窗口与额度由账号级 `context_token` 设置控制。
4. 在「投递中心 → Webhook 通道」选择插件（钩子类型）、投递模式、投递账号与目标后创建通道。目标完全由通道配置决定；主备共用目标要求同一逻辑接收人具备 QQ 与微信双边绑定，QQ 群只能用于单通道，不能参与主备。旧 `parallel` 通道需显式迁移为 `single` 或 `failover`，迁移前停止新投递并保留历史记录只读展示。微信待补发窗口在此按通道配置。
5. 通道创建后即生成 Webhook Token、签名密钥与完整 Webhook 地址，**只展示这一次**，请立即复制保存。GitHub 的 Webhook 设置中没有单独的 token 字段：token 已包含在 `/webhook/github/{token}` 地址中，填入 Payload URL 即可；自定义插件使用 `/webhook/custom-{slug}`，默认仅校验 Webhook Token（可通过 `X-Webhook-Token` 或 `Authorization: Bearer` 发送），无需签名头与防重放请求头；如需 HMAC 签名校验，可在创建时展开「高级选项」选择签名模式。GitHub 与签名模式的自定义插件创建时还会生成 Secret，需同步填到提供方。RustFS 没有独立的 token 字段：把通道的 Webhook Token 填到 RustFS 的 `RUSTFS_NOTIFY_WEBHOOK_AUTH_TOKEN_PRIMARY`，RustFS 会以 `Authorization` 头发出；也可按其兼容路径形态或其他支持来源传递。
6. 通道可在「轮换」后立即失效旧 token，也可停用而不删除；GitHub 通道轮换会同时更换签名密钥，需要同步更新 GitHub 配置；RustFS 通道轮换后需同步更新 RustFS 的 auth token。

### 发送 Webhook

按目标插件的原始消息格式 POST。钉钉 / 企业微信 / 飞书的鉴权支持两种方式（优先级从高到低）：`X-Webhook-Token` 请求头、`Authorization: Bearer <token>` 请求头。查询参数 `?token=` 默认关闭（凭据会落进访问日志），需要时在「系统设置」中开启：

```bash
curl -X POST http://localhost:3000/webhook/dingtalk \
  -H "X-Webhook-Token: <通道 token>" \
  -H "Content-Type: application/json" \
  -d '{"msgtype":"text","text":{"content":"部署完成"}}'
```

- **投递目标**：目标完全由通道配置决定。请求体顶层 `openid` / `group_openid` / `wechat_user_id` 已停用，出现时返回 400。
- **响应格式**：钉钉 / 企业微信返回 `errcode` / `errmsg`，飞书返回 `code` / `msg` / `data`。
- **GitHub**：token 只在 URL 路径中传递，并强制校验 `X-Hub-Signature-256`；成功返回 `{"ok": true}`。所有事件类型都会处理，已知事件使用专门格式、其余使用通用格式；`workflow_run` 仅推送 completed，其余动作返回 200 以免 GitHub 判定投递失败并重试。
- **RustFS**：复用统一凭据提取（路径兼容形态、`X-Webhook-Token`、Bearer、受开关控制的 `?token=`），成功返回 `{"ok": true}`；事件类型与对象筛选在 RustFS 桶通知侧配置，插件不做二次过滤，投递按原始请求体哈希去重。
- **自定义插件**：仅接受 JSON，成功返回 `{"ok": true}`，失败返回 `{"ok": false, "error": "..."}`。创建通道时 `auth_mode` 缺省：提交非空 `secret` 按 `signature` 处理，否则默认 `token`。`token` 模式只校验 Webhook Token（`X-Webhook-Token` 或 `Authorization: Bearer`），不校验请求体签名，也不强制投递 ID：携带 `delivery_headers` 中第一个非空请求头或 `X-QBot-Nonce` 时按该投递 ID 防重放去重，都未携带时正常处理投递且不去重（上游重试可能重复推送）。`signature` 模式强制 HMAC 签名并要求防重放：投递 ID 按 `delivery_headers` 顺序取第一个非空请求头，缺失时回退 `X-QBot-Nonce`。无显式 `auth_mode` 的旧通道按签名模式处理；签名模式缺少存储密钥时一律返回 401「旧版通道请先轮换凭据以启用签名」，需在控制台轮换凭据生成新的签名密钥后按 HMAC 规则发送。
- 自定义插件签名模式请求头：`X-QBot-Timestamp`（Unix 秒，允许 ±300 秒偏差）、`X-QBot-Nonce`（16~128 位 URL-safe 字符）与 `X-QBot-Signature`。签名为 `sha256=<hex>`，HMAC 覆盖 `POST`、请求路径、时间戳、nonce、请求体 SHA-256，以及配置的投递请求头名和值。签名模式必须携带完整签名与 nonce。
- **状态码**：鉴权或 GitHub 签名失败返回 401；目标缺失、请求体目标字段或消息不支持返回 400。队列满时 `Reject503` 插件返回 503，`SyncFallback` 插件仅在 `APP_MODE=all` 且通道为 `single` 时同步发送；拆分模式与 `failover` 通道队列不可用或已满时返回 503；历史 `parallel` 通道在规划阶段返回需要迁移的错误，不创建新 delivery。QQ / 微信侧的异步失败记录在投递记录中，不一定改变 Webhook 响应。

### 用户与权限

| 角色 | 权限 |
|---|---|
| `owner`（所有者） | 全系统唯一；除管理员全部能力外，独占系统设置、安全设置中的注册开关与 OAuth2 提供方管理、管理员任免与所有权转让；可删除管理员与普通用户（不能删除自己，所有者账号须先转让所有权） |
| `admin`（管理员） | 查看并管理全部用户的投递账号、接收人、通道与投递记录；管理插件与自定义插件、邀请码、审计日志、系统告警；只读完整用户列表，仅可修改普通用户的名称与状态、删除普通用户，不能提交 `role` 或修改/删除管理员/所有者 |
| `user`（普通用户） | 仅管理本人创建的投递账号、接收人、通道与投递记录，统计仅统计本人数据 |

- 注册需邀请码，注册用户固定为 `user`；管理员与所有者均可签发邀请码（可限定邮箱、次数与有效期）。
- 用户名全局唯一（忽略大小写），可用于登录；未填写时按邮箱前缀自动生成，冲突时追加 `-2`、`-3` 等后缀。数据库对 `lower(name)` 建唯一索引兜底。
- 所有者不可被停用或降级，任何账号不能通过编辑接口修改自己的角色或状态；只能通过 `POST /api/admin/owner/transfer` 将所有权转让给启用的管理员，转让立即生效并写入 `owner.transfer` 审计。
- 删除用户（`DELETE /api/admin/users/{user_id}`，需 10 分钟内 step-up）：管理员仅可删除启用或停用的普通用户，所有者可删除管理员与普通用户，任何人不能删除自己（400「不能删除自己的账号」），管理员删除管理员或所有者返回 403「仅所有者可删除管理员账号」；`owner` 账号只能先通过所有权转让降为管理员后再由新所有者删除或保留。目标名下仍有通道、投递账号或接收人时返回 409 并列出资源类型与数量，需先清理或改用停用；清理后删除为不可恢复的硬删除，同时删除其历史投递/leg/target/提醒/微信待补发与对应非运行中队列任务（保留 `Running`）、登录凭据与各类会话（旧 token 立即失效）、以该用户为操作者的审计记录，邀请码创建者置空保留邀请码，自定义插件改归执行删除的操作者，并写入 `user.delete` 审计快照（记录被删时 `email`/`name`/`role`/`status`，审计写入失败不阻断）；被删用户的邮箱与用户名可重新邀请注册。
- OAuth2 提供方默认「邮箱不可信」：管理端开启「信任邮箱」且本次授权响应标记邮箱已验证时，才会用同邮箱自动关联已有本地账号。首次通过 OAuth 建号还必须携带有效邀请码，邀请码限定邮箱时须与提供方返回的邮箱一致；邀请码名额与建号同事务占用。

## 接口一览

| 分组 | 路径 | 说明 |
|---|---|---|
| 健康检查 | `GET /healthz`、`GET /readyz` | 存活探针；就绪探针检查数据库连通性与推送 worker 心跳 |
| 数据面 | `POST /webhook/{plugin_id}` | 插件化入站；内置 `dingtalk` / `wecom` / `feishu` / `rustfs` |
| | `POST /webhook/{plugin_id}/{token}` | 路径凭据插件；内置 GitHub（校验 `X-Hub-Signature-256`）、兼容旧地址路径形态的 `rustfs` 与 `custom-{slug}` |
| 认证 | `GET /api/auth/providers` | 注册开关、可用登录方式与邮件验证码开关（公开） |
| | `POST /api/auth/login`、`/logout`、`/register` | 用户名或邮箱密码登录、退出、邀请码注册（配置 SMTP 后需邮箱验证码） |
| | `POST /api/auth/email-code`、`/password/reset` | 发送注册/找回密码验证码、用验证码重置密码；注册发码需邀请码 |
| | `PATCH /api/auth/me/email`、`POST /api/auth/me/email-code` | 修改邮箱需当前密码与新地址验证码 |
| | `GET /api/auth/me` | 当前用户信息 |
| | `POST /api/auth/oauth/{key}/prepare`、`GET /api/auth/oauth/{key}/start`、`/callback` | OAuth2 授权码流程；首次建号邀请码先由 `prepare` 写入短时 HttpOnly Cookie，不出现在 URL |
| | `GET /api/auth/passkey`、`POST /api/auth/passkey/*` | 通行密钥注册与登录；HTTPS 下临时 Cookie 使用 `__Host-` 前缀 |
| 用户资源 | `/api/delivery-accounts`、`/api/wechat-login-sessions` | QQ / 微信投递账号与微信扫码登录、验证码轮询 |
| | `/api/recipients` | 逻辑接收人、QQ / 微信绑定与绑定码会话 |
| | `/api/deliveries`、`POST /api/deliveries/{id}/retry` | 投递列表、详情时间线与失败目标重试 |
| | `/api/channels` | Webhook 通道与目标配置（按归属过滤） |
| | `GET /api/stats` | 投递统计（普通用户按归属过滤，管理员/所有者查看全站；业务指标来自 delivery，运维指标来自 leg/target） |
| | `GET /api/plugins` | 插件元数据（登录可读，供创建通道选择） |
| 管理员 / 所有者 | `GET /api/admin/audit` | 审计日志查询（动作、操作者、目标、关键词、RFC3339 时间区间） |
| | `GET /api/admin/alerts` | 系统告警查询 |
| | `GET /api/admin/users`、`PATCH/DELETE /api/admin/users/{user_id}`、`/api/admin/invites` | 用户列表、修改与删除（管理员仅可修改/删除普通用户，所有者可删除管理员；删除要求目标无活跃资源且需 step-up）与邀请码管理。两个列表传 `page` 或 `page_size` 返回 `{items,total,page,page_size}`（默认每页 20，最多 200）；不传仍返回最多 1000 条的数组 |
| | `GET /api/admin/plugins`、`PATCH /api/admin/plugins/{id}`；`GET/POST /api/admin/custom-plugins`、`PATCH/DELETE /api/admin/custom-plugins/{slug}` | 内置插件启停与自定义插件管理 |
| 所有者 | `/api/admin/settings` | 全部 50 项运行设置与只读启动部署信息 |
| | `/api/admin/oauth-providers`、`/api/admin/oauth-providers/{id}` | OAuth2 提供方管理 |
| | `POST /api/admin/owner/transfer` | 将所有权转让给启用的管理员（需 step-up） |

> 管理接口均需登录会话；管理员/所有者共用接口对普通用户返回 403「仅管理员可操作」，所有者专属接口对管理员与普通用户返回 403「仅所有者可操作」；写操作要求 10 分钟内 step-up。普通用户只能访问本人资源。

## 本地开发

后端（首次运行会在 `MYSQL_URL` 指向的库执行迁移）：

```bash
cd backend
export MYSQL_URL="mysql://qbotmessager:${MYSQL_PASSWORD}@<数据库IP>:3306/qbotmessager"
export STATIC_DIR=../web/out
cargo run
```

> 其余运行参数见上方环境变量表；本机测试容器的启动与连接约定见 `AGENTS.md` 的「本地集成测试数据库」一节，不在此展开。

前端构建（产物供 Rust 同服托管）：

```bash
cd web
bun install
bun run build
```

前端热更新开发（仅调试界面）：

```bash
cd web
bun run dev
```

> 前端为静态导出，开发服务器不反代 `/api` 与 `/webhook`；接口联调请先 `bun run build`，再访问 Rust 服务的 3000 端口。

### 测试

```bash
cd backend
cargo test --all-features
```

集成测试需要八个 MySQL / MariaDB 库（auth / admin / webhook / bootstrap / retention / qqbot / delivery / wechat）。`MYSQL_URL` 提供服务器地址与凭据，库名由测试代码按套件替换，例如 `cargo test --test bootstrap_it`。本机测试容器的启动与连接约定见 `AGENTS.md` 的「本地集成测试数据库」一节，不在此展开。CI 使用 MySQL 8.4 与 MariaDB 11.8 service 容器，`backend-it` 运行全部八个套件。前端检查：

```bash
cd web
bun run test
bun run typecheck
bun run build
```

## 目录结构

```text
.
├── .github/workflows/      CI：Rust/Bun 检查与镜像发布
├── backend/                Rust 后端（Actix Web）
│   ├── src/api/            路由：auth / delivery / admin / qqbot / webhook / health
│   ├── src/auth/           会话、密码、OAuth2、WebAuthn
│   ├── src/adapters/       钉钉 / 企业微信 / 飞书 / GitHub / RustFS 消息解析
│   ├── src/db/             连接池、数据模型与查询
│   ├── src/plugins/        入站插件契约、注册表、内置与自定义插件
│   ├── src/services/       delivery 编排、QQ / 微信客户端、告警、邮件、频控与队列
│   ├── src/worker.rs       apalis 推送 worker 与定时任务
│   ├── migrations/         sqlx 迁移（编译期内嵌，启动时执行）
│   └── tests/              认证 / 管理 / Webhook / QQ 绑定 / 启动引导 / 数据保留 / delivery / 微信协议集成测试
├── openspec/               规格驱动开发（specs / changes）
├── web/                    Next.js 控制台（静态导出）
│   ├── app/                页面入口：控制台与登录 / 注册 / 找回密码 / OAuth 回跳
│   │   └── (console)/      概览 / 投递中心 / 推送调试 / 投递记录 / 插件管理 / 审计 / 个人中心 / 系统设置 / 用户 / 安全
│   ├── components/         控制台组件（投递账号、接收人、通道、投递记录、图表、安全、shadcn/ui）
│   ├── hooks/              通用 React Hooks
│   └── lib/                类型、请求封装、通行密钥与代码高亮
├── Dockerfile              Bun 构建 → Rust musl 静态二进制 → Alpine 运行时
└── docker-compose.yml
```

## 安全建议

- 生产环境务必设置 `APP_SECRET_KEY`（缺失时默认拒绝启动），密钥丢失将无法解密已入库的敏感字段。仅本地调试可显式设置 `ALLOW_PLAINTEXT_SECRETS=true` 降级明文。
- 使用 HTTPS，并在「系统设置」中开启 Cookie 仅限 HTTPS、填写真实对外地址，保证 OAuth 回调与 Webhook 地址正确。HTTPS 下会话 Cookie 自动使用 `__Host-` 前缀；响应下发带 `includeSubDomains` 的 HSTS，并按页面内联脚本哈希生成 CSP，不使用 `script-src 'unsafe-inline'`。
- 过期会话、验证码、审计、投递明细、投递提醒、系统告警与终态微信待补发由持有分片 `0` 的 worker 定期清理；该进程停机期间清理暂停，恢复后立即执行首轮。delivery 正文与 payload 默认 7 天后清空，可在「系统设置 → 数据保留」调整或关闭（旧 `RETENTION_*` 环境变量仅首次导入）。
- 部署在反向代理之后必须在「系统设置 → 网络与反向代理」启用 `trust_proxy`，并把代理 CIDR 写入「可信代理列表」：后端只信任命中 CIDR 的直连对端提供的 `X-Forwarded-For` / `X-Forwarded-Proto`；不设时所有用户共用一个 IP 桶，一个人就能打满全站的登录失败与验证码发码额度。
- 应用容器只启用 HTTP/1.1；需要 HTTP/2 时由前置反向代理终止 TLS 并提供。
- 只有在提供方确实验证过邮箱归属时才开启 OAuth2 提供方的「信任邮箱」，否则同邮箱的本地账号可能被冒名登录接管。
- 不要将 MySQL 端口暴露到公网（compose 未映射 3306）。
- Webhook token 具有投递权限，泄露后请在「投递中心 → Webhook 通道」中立即轮换；库内只保存 SHA-256 哈希。GitHub 通道的 URL token 与 Secret 相互独立，应同时轮换并同步更新 GitHub 配置。
- 添加/删除通行密钥、绑定/解绑第三方账号前，需要会话在最近 10 分钟内完成过身份验证；未设置密码的账号请退出后重新登录，再执行这些操作。
- 邀请码限定邮箱、次数与有效期，注册入口用完即关。
- 登录失败限速按 (来源地址, 账号) 计数；反向代理未透传真实地址时，多个用户会共享同一额度。
- 验证码发码按来源地址限速（默认每小时 30 次）：同一来源超出后返回 429。反代未透传真实客户端地址时所有用户共享同一额度，用户较多时应调高「单来源发码上限」并在系统设置中启用代理信任。

## 已知限制

- 内置插件为编译期内置；自定义插件仅支持按请求头值去重与 JSON 字段映射，不加载第三方动态库。新增内置平台需随版本编译并重新部署。
- 附件（图片 / 文件 / 语音）不会下发到 QQ 或微信：QQ 需要先调用富媒体上传接口，当前未实现。
- 飞书新版 schema 2.0 卡片的 `card.body.elements` 未解析（旧版 `card.elements` 正常）。
- 钉钉 `audio` / `file` / `picture` 类型未支持。
- 内置平台中除 GitHub 外，入站使用自建 token（`X-Webhook-Token` 或 `Authorization: Bearer`），不校验平台钩子签名（钉钉 sign、飞书 sign / verification token）；自定义插件默认仅 Token 模式，也可选择独立 HMAC 签名模式；适合由用户侧将钩子格式请求转发到本服务。
- RustFS 通知没有签名能力，复用统一通道 token 凭据提取；私网部署需在 `RUSTFS_OUTBOUND_ALLOW_ORIGINS` 放行本服务源，RustFS 对端点源根路径的健康检查（`HEAD /`）依赖已构建的静态产物。
- GitHub 与 RustFS 通道仅接受 `application/json` 投递，且不支持在「推送调试」页构造事件；GitHub 调试请直接用其 Webhook 测试投递，RustFS 调试请由桶通知触发真实事件。
- 真实 QQ / 微信推送与 OAuth2 第三方登录需要有效凭据，自动化测试仅覆盖到打桩或 mock 层。
- 微信 iLink 需要目标微信最近私聊产生有效 `context_token` 才能主动发送；主备只对失败且具备另一侧绑定的接收人补投。微信补发先成功时，取消该接收人尚未发送的 QQ 备用消息，其他接收人不受影响。
- GitHub 单通道同步回退部分成功后，同一通道以相同投递 ID 重投时复用原消息快照，只补发未送达目标。原正文已清理时返回 502，不重新发送整条消息。
- QQ 频控、QQ token 缓存、微信账号状态、限流器与投递防重放均为进程内状态；`all` 模式只能单副本，水平扩容前必须重新设计。

## 社区支持

- [LINUX DO](https://linux.do)：交流使用经验、反馈问题与建议。

## 许可证

本项目基于 [GNU Affero General Public License v3.0](./LICENSE)（AGPL-3.0）开源，Copyright (c) 2026 CaiSre。

AGPL-3.0 是强 copyleft 许可证：修改并分发本项目，或将其作为网络服务对外提供时，需要以同一许可证公开对应源码。内部自用、不对外提供服务的部署不受额外约束。
