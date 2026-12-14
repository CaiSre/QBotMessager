## ADDED Requirements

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
