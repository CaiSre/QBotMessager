# Spec Delta

## MODIFIED Requirements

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
