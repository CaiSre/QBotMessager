## Design Summary

把 CI 从「一个 MySQL job 串行跑审计、静态检查、集成测试和前端，测试结束后再构建镜像」改为按变更范围触发的并行拓扑：依赖审计、Rust 静态检查、MySQL/MariaDB 集成测试、前端检查和 `sha-*` 镜像构建各自独立并行，全部质量任务通过后再把同一镜像晋升为 `main` / `latest`。同时删除 `test-mysql`、`test-mariadb`、`build-pr` 兼容壳，只保留 `ci-gate` 作为 branch protection 的 required check。

## Alternatives Considered

### Alternative A: 只删除兼容壳并拆出审计
- **Approach**: 保留现有 job 主体，仅移除三个兼容壳，把 `rustsec/audit-check` 拆成独立 job。
- **Pros**: 改动最小，风险低；预计可省约 2.5 分钟。
- **Cons**: 镜像仍在全部测试结束后串行构建；后端/前端无关变更仍会跑全量任务；`test-mysql` 仍是长串行链。
- **Why not chosen**: 只能解决一个瓶颈，无法处理镜像串行和无关组件空跑。

### Alternative B: 并行质量任务 + 镜像分阶段
- **Approach**: 组件化路径检测；审计、Rust 静态检查、数据库矩阵、前端、PR 镜像构建并行；main 先并行构建 `sha-*`，门禁通过后再晋升 `main` / `latest`；删除兼容壳，只留 `ci-gate`。
- **Pros**: 直接压缩关键路径；保留 MySQL/MariaDB 覆盖；文档、后端-only、前端-only 提交按需执行；发布镜像与通过门禁的 sha 镜像完全一致。
- **Cons**: workflow 结构变化较大；branch protection 必须同步迁移；跳过任务的聚合逻辑需要仔细验证。
- **Why not chosen**: 作为选定方案。

### Alternative C: 直接削减覆盖
- **Approach**: 删除 MariaDB 矩阵和 PR 镜像构建，只保留 MySQL 与 main 构建。
- **Pros**: CI 分钟数和维护面最小。
- **Cons**: 丢失 MariaDB 兼容性验证；PR 阶段不再发现 Dockerfile/依赖打包问题；MariaDB 当前与 MySQL 并行，删除它并不会缩短关键路径。
- **Why not chosen**: 收益与风险不匹配，且违背保留质量覆盖的目标。

## Agreed Approach

采用 Alternative B。GitHub Actions 历史数据表明瓶颈不在 MariaDB 并行任务，而在单 job 串行链和镜像后置：

- 一次成功 main 运行总耗时约 8 分 55 秒；MySQL job 6 分 24 秒，其中依赖审计串行 2 分 27 秒；MariaDB 4 分 21 秒并行；镜像在测试后构建 2 分 25 秒。
- 一次 PR 运行总耗时约 11 分 12 秒；MySQL job 8 分 30 秒，MariaDB 3 分 34 秒并行；PR 镜像在测试后构建 2 分 34 秒。
- 前端 install/typecheck/build 合计约 18 秒，适合并行而不是挂在大 job 尾部。

目标拓扑：

```text
changes
├─ backend-audit        (backend 变更)
├─ backend-check        (backend 变更；fmt + clippy + unit)
├─ backend-it (mysql)   (backend 变更)
├─ backend-it (mariadb) (backend 变更，与 mysql 并行)
├─ frontend             (web 变更)
├─ image-pr             (PR 且镜像输入变更)
└─ image-build          (main / dispatch；只推 sha-*，与测试并行)
        │
quality-gate ────────────┘ (聚合测试类任务)
        │
image-promote (质量门禁通过后把 sha-* 晋升为 main/latest)
        │
ci-gate (唯一 required check)
```

## Key Decisions

- `changes` 输出 `backend`、`web`、`image`、`run_ci` 四个布尔值。未知非文档路径一律回退为全量门禁，避免新增根级代码或配置被静默漏检。
- 纯文档变更仍跳过重门禁，但 `ci-gate` 成功。
- 删除 `test-mysql`、`test-mariadb`、`build-pr` 兼容 job；branch protection 改为只要求 `ci-gate`。
- MySQL 8.4 与 MariaDB 11.8 都保留，使用同一套六个集成测试套件；两者在独立 runner 上并行，不缩短覆盖。
- 集成测试合并为一次 `cargo test` 调用，`MYSQL_URL` 只提供服务器与凭据，库名仍由测试代码按套件替换。
- 依赖审计、Rust 静态检查、数据库测试、前端检查互相独立；`backend-check` 不启动数据库服务。
- main / dispatch 的 `sha-*` 镜像与测试并行构建，只推内部 sha 标签；质量门禁通过后才由 `image-promote` 打 `main` / `latest`，失败时不会移动用户可见标签。
- PR 镜像构建只在 Dockerfile、`.dockerignore`、compose、依赖锁文件或构建配置变化时执行；普通业务代码 PR 由测试和 main 构建覆盖打包风险。
- `release.yml` 继续按 `sha-*` 晋升版本标签，不需要重新构建。

## Open Questions

无阻塞问题。评审时如希望进一步缩短耗时，可单独讨论是否引入 `cargo-nextest` 或把审计限制到依赖文件变更；本变更不默认引入新工具或降低安全覆盖。
