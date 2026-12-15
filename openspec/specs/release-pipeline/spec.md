# release-pipeline Specification

<!-- 基线证据：.github/workflows/ci.yml、release.yml、Dockerfile、docker-compose.yml、backend/.cargo/audit.toml、README.md（HEAD 7930841） -->

## Purpose

定义持续集成的变更判定与质量门禁、镜像构建与晋升、tag 发布流程，以及容器镜像与 compose 的运行约束。

## Requirements

### Requirement: CI 触发与变更判定

CI SHALL 在 push `main`、PR 到 `main` 与 `workflow_dispatch` 时触发，同一 ref 的并发运行 SHALL 取消旧运行。文档路径（`*.md`、`openspec/*`、`docs/*`、`LICENSE`、`.env.example`）SHALL 跳过重门禁；未知非文档路径 SHALL 按全量运行；workflow 文件变更 SHALL 同时触发后端、前端与镜像检查。

#### Scenario: 纯文档改动

- **WHEN** PR 只修改 Markdown 或 OpenSpec 文档
- **THEN** 后端、前端与镜像重门禁可以跳过，质量门禁仍通过

#### Scenario: 未知路径

- **WHEN** PR 修改了无法归类的非文档文件
- **THEN** CI 宁可运行全部重门禁

#### Scenario: workflow 变更

- **WHEN** PR 修改 `.github/workflows/*`
- **THEN** 后端、前端与镜像检查都被触发

### Requirement: 工具链版本固定

CI SHALL 使用 Bun 1.4.5 与 Rust 1.100，并与 Dockerfile 保持一致；测试数据库密码 SHALL 使用 `testpw`。

#### Scenario: 版本一致性

- **WHEN** CI 与 Dockerfile 构建
- **THEN** 两者使用相同的 Bun 与 Rust 主版本

### Requirement: 后端安全审计

CI SHALL 运行 rustsec `audit-check`，并显式豁免 `RUSTSEC-2026-0594` 与 `RUSTSEC-2026-0543`，与 `backend/.cargo/audit.toml` 保持一致。

#### Scenario: 新增未豁免漏洞

- **WHEN** 依赖审计发现新的未豁免 advisory
- **THEN** `backend-audit` 失败

#### Scenario: 已知豁免

- **WHEN** 只出现两个已说明的豁免 advisory
- **THEN** 审计通过

### Requirement: 后端质量检查

