# platform-operations Specification

## Purpose

定义启动配置、密钥加密、数据库迁移、静态资源托管、安全响应头、健康探针、日志脱敏与容器运行的运维基线。

## Requirements

### Requirement: 启动配置校验
系统 MUST 从环境变量构造不可变配置。`MYSQL_URL` MUST 无条件必填；`APP_SECRET_KEY` 默认必填，仅在显式允许明文时可不配置。影响安全或运行拓扑的非法值 MUST 使启动失败；`PORT` 与 `WORKERS` 非法时 MAY 告警后回退。

证据：`backend/src/config.rs:278-643`、`backend/src/main.rs:46`。

#### Scenario: 缺少数据库地址
- **WHEN** `MYSQL_URL` 缺失或去空白后为空
- **THEN** 启动失败

#### Scenario: 缺少密钥
- **WHEN** `APP_SECRET_KEY` 缺失且未允许明文
- **THEN** 启动失败

#### Scenario: 非法分片
- **WHEN** `WORKER_SHARDS` 不在 1 到 64
- **THEN** 启动失败

### Requirement: 敏感字段加密
非空敏感字段 MUST 使用 Fernet 加密为 `enc1:` 前缀后入库；密钥 MUST 为 44 字符 urlsafe-base64 编码的 32 字节值，原样使用且不做 KDF。未配置密钥时 MUST 只在显式允许明文时写入 `plain1:`。解密失败 MUST 向消费方返回错误，不得伪成功。

证据：`backend/src/crypto.rs:60-136`、`backend/src/config.rs:350`。

#### Scenario: 加密入库
- **WHEN** 有密钥且输入非空
- **THEN** 存储值以 `enc1:` 开头

#### Scenario: 缺少密钥
- **WHEN** 读取 `enc1:` 值但没有密钥
- **THEN** 返回 MissingKey

#### Scenario: 错误密钥或损坏密文
- **WHEN** 密钥错误或密文损坏
- **THEN** 返回 DecryptFailed

### Requirement: 数据库迁移
服务 MUST 在启动阶段执行编译期内嵌迁移，版本记录 MUST 使用 `_qbot_migrations`，不得与 apalis 的 `_sqlx_migrations` 混用。MariaDB MUST 将初始迁移中的用户名唯一索引改写为生成列加唯一索引；改写未命中 MUST 断言失败并中止启动。

证据：`backend/src/db/mod.rs:39-90`、`backend/src/main.rs:61`。

#### Scenario: MariaDB
- **WHEN** `VERSION()` 包含 MariaDB
- **THEN** 使用生成列加唯一索引改写初始迁移

#### Scenario: 文本漂移
- **WHEN** 初始迁移的替换文本未命中
- **THEN** 断言失败，启动中止

### Requirement: 静态资源托管
系统 MUST 按「原路径、路径.html、路径/index.html」三级顺序解析 `STATIC_DIR`，根路径 MUST 解析 index.html。`/_next/static/*` MUST 缓存一年且 immutable，HTML MUST no-cache，其他静态资源 MUST 缓存一小时，API 响应 MUST no-store。路径含 `..`、反斜杠或 NUL MUST 返回 404。

证据：`backend/src/web.rs:131-240`。

#### Scenario: 静态路径解析
- **WHEN** 请求静态路径
- **THEN** 按三级顺序查找文件

#### Scenario: 静态资源缓存
- **WHEN** 请求 `/_next/static` 下的文件
- **THEN** 返回一年 immutable 缓存头

#### Scenario: 非法路径
- **WHEN** 路径包含 `..`
- **THEN** 返回 404

### Requirement: 安全响应头与 CSP
系统 MUST 对所有响应注入 `X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: strict-origin-when-cross-origin`、受限的 `Permissions-Policy`、HSTS 与 CSP。CSP MUST 使用 `script-src 'self'` 加页面内联脚本的 SHA-256 哈希，MUST NOT 使用脚本 `'unsafe-inline'`。

证据：`backend/src/web.rs:32-99`、`backend/src/main.rs:151`。

#### Scenario: 内联脚本哈希
- **WHEN** HTML 包含内联脚本
- **THEN** 按原始字节计算 SHA-256 base64 并加入 CSP

#### Scenario: 安全响应头
- **WHEN** 返回任意响应
- **THEN** 包含上述安全响应头

### Requirement: 健康与就绪探针
`/healthz` MUST 只报告进程存活与版本；`/readyz` MUST 先执行 `SELECT 1`，再要求所有预期 worker 在最近 60 秒内有心跳，任一失败 MUST 返回 503。worker-only 本地探针 MUST 只检查本进程负责的分片。

证据：`backend/src/api/health.rs:15-90`、`backend/src/main.rs:169-178`。

#### Scenario: 数据库不可用
- **WHEN** `SELECT 1` 失败
- **THEN** `/readyz` 返回 503

#### Scenario: worker 心跳过期
- **WHEN** 任一分片的心跳超过 60 秒
- **THEN** `/readyz` 返回 503

