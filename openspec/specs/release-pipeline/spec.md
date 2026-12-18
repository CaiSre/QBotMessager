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

### Requirement: Release-only 快速通道

push 到 `main` 的 release-only 提交 SHALL 满足全部条件：提交说明匹配 `chore(release)`、只修改 `backend/Cargo.toml`、`backend/Cargo.lock` 与 `web/package.json`、diff 只包含版本字段、三个文件的新版本号一致且相对父提交发生变化。新版本 SHALL 匹配 `X.Y.Z` 或 `X.Y.Z-prerelease`（如 `2.0.0-rc.1`）。命中时后端与前端质量检查 SHALL 跳过，`quality-gate` SHALL 快速通过，`image-build` SHALL 仍必须成功。

#### Scenario: release-only 版本提交

- **WHEN** push 提交说明为 `chore(release): ...`
- **AND** 只把三个版本文件更新为同一版本号
- **THEN** 后端与前端质量检查跳过
- **AND** 镜像构建仍执行且必须成功

#### Scenario: 夹带代码变更

- **WHEN** 提交说明为 `chore(release): ...`
- **AND** 变更包含版本文件之外的代码或配置
- **THEN** 不命中 release-only 快速通道，按完整质量门禁执行

#### Scenario: 版本号不一致

- **WHEN** 提交说明与文件集合匹配 release-only
- **AND** 任一版本文件与其他文件版本号不同
- **THEN** 不命中 release-only 快速通道，按完整质量门禁执行

#### Scenario: 预发布版本

- **WHEN** release-only 提交把版本号更新为 `2.0.0-rc.1`
- **THEN** 快速通道识别该版本号
- **AND** 后续 Git tag 为 `v2.0.0-rc.1`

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

CI SHALL 在 MySQL 8.4 与 MariaDB 11.8 上分别创建 `qbot_test_{auth,admin,webhook,bootstrap,retention,qqbot,delivery,wechat}` 八个数据库，并运行八套集成测试。MySQL SHALL 使用 `utf8mb4_0900_ai_ci`，MariaDB SHALL 使用 `utf8mb4_unicode_ci`。

#### Scenario: MySQL 矩阵

- **WHEN** 运行 MySQL 8.4 任务
- **THEN** 八个套件全部针对独立数据库执行

#### Scenario: MariaDB 矩阵

- **WHEN** 运行 MariaDB 11.8 任务
- **THEN** 八个套件全部针对独立数据库执行，并使用 MariaDB 排序规则

### Requirement: 前端质量检查

CI SHALL 执行 `bun install --frozen-lockfile`、`bun run typecheck` 与 `bun run build`。

#### Scenario: 锁文件不一致

- **WHEN** `bun.lock` 与 `package.json` 不一致
- **THEN** `bun install --frozen-lockfile` 失败

#### Scenario: 类型检查失败

- **WHEN** TypeScript 类型检查报错
- **THEN** `frontend` 任务失败

### Requirement: PR 镜像构建

PR SHALL 在 `changes` 判定 `image=true` 时运行 `image-pr`；该判定覆盖镜像与构建输入、workflow 文件以及未知非文档路径兜底。`image-pr` SHALL 构建镜像并加载到本地（不打 `latest` 等共享标签，临时标签 `qbotmessager:ci-smoke`）执行运行时契约冒烟，但 SHALL NOT 推送。冒烟 SHALL 校验：默认用户 uid 为 10001、用户名为 `qbot`、`/app/qbotmessager` 可执行、`/app/web/index.html` 存在、镜像内 `wget` 可用，且镜像 `HEALTHCHECK` 使用 `wget` 请求 `/readyz`。

#### Scenario: 仅改后端逻辑

- **WHEN** PR 没有修改镜像相关输入
- **THEN** `image-pr` 不运行

#### Scenario: 修改 Dockerfile

- **WHEN** PR 修改 Dockerfile
- **THEN** `image-pr` 构建镜像、加载并验证运行时契约，但不推送