CI SHALL 执行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features --locked -- -D warnings` 与 `cargo test --lib --all-features --locked`。

#### Scenario: 格式错误

- **WHEN** 代码未通过 `cargo fmt --check`
- **THEN** `backend-check` 失败

#### Scenario: Clippy 警告

- **WHEN** Clippy 产生警告
- **THEN** `backend-check` 因 `-D warnings` 失败

### Requirement: 后端集成测试矩阵

CI SHALL 在 MySQL 8.4 与 MariaDB 11.8 上分别创建 `qbot_test_{auth,admin,webhook,bootstrap,retention,qqbot}` 六个数据库，并运行六套集成测试。MySQL SHALL 使用 `utf8mb4_0900_ai_ci`，MariaDB SHALL 使用 `utf8mb4_unicode_ci`。

#### Scenario: MySQL 矩阵

- **WHEN** 运行 MySQL 8.4 任务
- **THEN** 六个套件全部针对独立数据库执行

#### Scenario: MariaDB 矩阵

- **WHEN** 运行 MariaDB 11.8 任务
- **THEN** 六个套件全部针对独立数据库执行，并使用 MariaDB 排序规则

### Requirement: 前端质量检查

CI SHALL 执行 `bun install --frozen-lockfile`、`bun run typecheck` 与 `bun run build`。

#### Scenario: 锁文件不一致

- **WHEN** `bun.lock` 与 `package.json` 不一致
- **THEN** `bun install --frozen-lockfile` 失败

#### Scenario: 类型检查失败

- **WHEN** TypeScript 类型检查报错
- **THEN** `frontend` 任务失败

### Requirement: PR 镜像构建

PR SHALL 只在 Dockerfile、compose、依赖锁文件或前端构建配置变化时运行 `image-pr`，且只构建不推送。

#### Scenario: 仅改后端逻辑

- **WHEN** PR 没有修改镜像相关输入
- **THEN** `image-pr` 不运行

#### Scenario: 修改 Dockerfile

- **WHEN** PR 修改 Dockerfile
- **THEN** `image-pr` 构建镜像但不推送

### Requirement: 质量门禁聚合

`quality-gate` SHALL 聚合 `changes`、`backend-audit`、`backend-check`、`backend-it`、`frontend` 与 `image-pr`。文档-only 允许跳过；后端触发时 audit/check/it 必须 success；前端触发时 frontend 必须 success；未触发组件允许 skipped。

#### Scenario: 后端失败

- **WHEN** 任一后端检查失败
- **THEN** `quality-gate` 失败

#### Scenario: 文档-only

- **WHEN** 变更判定为纯文档
- **THEN** 未触发的重门禁为 skipped，质量门禁仍通过

### Requirement: 镜像构建

非 PR 运行且 `run_ci=true` 时，`image-build` SHALL 构建并推送 `sha-${GITHUB_SHA::7}` 到 GHCR，不得移动 `main` 或 `latest`。

#### Scenario: main 推送

- **WHEN** main 上的质量门禁通过
- **THEN** 系统构建并推送 sha 镜像

#### Scenario: 构建阶段

- **WHEN** 镜像刚构建完成
- **THEN** `main` 与 `latest` 标签仍指向旧镜像

### Requirement: 镜像晋升

`quality-gate` 与 `image-build` 都成功后，`image-promote` SHALL 把同一 `sha-*` 镜像晋升为 `GITHUB_REF_NAME`，默认分支额外打 `latest`；SHALL 只使用 `imagetools create`，不得重新构建。

#### Scenario: 默认分支

- **WHEN** main 的质量门禁与构建都成功
- **THEN** sha 镜像被晋升为 `main` 与 `latest`

#### Scenario: 非默认分支

- **WHEN** 其他分支完成晋升
- **THEN** 只打该分支名标签，不移动 `latest`

### Requirement: 最终 CI 门禁

`ci-gate` SHALL 是唯一 required check，聚合 `changes`、`quality-gate`、`image-build` 与 `image-promote`。文档-only 允许跳过后端、前端与镜像门禁；非 PR 运行要求 `image-build` 与 `image-promote` 都 success。

#### Scenario: 非 PR 缺镜像

- **WHEN** 非 PR 运行没有成功构建或晋升镜像
- **THEN** `ci-gate` 失败

#### Scenario: 文档-only

- **WHEN** 变更判定为纯文档
- **THEN** `ci-gate` 允许镜像门禁 skipped

### Requirement: Tag 发布

`v*` tag SHALL 触发发布：先确认 tag commit 是 `origin/main` 的祖先，再轮询最多 60 次、每次 30 秒等待该 commit 的 main CI success；随后复用已有 `sha-*` 镜像打版本标签，不得重新构建。稳定版 SHALL 额外打 `minor` 标签，预发布 SHALL 只打完整版本标签。

#### Scenario: tag 不在 main

- **WHEN** tag commit 不是 `origin/main` 的祖先
- **THEN** 发布失败

#### Scenario: main CI 未完成

- **WHEN** main CI 在轮询窗口内未成功
- **THEN** 发布失败，不构建新镜像

#### Scenario: 稳定版发布

- **WHEN** 发布稳定版 tag
- **THEN** 已有 sha 镜像被标记为完整版本与 `minor`

### Requirement: 容器镜像构建

Dockerfile SHALL 使用多阶段构建：Bun 构建前端并检查 `out/index.html`，Rust 以 musl 静态构建并 strip，Alpine 运行时只保留二进制与静态产物。运行用户 SHALL 为非 root uid 10001，HEALTHCHECK SHALL 请求 `/readyz`。

#### Scenario: 前端产物缺失

- **WHEN** 前端构建没有生成 `out/index.html`
- **THEN** 镜像构建失败

#### Scenario: 运行镜像

- **WHEN** 容器启动
- **THEN** 进程以 uid 10001 运行，健康检查访问 `/readyz`

### Requirement: Compose 运行约束

compose SHALL 使用 MySQL 8.4 并配置健康检查；应用 SHALL 使用 `restart: unless-stopped`、只读根文件系统、`no-new-privileges`、`cap_drop: ALL` 与 `tmpfs /tmp`；默认只发布到 `127.0.0.1`；停止宽限 SHALL 为 30 秒。

#### Scenario: 应用容器启动

- **WHEN** compose 启动应用
- **THEN** 根文件系统只读，能力全部丢弃，`/tmp` 为临时文件系统

#### Scenario: 停止应用

- **WHEN** 编排停止应用容器
- **THEN** 最多等待 30 秒完成优雅关停

### Requirement: 版本同步

发版时 SHALL 同步更新 `backend/Cargo.toml`、`backend/Cargo.lock` 与 `web/package.json` 的版本号；修改 `Cargo.toml` 后 SHALL 运行一次不带 `--locked` 的 `cargo check` 刷新锁文件。

#### Scenario: 版本不一致

- **WHEN** 前后端版本号不一致
- **THEN** 发版流程视为未完成

#### Scenario: 刷新锁文件

- **WHEN** 修改 `Cargo.toml` 版本
- **THEN** 运行 `cargo check` 更新 `Cargo.lock`
