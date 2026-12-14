## Why

当前 CI 关键路径约 9 到 11 分钟：依赖审计在 MySQL job 内串行约 2.5 分钟，镜像又在全部测试结束后构建约 2.5 分钟；后端或前端任一变更都会触发整套任务，三个兼容 job 也只为旧 branch protection 服务。拆分并行链路并按变更范围触发，可以在不降低 MySQL/MariaDB 覆盖的前提下明显缩短墙钟时间。

## What Changes

**CI 任务拓扑**
- From: `test-mysql` 串行执行审计、fmt、clippy、单元测试、六个集成测试和前端；测试结束后才构建镜像。
- To: 审计、Rust 静态检查、MySQL/MariaDB 集成测试、前端检查独立并行；PR 镜像构建与测试并行；main 的 `sha-*` 镜像构建与测试并行，门禁通过后再晋升 `main` / `latest`。
- Reason: 消除审计与镜像两个约 2.5 分钟的串行段，并让无关组件不空跑。
- Impact: `.github/workflows/ci.yml` 的任务拓扑变化；应用运行时不变。

**变更范围检测**
- From: 仅区分「文档」与「非文档」，任何非文档变更都跑全部任务。
- To: 额外输出 backend、web、image 范围；纯文档跳过重门禁，后端-only 跳过前端，前端-only 跳过 Rust 与数据库测试，未知非文档路径回退全量门禁。
- Reason: 缩短单侧变更的等待时间，同时保留 fail-safe。
- Impact: 后端/前端开发者会看到更少的无关检查；`ci-gate` 仍是唯一聚合入口。

**兼容 job 与镜像发布**
- From: 保留 `test-mysql`、`test-mariadb`、`build-pr` 兼容壳；main / latest 由构建 job 直接推送。
- To: 删除兼容壳，仅保留 `ci-gate` 作为 required check；main / latest 只在质量门禁成功后由 `sha-*` 晋升，PR 镜像仅镜像输入变化时构建。
- Reason: 减少空 job 与重复构建，确保用户可见标签只指向已通过门禁的同一镜像。
- Impact: 需要在合并前把 branch protection 的 required check 改为 `ci-gate`；`release.yml` 的 sha 晋升逻辑保持兼容。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `platform-operations`: 新增 CI 变更范围选择、单一聚合门禁、并行构建与镜像晋升要求。

## Impact

- CI：`.github/workflows/ci.yml` 全面调整；`.github/workflows/release.yml` 仅验证与现有 `sha-*` 标签兼容，原则上不改。
- 文档：`CLAUDE.md` 的 CI 与发布说明同步更新。
- 外部配置：GitHub branch protection 的 required check 从三个旧 job 改为 `ci-gate`，需在合并前完成。
- 运行时：无 API、数据库 schema、依赖或应用行为变化。
- 质量覆盖：保留 MySQL 8.4、MariaDB 11.8、六个集成测试套件、Rust 审计、fmt、clippy、单元测试与前端 typecheck/build。
