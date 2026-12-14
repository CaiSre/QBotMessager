## Context

现有 `.github/workflows/ci.yml` 在一次 main 运行中把依赖审计、Rust fmt/clippy、单元测试、六个 MySQL 集成测试和前端构建全部塞进 `quality-mysql`，再由兼容壳 `test-mysql` 汇总；MariaDB 只跑集成测试；测试全部结束后才进入 `build`。历史运行数据显示：

- main 成功运行总耗时约 8 分 55 秒：MySQL job 6 分 24 秒（其中依赖审计 2 分 27 秒、测试约 2 分 9 秒、前端约 18 秒），MariaDB 4 分 21 秒并行，镜像构建 2 分 25 秒后置。
- PR 成功运行约 11 分 12 秒：MySQL job 8 分 30 秒，MariaDB 3 分 34 秒并行，PR 镜像构建 2 分 34 秒后置。

因此优化重点不是删除 MariaDB（它与 MySQL 并行，不在关键路径），而是拆开单 job 串行链、把镜像构建前移，并按路径跳过无关组件。文档提交已经能跳过重门禁，本次保留该行为。

## Goals / Non-Goals

**Goals:**

- 把依赖审计、Rust 静态检查、数据库集成测试、前端检查和镜像构建改为可并行的独立 job。
- 按 backend / web / image 变更范围触发任务；未知非文档路径回退全量门禁。
- 删除 `test-mysql`、`test-mariadb`、`build-pr` 兼容 job，只保留 `ci-gate` 作为 required check。
- main 的 `sha-*` 镜像与测试并行构建，质量门禁通过后才晋升 `main` / `latest`。
- 保留 MySQL 8.4、MariaDB 11.8、六个集成测试套件和全部现有安全检查。

**Non-Goals:**

- 不修改应用代码、API、数据库 schema、迁移或运行时配置。
- 不删除 MariaDB 矩阵，不缩小集成测试范围，不关闭依赖审计。
- 不引入第三方 CI 服务、`cargo-nextest` 或新的运行时依赖。
- 不修改 `release.yml` 的版本标签语义；它仍从 `sha-*` 晋升版本标签。

## Decisions

### 1. 单一聚合门禁

删除三个兼容 job，`ci-gate` 成为 branch protection 的唯一 required check。`ci-gate` 自身不跑质量任务，只根据 `changes` 的范围输出和 `quality-gate` / `image-*` 的结果判定。未触发的组件必须显式视为满足，不能因为 job 是 `skipped` 就失败。

选择理由：兼容壳只服务旧 required check，保留它们会继续产生空 job 和重复状态；单一门禁让「哪些任务属于本次运行」由 `changes` 输出决定。

### 2. 组件化路径检测

`changes` 输出 `run_ci`、`backend`、`web`、`image`：

- 文档：`*.md`、`openspec/*`、`docs/*`、`LICENSE`、`.env.example`，不触发任何重任务。
- 后端：`backend/*`，触发审计、Rust 检查和数据库矩阵。
- 前端：`web/*`，触发 Bun install/typecheck/build。
- 镜像输入：`Dockerfile`、`.dockerignore`、`docker-compose.yml`、`backend/Cargo.toml`、`backend/Cargo.lock`、`web/package.json`、`web/bun.lock`、`web/next.config.ts`、`web/tsconfig.json`、`web/postcss.config.mjs`，触发 PR 镜像构建。
- CI 工作流文件及未知非文档路径：错误地少跑比多跑更危险，因此回退为 backend + web + image 全开。

选择理由：文档判定已经存在；扩展同一段 git diff 逻辑比引入 paths-filter 依赖更可控，也能保证 `ci-gate` 始终有结果。

### 3. 质量任务拆分

- `backend-audit`：独立运行 `rustsec/audit-check`，不启动数据库。
- `backend-check`：Rust toolchain、fmt、clippy、单元测试，不启动数据库。
- `backend-it`：matrix `mysql:8.4` / `mariadb:11.8`，各自启动数据库服务并运行六个集成测试套件。
- `frontend`：Bun install、typecheck、build。
- `image-pr`：PR 且 image 范围命中时并行构建，不推送。