#### Scenario: 运行镜像契约失败

- **WHEN** 构建后镜像的默认用户、二进制、静态首页、`wget` 或 `HEALTHCHECK` 不符合契约
- **THEN** `image-pr` 失败并阻止质量门禁通过

#### Scenario: 前端产物缺失

- **WHEN** 镜像构建阶段没有生成 `out/index.html`
- **THEN** 镜像构建失败

### Requirement: 质量门禁聚合

`quality-gate` SHALL 聚合 `changes`、`backend-audit`、`backend-check`、`backend-it`、`frontend` 与 `image-pr`。文档-only 允许跳过；后端触发时 audit/check/it 必须 success；前端触发时 frontend 必须 success；未触发组件允许 skipped。

#### Scenario: 后端失败

- **WHEN** 任一后端检查失败
- **THEN** `quality-gate` 失败

#### Scenario: 文档-only

- **WHEN** 变更判定为纯文档
- **THEN** 未触发的重门禁为 skipped，质量门禁仍通过

### Requirement: 镜像构建

非 PR 运行且 `run_ci=true` 时，`image-build` SHALL 在 `quality-gate` 成功后构建并推送镜像到 GHCR：非默认分支只打 `GITHUB_REF_NAME`，默认分支额外打 `latest`。构建 SHALL 不生成 `sha-*` 标签，并把镜像 digest 与 commit SHA 写入 `image-metadata` artifact，保留 90 天。

#### Scenario: main 推送

- **WHEN** main 上的质量门禁通过
- **THEN** 系统构建并推送 `main` 与 `latest` 镜像
- **AND** digest 与 commit SHA 被写入 `image-metadata` artifact

#### Scenario: 非默认分支

- **WHEN** 非默认分支上的质量门禁与构建通过
- **THEN** 只打该分支名标签，不移动 `latest`

### Requirement: 最终 CI 门禁

`ci-gate` SHALL 是唯一 required check，聚合 `changes`、`quality-gate`、`image-build` 与 `release-tag`。文档-only 允许跳过后端、前端与镜像门禁；非 PR 运行要求 `image-build` success；release-only 提交还要求 `release-tag` success。

#### Scenario: 非 PR 缺镜像

- **WHEN** 非 PR 运行没有成功构建镜像
- **THEN** `ci-gate` 失败

#### Scenario: 文档-only

- **WHEN** 变更判定为纯文档
- **THEN** `ci-gate` 允许镜像门禁 skipped

### Requirement: 自动 Release Tag

release-only 提交的 `image-build` 成功后，CI SHALL 创建 annotated Git tag `v<version>` 并通过 `workflow_dispatch` 触发 Release workflow。若 tag 已存在且指向同一 commit，CI SHALL 允许重复 dispatch；若指向其他 commit，CI SHALL 失败。`GITHUB_TOKEN` 的 tag push 不用于触发 workflow， SHALL 以显式 `workflow_dispatch` 保证 Release workflow 启动。

该流程不要求 `main` 与 `latest` 在 Release 完成时仍指向同一 digest；并发 main 构建可以移动浮动标签，版本镜像 SHALL 以 `image-metadata` artifact 中的 digest 为准。

#### Scenario: 稳定版自动发布

- **WHEN** release-only 提交版本号为 `2.0.0`
- **THEN** CI 创建 `v2.0.0` 并触发 Release workflow

#### Scenario: 预发布自动发布

- **WHEN** release-only 提交版本号为 `2.0.0-rc.1`
- **THEN** CI 创建 `v2.0.0-rc.1` 并触发 Release workflow

#### Scenario: tag 指向冲突

- **WHEN** `v<version>` 已存在且指向其他 commit
- **THEN** `release-tag` 失败，`ci-gate` 失败

### Requirement: Tag 发布

