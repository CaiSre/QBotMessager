## 1. 变更范围与门禁骨架

- [x] 1.1 扩展 `changes` job 的输出为 `run_ci`、`backend`、`web`、`image`，保留文档路径跳过逻辑
- [x] 1.2 为未知非文档路径增加全量回退，确认 backend-only、web-only、image-only 与 CI 文件变更的 flag 结果
- [x] 1.3 删除 `test-mysql`、`test-mariadb`、`build-pr` 兼容 job
- [x] 1.4 新增 `quality-gate`，按 flag 检查已触发质量任务，未触发组件的 `skipped` 视为成功
- [x] 1.5 新增 `ci-gate`，聚合 `quality-gate`、`image-build`、`image-promote`，并保持纯文档提交成功

## 2. 并行质量任务

- [x] 2.1 把 `rustsec/audit-check` 拆成独立 `backend-audit` job，不启动数据库
- [x] 2.2 新增 `backend-check` job，运行 fmt、clippy 与单元测试，不启动数据库
- [x] 2.3 用 `backend-it` matrix 替换原 MySQL/MariaDB 质量 job，保留 MySQL 8.4 与 MariaDB 11.8
- [x] 2.4 在 `backend-it` 中保留六个套件与独立数据库，合并为一次 `cargo test` 调用并复用统一 `MYSQL_URL`
- [x] 2.5 为 `backend-check` 与 `backend-it` 配置统一 `Swatinem/rust-cache` shared key
- [x] 2.6 新增独立 `frontend` job，运行 `bun install --frozen-lockfile`、typecheck 与 build

## 3. 镜像构建与晋升

- [x] 3.1 新增 `image-pr`，仅在 PR 且 `image` flag 为真时构建，不推送
- [x] 3.2 新增 `image-build`，在 main / dispatch 上与测试并行构建并只推送 `sha-*`
- [x] 3.3 新增 `image-promote`，依赖 `quality-gate` 与 `image-build`，成功后晋升默认分支的 `main` / `latest`
- [x] 3.4 确认非默认分支手动 dispatch 只晋升分支名，不移动 `latest`
- [x] 3.5 核对 `release.yml` 的 `sha-${GITHUB_SHA::7}` 与 `image-build` 生成的标签格式一致

## 4. 文档与外部配置

- [x] 4.1 更新 `CLAUDE.md` 的 CI 与发布章节，说明新拓扑、并行 sha 构建、镜像晋升与 `ci-gate`
- [x] 4.2 仓库当前未配置 branch protection；待首个 PR 产出 `ci-gate` 后，创建仅要求 `ci-gate` 的 main 保护规则（或确认不启用）
- [x] 4.3 记录迁移顺序与回滚方式：先改 required check，再合并 workflow；回滚时恢复旧检查

## 5. 验证

- [x] 5.1 用 Python YAML 解析与脚本检查 `needs` 引用，确认所有 job 依赖存在
- [x] 5.2 对所有 `run:` 块执行 `bash -n`，并通过 `git diff --check`
- [x] 5.3 本地模拟文档、backend-only、web-only、image-only、CI 文件、未知根级文件六种 diff 的 flag 结果
- [x] 5.4 首个 PR 确认 `ci-gate` 出现在 required checks，且未触发组件时仍成功
- [x] 5.5 首次 main 运行确认 `sha-*` 先出现、`main` / `latest` 在门禁后晋升，并记录新旧墙钟时间（旧约 8m55s，新 4m33s；run 49283341727）