`backend-check` 与 `backend-it` 使用相同的 Rust 缓存 shared key；`backend-it` 的两个矩阵任务并行。集成测试保留每个套件独立数据库，但 `MYSQL_URL` 只提供服务器与凭据，测试代码继续用 `with_database` 替换库名；六个 `--test` 目标合并为一次 cargo 调用，减少重复 cargo 启动。

选择理由：历史数据显示审计是最大的串行块；前端只有约 18 秒，但仍不应挂在一个 6 分钟 job 的尾部。数据库矩阵已经并行，保留它不会增加关键路径。

### 4. 镜像构建与晋升

main / dispatch 上：

1. `image-build` 只依赖 `changes`，与测试并行，构建并推送 `sha-<short>` 标签。
2. 测试类任务由 `quality-gate` 聚合。
3. `image-promote` 依赖 `quality-gate` 与 `image-build`，两者都成功后才用 `docker buildx imagetools create` 把同一 sha 镜像打上 `main` 与 `latest`（非默认分支 dispatch 只打分支名）。
4. `ci-gate` 要求 `quality-gate`、`image-build`、`image-promote` 全部成功。

选择理由：镜像构建是 2.5 分钟级的固定成本，前置到与测试并行可以把关键路径压到测试本身；先推 sha 不会移动用户可见标签，失败时只留下不可见的内部标签。

PR 上只保留 `image-pr`，且仅在镜像输入变化时执行；普通业务代码 PR 由测试与 main 构建覆盖，避免每个 PR 都多花 2.5 分钟重复打包。

### 5. 保留 release 语义

`release.yml` 继续查找 `sha-${GITHUB_SHA::7}` 并晋升为版本标签。`image-build` 使用 metadata-action 的 `type=sha,prefix=sha-` 生成同样的短 sha 标签，因此 release 不需要改逻辑；只需在首次发布前验证标签格式一致。

## Risks / Trade-offs

- [branch protection 迁移窗口] → 合并前先把 required check 改为 `ci-gate`，并删除三个旧 check；否则旧 check 永远不会出现，PR 会一直等待。任务清单把该步骤列为阻塞项。
- [跳过任务聚合错误] → `quality-gate` 按 `backend` / `web` / `image` 标志逐项检查，未触发组件才允许 `skipped`；用本地 diff 矩阵覆盖文档、backend-only、web-only、image-only、未知路径五种情况。
- [失败提交仍推送 sha 镜像] → 只推内部 `sha-*`，不移动 `main` / `latest`；release 也要求 main CI 成功，因此不会被误用。若需要清理，可后续单独加保留策略。
- [路径过滤漏掉新目录] → 未知非文档路径回退全量门禁，宁可多跑不可漏跑。
- [缓存跨 job 不共享] → `Swatinem/rust-cache` 使用统一 `shared-key`；首次运行可能仍冷缓存，优化效果以第二次运行起为准。
- [合并 cargo test 调用改变隔离] → 六个套件仍使用各自数据库，cargo 默认顺序执行测试二进制；若出现并行冲突，退回六个独立 `cargo test --test` 步骤，不影响整体并行拓扑。
- [PR 镜像覆盖降低] → 仅对镜像输入变化构建；main 仍对每个非文档提交构建，打包问题最迟在 main 暴露。该取舍在评审时可调整。

## Migration Plan

1. 仓库当前没有 branch protection：先在首个 PR 上让 `ci-gate` 产生，再创建只要求 `ci-gate` 的 main 保护规则；若之后发现已有规则，则改为替换旧 check。
2. 合并 workflow 变更；首个 PR 用于确认 `ci-gate` 能出现在检查列表并按范围成功。
3. 合并后观察一次 main 运行：确认 `sha-*` 先出现、`main` / `latest` 在门禁后晋升，记录新墙钟时间。
4. 回滚：恢复旧 workflow 与三个 required check 即可；无数据库或应用状态需要迁移。

## Open Questions

无阻塞问题。PR 镜像输入清单与是否引入 `cargo-nextest` 可在评审时单独决定；本设计默认不扩大范围。