### Requirement: 容器运行基线
最终镜像 MUST 只包含后端二进制、静态前端产物、CA 证书与时区数据，并以非 root 用户运行。Compose MUST 使用只读根文件系统、禁止提权、丢弃全部 capability，仅 `/tmp` 可写。各模式启动 MUST 先执行迁移；插件安装与首次引导 MUST 仅在 `all` 与 `web` 模式执行。

证据：`Dockerfile:79-103`、`docker-compose.yml:37-61`。

#### Scenario: 非 root 运行
- **WHEN** 容器启动
- **THEN** 使用 UID 10001 的 `qbot` 用户

#### Scenario: 只读根文件系统
- **WHEN** Compose 启动应用
- **THEN** 根文件系统只读且 `cap_drop: ALL`

#### Scenario: 容器健康检查
- **WHEN** Docker 执行健康检查
- **THEN** 请求 `http://127.0.0.1:$PORT/readyz`

### Requirement: 日志与敏感信息
服务 MUST 在配置校验前初始化 tracing，使用 `RUST_LOG`，默认 info，输出标准输出。敏感设置读取 MUST 返回空值加 `has_value`，审计 MUST 掩码，日志 MUST NOT 输出完整 Config 或明文、密文敏感值。

证据：`backend/src/main.rs:34,304`、`backend/src/services/runtime_settings.rs:906`、`backend/src/api/admin.rs:2670`。

#### Scenario: 读取敏感设置
- **WHEN** 读取设置
- **THEN** 敏感值不返回

#### Scenario: 启动日志
- **WHEN** 服务启动
- **THEN** 只输出选定字段，不输出完整配置

### Requirement: CI 变更范围选择
CI MUST 根据本次 diff 区分文档、后端、前端与镜像输入。纯文档变更 MUST 跳过重门禁并让 `ci-gate` 成功；后端变更 MUST 运行 Rust 检查与数据库集成测试；前端变更 MUST 运行 Bun 检查；无法归类的非文档路径 MUST 回退为后端、前端与镜像全量门禁。

#### Scenario: 纯文档提交
- **WHEN** diff 只包含 `*.md`、`openspec/*`、`docs/*`、`LICENSE` 或 `.env.example`
- **THEN** 重门禁任务全部跳过且 `ci-gate` 成功

#### Scenario: 仅后端变更
- **WHEN** diff 只触及 `backend/*`
- **THEN** 运行 Rust 检查与 MySQL/MariaDB 集成测试，并跳过前端任务

#### Scenario: 仅前端变更
- **WHEN** diff 只触及 `web/*`
- **THEN** 运行 Bun 检查与前端构建，并跳过 Rust 与数据库测试

#### Scenario: 未知非文档路径
- **WHEN** diff 包含无法归类的非文档路径
- **THEN** 运行后端、前端与镜像相关门禁

### Requirement: CI 单一聚合门禁
CI MUST NOT 保留 `test-mysql`、`test-mariadb`、`build-pr` 兼容 job；branch protection MUST 只要求 `ci-gate`。`ci-gate` MUST 在所有已触发的必需任务成功时成功，并在任一已触发的必需任务失败或未完成时失败；因范围未触发而跳过的组件 MUST 视为满足。

#### Scenario: 组件未触发
- **WHEN** 仅后端变更导致前端任务跳过
- **THEN** `ci-gate` 仍成功

#### Scenario: 必需任务失败
- **WHEN** 任一已触发的质量任务或镜像任务失败
- **THEN** `ci-gate` 失败

#### Scenario: 旧检查名移除
- **WHEN** 工作流运行
- **THEN** 不再产生 `test-mysql`、`test-mariadb` 或 `build-pr` 检查

### Requirement: CI 并行构建与镜像晋升
CI MUST 让依赖审计、Rust 静态检查、MySQL 8.4 与 MariaDB 11.8 集成测试、前端检查和 `sha-*` 镜像构建成为互不阻塞的独立任务，并按变更范围触发。`main` 与 `latest` MUST 仅在全部质量门禁成功后从同一 `sha-*` 镜像晋升；门禁失败 MUST NOT 移动这两个标签。PR MUST 仅在镜像输入变化时构建镜像。

#### Scenario: main 代码推送
- **WHEN** main 收到非文档提交
- **THEN** 测试与 `sha-*` 构建并行，门禁成功后晋升 `main` 与 `latest`

#### Scenario: 门禁失败
- **WHEN** 测试或镜像构建失败
- **THEN** 不晋升 `main` 与 `latest`

#### Scenario: 数据库兼容矩阵
- **WHEN** 后端变更触发集成测试
- **THEN** MySQL 8.4 与 MariaDB 11.8 的六个套件都运行

#### Scenario: PR 镜像输入未变
- **WHEN** PR 未改动 Dockerfile、compose、依赖锁文件或前端构建配置
- **THEN** 跳过 PR 镜像构建