`vX.Y.Z` 或 `vX.Y.Z-prerelease` tag 的 push 或 `workflow_dispatch` SHALL 触发发布：先确认 tag commit 是 `origin/main` 的祖先；再校验去掉 `v` 前缀后的 tag 版本与 `backend/Cargo.toml` 的 `version`、`backend/Cargo.lock` 中包名为项目名的唯一版本以及 `web/package.json` 的 `version` 完全一致，不一致时拒绝发布且不等待 CI、不创建标签；随后轮询最多 60 次、每次 30 秒等待该 commit 的 main CI success；再按成功 CI run ID 下载 `image-metadata` artifact，校验 artifact 中的 commit SHA 与 tag commit 一致，并用 digest 引用同一镜像打版本标签，不得重新构建。稳定版 SHALL 额外打 `minor` 标签，预发布 SHALL 只打完整版本标签。

#### Scenario: tag 不在 main

- **WHEN** tag commit 不是 `origin/main` 的祖先
- **THEN** 发布失败

#### Scenario: 版本文件不一致

- **WHEN** tag 版本与 `backend/Cargo.toml`、`backend/Cargo.lock` 中项目包版本或 `web/package.json` 任一不一致（或 `Cargo.lock` 中项目包不唯一）
- **THEN** 发布失败，不下载 artifact、不移动或创建镜像标签

#### Scenario: main CI 未完成

- **WHEN** main CI 在轮询窗口内未成功
- **THEN** 发布失败，不构建新镜像

#### Scenario: 稳定版发布

- **WHEN** 发布稳定版 tag
- **THEN** artifact digest 指向的镜像被标记为完整版本与 `minor`

### Requirement: Package 清理

Package 清理 SHALL 只通过手动 `Package Cleanup` workflow 执行，默认 dry-run。候选 SHALL 同时满足：无 tag、未被任何现有 tag 的 manifest 引用、创建时间超过 `image-metadata` artifact 的 90 天保留期。实际删除 SHALL 要求具有 Packages 删除权限的 `PACKAGE_CLEANUP_TOKEN`，且输入 `delete-untagged` 确认。

#### Scenario: dry-run

- **WHEN** 手动触发 Package 清理且保持 dry-run
- **THEN** 只输出候选版本，不执行删除

#### Scenario: 引用保护

- **WHEN** untagged 版本是任一现有 tag 的平台子 manifest
- **THEN** 该版本不会被列为删除候选

#### Scenario: 过期孤儿版本

- **WHEN** untagged 版本未被保留 tag 引用且创建时间超过 90 天 artifact 保留期
- **THEN** 该版本可被列为删除候选

### Requirement: 容器镜像构建

Dockerfile SHALL 使用多阶段构建：Bun 构建前端并检查 `out/index.html`，Rust 以 musl 静态构建并 strip，构建阶段 SHALL 通过 `readelf -l` 断言最终二进制不存在 `INTERP` 段（确认为静态链接）；Alpine 运行时只保留二进制与静态产物，并安装 `ca-certificates` 与 `tzdata`。运行用户 SHALL 为非 root 用户 `qbot`（uid 10001），镜像 SHALL 含 `wget`，HEALTHCHECK SHALL 用 `wget` 请求 `http://127.0.0.1:$PORT/readyz`。README 的镜像运行自检清单 SHALL 记录 uid/用户、二进制、静态首页、`wget` 与 `HEALTHCHECK` 的本地验证命令。

#### Scenario: 前端产物缺失

- **WHEN** 前端构建没有生成 `out/index.html`
- **THEN** 镜像构建失败

#### Scenario: 二进制非静态链接

- **WHEN** 构建出的二进制包含 `INTERP` 程序头
- **THEN** 镜像构建失败

#### Scenario: 运行镜像

- **WHEN** 容器启动
- **THEN** 进程以用户 `qbot`（uid 10001）运行，镜像内含可执行二进制、`/app/web/index.html` 与 `wget`，健康检查访问 `/readyz`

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
