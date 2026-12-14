# CI 并行化与门禁收敛 Implementation Plan

> **For agentic workers:** This plan is executed by the OpenSpec `apply`
> phase. Use `subagent-driven-development` whenever subagent support is
> available (the default); use `executing-plans` only as a fallback when
> the platform has no subagent support. Workspace setup is handled by
> apply (`using-git-worktrees`); do not assume a fixed worktree path.

**Goal:** 删除旧兼容 job，把审计、Rust 检查、数据库矩阵、前端与镜像构建拆成按路径触发的并行任务，并用 `ci-gate` 作为唯一门禁。

**Architecture:** `changes` 输出 backend/web/image/run_ci；质量任务独立并行，`quality-gate` 按 flag 聚合；main 先并行构建 `sha-*`，门禁通过后由 `image-promote` 晋升 `main`/`latest`；`ci-gate` 只做最终聚合。

**Tech Stack:** GitHub Actions、Rust 1.100、Bun 1.4.5、MySQL 8.4、MariaDB 11.8、Docker Buildx/GHCR。

**Spec:** `openspec/changes/optimize-ci-pipeline/specs/platform-operations/spec.md`（设计依据：`brainstorm.md`、`design.md`、`tasks.md`）

## Global Constraints

- 保留 MySQL 8.4、MariaDB 11.8 与六个集成测试套件，不降低质量覆盖。
- 纯文档路径为 `*.md`、`openspec/*`、`docs/*`、`LICENSE`、`.env.example`；纯文档提交不得运行重门禁，但 `ci-gate` 必须成功。
- 未知非文档路径必须回退为 backend + web + image 全量任务。
- 删除 `test-mysql`、`test-mariadb`、`build-pr`，branch protection 只保留 `ci-gate`。
- `main` 与 `latest` 只能在质量门禁成功后从同一 `sha-*` 镜像晋升；失败不得移动这两个标签。
- `release.yml` 继续使用 `sha-${GITHUB_SHA::7}`，不重新构建。
- 不修改应用代码、API、数据库 schema、迁移、依赖或运行时配置。
- Rust 版本固定 `1.100`，Bun 版本固定 `1.4.5`。

---

## Task 1: 扩展 changes 范围检测

**Files:**
- Modify: `.github/workflows/ci.yml:29-82`（`changes` job）
- Test: `/tmp/ci-path-matrix.sh`（临时脚本，不提交）

**Interfaces:**
- Consumes: `github.event_name`、`github.event.before`、`github.sha`、`github.base_ref`
- Produces: job outputs `run_ci`、`backend`、`web`、`image`，取值只允许 `true` / `false`

- [ ] **Step 1: 写出期望的路径矩阵测试**

创建 `/tmp/ci-path-matrix.sh`，用与 workflow 相同的 `case` 逻辑验证六类输入：

```bash
#!/usr/bin/env bash
set -euo pipefail

check() {
  local input="$1" expect="$2" file
  local RUN_CI=false BACKEND=false WEB=false IMAGE=false
  while IFS= read -r file; do
    [ -z "$file" ] && continue
    case "$file" in
      *.md|openspec/*|docs/*|LICENSE|.env.example) continue ;;
    esac
    RUN_CI=true
    case "$file" in
      Dockerfile|.dockerignore|docker-compose.yml|backend/Cargo.toml|backend/Cargo.lock|web/package.json|web/bun.lock|web/next.config.ts|web/tsconfig.json|web/postcss.config.mjs)
        IMAGE=true ;;
    esac
    case "$file" in
      backend/*) BACKEND=true ;;
      web/*) WEB=true ;;
      .github/workflows/*) BACKEND=true; WEB=true; IMAGE=true ;;
      Dockerfile|.dockerignore|docker-compose.yml|backend/Cargo.toml|backend/Cargo.lock|web/package.json|web/bun.lock|web/next.config.ts|web/tsconfig.json|web/postcss.config.mjs) ;;
      *) BACKEND=true; WEB=true; IMAGE=true ;;
    esac
  done <<< "$input"
  local got="$RUN_CI $BACKEND $WEB $IMAGE"
  [ "$got" = "$expect" ] || {
    echo "FAIL: $input => $got, want $expect" >&2
    exit 1
  }
}

check "README.md
openspec/specs/foo/spec.md
docs/guide.md
LICENSE
.env.example" "false false false false"
check "backend/src/main.rs" "true true false false"
check "web/app/page.tsx" "true false true false"
check "Dockerfile" "true false false true"
check ".github/workflows/ci.yml" "true true true true"
check "Makefile" "true true true true"
echo "path matrix ok"
```

- [ ] **Step 2: 运行测试并确认当前逻辑失败**

Run: `bash /tmp/ci-path-matrix.sh`

Expected: 当前 `changes` 只输出 `run_ci`，测试逻辑或实现尚不存在，先记录失败点。

- [ ] **Step 3: 修改 changes job**

在 `changes` job 增加 `backend`、`web`、`image` outputs，并在 `Detect code changes` 中初始化四个布尔值；文档路径 `continue`，其余路径先置 `run_ci=true`，再按下面的分支设置组件：

```yaml
    outputs:
      run_ci: ${{ steps.scope.outputs.run_ci }}
      backend: ${{ steps.scope.outputs.backend }}
      web: ${{ steps.scope.outputs.web }}
      image: ${{ steps.scope.outputs.image }}
```

```bash
RUN_CI=false
BACKEND=false
WEB=false
IMAGE=false
while IFS= read -r file; do
  [ -z "$file" ] && continue
  case "$file" in
    *.md|openspec/*|docs/*|LICENSE|.env.example) continue ;;
  esac
  RUN_CI=true
  case "$file" in
    Dockerfile|.dockerignore|docker-compose.yml|backend/Cargo.toml|backend/Cargo.lock|web/package.json|web/bun.lock|web/next.config.ts|web/tsconfig.json|web/postcss.config.mjs)
      IMAGE=true ;;
  esac
  case "$file" in
    backend/*) BACKEND=true ;;
    web/*) WEB=true ;;
    .github/workflows/*) BACKEND=true; WEB=true; IMAGE=true ;;
    Dockerfile|.dockerignore|docker-compose.yml|backend/Cargo.toml|backend/Cargo.lock|web/package.json|web/bun.lock|web/next.config.ts|web/tsconfig.json|web/postcss.config.mjs) ;;
    *) BACKEND=true; WEB=true; IMAGE=true ;;
  esac
done <<< "$CHANGED"
echo "run_ci=$RUN_CI" >> "$GITHUB_OUTPUT"
echo "backend=$BACKEND" >> "$GITHUB_OUTPUT"
echo "web=$WEB" >> "$GITHUB_OUTPUT"
echo "image=$IMAGE" >> "$GITHUB_OUTPUT"
```

`workflow_dispatch` 分支直接输出四个 `true`；`before` 缺失或为零 SHA 时也输出四个 `true`。

- [ ] **Step 4: 重新运行路径矩阵**

Run: `bash /tmp/ci-path-matrix.sh`

Expected: `path matrix ok`

- [ ] **Step 5: 提交**

```bash
git add .github/workflows/ci.yml
git commit -m "ci: add component-aware change detection"
```

---

## Task 2: 拆分并行质量任务

**Files:**
- Modify: `.github/workflows/ci.yml`（删除 `quality-mysql`、`test-mysql`、`quality-mariadb`、`test-mariadb`，新增 `backend-audit`、`backend-check`、`backend-it`、`frontend`、`quality-gate`）

**Interfaces:**
- Consumes: `needs.changes.outputs.backend`、`needs.changes.outputs.web`、`needs.changes.outputs.run_ci`
- Produces: job results consumed by `quality-gate`；`quality-gate` result consumed by `ci-gate` 与 `image-promote`

- [ ] **Step 1: 先写聚合预期**

在 `/tmp/ci-path-matrix.sh` 追加一个纯 shell 的聚合断言，覆盖三种情况：

```bash
assert_gate() {
  local run_ci="$1" backend="$2" web="$3" audit="$4" check="$5" it="$6" frontend="$7"
  local ok=1
  [ "$run_ci" = "true" ] || ok=0
  if [ "$backend" = "true" ]; then
    [ "$audit" = "success" ] && [ "$check" = "success" ] && [ "$it" = "success" ] || ok=0
  fi
  if [ "$web" = "true" ]; then [ "$frontend" = "success" ] || ok=0; fi
  [ "$ok" = "1" ] || { echo "gate should fail: $*" >&2; exit 1; }
}
assert_gate true true false success success success skipped
assert_gate true false true skipped skipped skipped success
assert_gate false false false skipped skipped skipped skipped
echo "quality gate matrix ok"
```

- [ ] **Step 2: 运行并确认还没有对应 job**

Run: `bash /tmp/ci-path-matrix.sh`

Expected: 路径矩阵通过；`quality gate matrix ok` 证明判定规则本身成立，但 workflow 还没有这些 job。

- [ ] **Step 3: 新增独立审计与静态检查**

`backend-audit` 只依赖 `changes`，`if: needs.changes.outputs.backend == 'true'`，保留原 `rustsec/audit-check` 的 `working-directory: backend` 与两条 advisory 豁免。

`backend-check` 同样只在 backend 变化时运行，使用 Rust 1.100、`Swatinem/rust-cache`（`shared-key: backend`），依次执行：

```yaml
- name: Rust format
  working-directory: backend
  run: cargo fmt --all --check
- name: Rust clippy
  working-directory: backend
  run: cargo clippy --all-targets --all-features --locked -- -D warnings
- name: Rust test (unit)
  working-directory: backend
  run: cargo test --lib --all-features --locked
```

- [ ] **Step 4: 新增数据库矩阵 job**

用 `backend-it` matrix 替换原 MySQL/MariaDB 两个质量 job：

```yaml
  backend-it:
    needs: changes
    if: needs.changes.outputs.backend == 'true'
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
      matrix:
        include:
          - name: mysql
            image: mysql:8.4
            collation: utf8mb4_0900_ai_ci
            health_options: >-
              --health-cmd="mysqladmin ping -h 127.0.0.1 -uroot -prootpw"
              --health-interval=10s --health-timeout=5s --health-retries=12
          - name: mariadb
            image: mariadb:11.8
            collation: utf8mb4_unicode_ci
            health_options: >-
              --health-cmd="mariadb-admin ping -h 127.0.0.1 -uroot -prootpw"
              --health-interval=10s --health-timeout=5s --health-retries=12
    services:
      db:
        image: ${{ matrix.image }}
        env:
          MYSQL_ROOT_PASSWORD: rootpw
          MYSQL_DATABASE: qbot_test_auth
          MYSQL_USER: qbotmessager
          MYSQL_PASSWORD: testpw
          MARIADB_ROOT_PASSWORD: rootpw
          MARIADB_DATABASE: qbot_test_auth
          MARIADB_USER: qbotmessager
          MARIADB_PASSWORD: testpw
        ports:
          - 3306:3306
        options: ${{ matrix.health_options }}
```

`Prepare test databases` 用 `${{ matrix.collation }}` 创建 `qbot_test_auth` 之外的五个库并授权。集成测试只保留一个 env：

```yaml
- name: Rust test (integration)
  working-directory: backend
  env:
    MYSQL_URL: mysql://qbotmessager:${{ env.MYSQL_TEST_PASSWORD }}@127.0.0.1:3306/qbot_test_auth
  run: >-
    cargo test
    --test auth_it --test admin_it --test webhook_it
    --test bootstrap_it --test retention_it --test qbot_it
    --all-features --locked
```

MySQL 与 MariaDB 官方镜像分别识别 `MYSQL_*` / `MARIADB_*`；同一 service 同时设置两组同值变量，MySQL 忽略 `MARIADB_*`，MariaDB 以 `MARIADB_*` 优先，因此矩阵可以共用一份服务定义。

- [ ] **Step 5: 新增前端与 quality-gate**

`frontend` 只在 `web == 'true'` 时运行，保留 Bun 1.4.5、`bun install --frozen-lockfile`、typecheck、build。

`quality-gate` 使用 `if: always()`，先依赖 `changes`、`backend-audit`、`backend-check`、`backend-it`、`frontend`；Task 3 创建 `image-pr` 后再把它加入 `needs` 并启用对应判定。判定规则：

```bash
[ "$CHANGES" = "success" ] || { echo "changes: $CHANGES"; exit 1; }
if [ "$RUN_CI" != "true" ]; then echo "Docs-only change"; exit 0; fi
if [ "$BACKEND" = "true" ]; then
  [ "$AUDIT" = "success" ] || { echo "backend-audit: $AUDIT"; exit 1; }
  [ "$CHECK" = "success" ] || { echo "backend-check: $CHECK"; exit 1; }
  [ "$IT" = "success" ] || { echo "backend-it: $IT"; exit 1; }
fi
if [ "$WEB" = "true" ]; then
  [ "$FRONTEND" = "success" ] || { echo "frontend: $FRONTEND"; exit 1; }
fi
```

此步骤先不引用 `image-pr`，保证 Task 2 的提交本身是有效 workflow；Task 3 再把它加入 `needs` 和判定。

- [ ] **Step 6: 运行矩阵测试并提交**

Run: `bash /tmp/ci-path-matrix.sh`

Expected: `path matrix ok`、`quality gate matrix ok`

```bash
git add .github/workflows/ci.yml
git commit -m "ci: parallelize quality jobs"
```

---

## Task 3: 镜像并行构建与门禁后晋升

**Files:**
- Modify: `.github/workflows/ci.yml`（删除 `quality-build-pr`、`build`，新增 `image-pr`、`image-build`、`image-promote`、`ci-gate`）
- Verify: `.github/workflows/release.yml`（不修改，只验证 sha 标签格式）

**Interfaces:**
- `image-build` 输出 `image_tag`，格式必须为 `sha-<7 位十六进制>`
- `image-promote` 消费 `needs.image-build.outputs.image_tag`，产出 `main`/`latest` 或分支标签
- `ci-gate` 消费 `quality-gate`、`image-build`、`image-promote` 的 result

- [ ] **Step 1: 先断言标签格式**

Run: `printf 'sha-%s\n' "$(git rev-parse --short=7 HEAD)"`

Expected: 7 位短 sha 前缀 `sha-`；与 `release.yml` 的 `SOURCE="${TARGET}:sha-${GITHUB_SHA::7}"` 以及 metadata-action 的默认 short sha 长度一致。

- [ ] **Step 2: 新增 PR 镜像 job**

`image-pr`：

```yaml
  image-pr:
    needs: changes
    if: github.event_name == 'pull_request' && needs.changes.outputs.image == 'true'
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7
      - uses: docker/setup-buildx-action@f87e5991a6d7451dcb8d9637bfbc97413f497069 # v4
      - uses: docker/build-push-action@c3c9e263c25d99ce0380d002d59b67737d91b0dc # v7
        with:
          context: .
          push: false
          cache-from: type=gha
          cache-to: type=gha,mode=max
```

- [ ] **Step 3: 新增 sha 镜像构建**

`image-build` 只依赖 `changes`，在非 PR 且 `run_ci == 'true'` 时运行，与测试并行：

```yaml
  image-build:
    needs: changes
    if: github.event_name != 'pull_request' && needs.changes.outputs.run_ci == 'true'
    runs-on: ubuntu-latest
    permissions:
      contents: read
      packages: write
    outputs:
      image_tag: ${{ steps.meta.outputs.version }}
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7
      - uses: docker/setup-buildx-action@f87e5991a6d7451dcb8d9637bfbc97413f497069 # v4
      - uses: docker/login-action@8aa5831fb8d48d8f76594c7ddde61ae58019f550 # v4
        with:
          registry: ${{ env.REGISTRY }}
          username: ${{ github.actor }}
          password: ${{ secrets.GITHUB_TOKEN }}
      - name: Extract metadata
        id: meta
        uses: docker/metadata-action@dc802804100637a589fabce1cb79ff13a1411302 # v6
        with:
          images: ${{ env.REGISTRY }}/${{ env.IMAGE_NAME }}
          flavor: |
            latest=false
          tags: |
            type=sha,prefix=sha-
      - name: Build and push sha image
        uses: docker/build-push-action@c3c9e263c25d99ce0380d002d59b67737d91b0dc # v7
        with:
          context: .
          push: true
          tags: ${{ steps.meta.outputs.tags }}
          labels: ${{ steps.meta.outputs.labels }}
          cache-from: type=gha
          cache-to: type=gha,mode=max
```

- [ ] **Step 4: 新增门禁后晋升**

`image-promote` 依赖 `quality-gate` 与 `image-build`，两者成功才运行：

```yaml
  image-promote:
    needs: [quality-gate, image-build]
    if: >-
      always() && github.event_name != 'pull_request' &&
      needs.quality-gate.result == 'success' &&
      needs.image-build.result == 'success'
    runs-on: ubuntu-latest
    permissions:
      contents: read
      packages: write
    steps:
      - uses: docker/setup-buildx-action@f87e5991a6d7451dcb8d9637bfbc97413f497069 # v4
      - uses: docker/login-action@8aa5831fb8d48d8f76594c7ddde61ae58019f550 # v4
        with:
          registry: ${{ env.REGISTRY }}
          username: ${{ github.actor }}
          password: ${{ secrets.GITHUB_TOKEN }}
      - name: Promote validated image
        env:
          IMAGE_TAG: ${{ needs.image-build.outputs.image_tag }}
          DEFAULT_BRANCH: ${{ github.event.repository.default_branch }}
        run: |
          set -euo pipefail
          TARGET="ghcr.io/${GITHUB_REPOSITORY}"
          SOURCE="${TARGET}:${IMAGE_TAG}"
          docker buildx imagetools inspect "$SOURCE" >/dev/null
          TAGS=(-t "${TARGET}:${GITHUB_REF_NAME}")
          if [ "${GITHUB_REF_NAME}" = "${DEFAULT_BRANCH}" ]; then
            TAGS+=(-t "${TARGET}:latest")
          fi
          docker buildx imagetools create "${TAGS[@]}" "$SOURCE"
```

- [ ] **Step 5: 新增 ci-gate 并删除旧兼容 job**

先把 `image-pr` 加入 `quality-gate` 的 `needs`，并追加：

```bash
if [ "$EVENT" = "pull_request" ] && [ "$IMAGE" = "true" ]; then
  [ "$IMAGE_PR" = "success" ] || { echo "image-pr: $IMAGE_PR"; exit 1; }
fi
```

`ci-gate` 使用 `if: always()`，依赖 `changes`、`quality-gate`、`image-build`、`image-promote`：

```bash
[ "$CHANGES" = "success" ] || { echo "changes: $CHANGES"; exit 1; }
[ "$QUALITY" = "success" ] || { echo "quality-gate: $QUALITY"; exit 1; }
if [ "$RUN_CI" != "true" ]; then echo "Docs-only change"; exit 0; fi
if [ "$EVENT" != "pull_request" ]; then
  [ "$IMAGE_BUILD" = "success" ] || { echo "image-build: $IMAGE_BUILD"; exit 1; }
  [ "$IMAGE_PROMOTE" = "success" ] || { echo "image-promote: $IMAGE_PROMOTE"; exit 1; }
fi
```

删除 `test-mysql`、`test-mariadb`、`build-pr`、`quality-build-pr`，确认文件内不再出现旧 job 名。

- [ ] **Step 6: 验证 release 兼容并提交**

Run: `rg -n 'sha-|image-build|image-promote' .github/workflows/ci.yml .github/workflows/release.yml`

Expected: `ci.yml` 生成 `sha-<short>`；`release.yml` 仍查找同一格式。

```bash
git add .github/workflows/ci.yml
git commit -m "ci: build sha image in parallel and promote after gate"
```

---

## Task 4: 文档与 branch protection 迁移

**Files:**
- Modify: `CLAUDE.md:137-147`（CI 与发布章节）
- External: GitHub branch protection required checks

**Interfaces:**
- Consumes: 新 job 名 `ci-gate`
- Produces: 文档与远端配置一致，PR 不再等待旧 check

- [ ] **Step 1: 更新 CLAUDE.md**

把 CI 章节改为描述 `changes`、`backend-audit`、`backend-check`、`backend-it`、`frontend`、`image-pr`、`quality-gate`、`image-build`、`image-promote`、`ci-gate`；删除“旧 job 保留为兼容壳”的表述，明确 required check 只有 `ci-gate`。

- [ ] **Step 2: 更新 branch protection**

当前仓库未配置 branch protection。先让首个 PR 产出 `ci-gate`，再在 GitHub 仓库设置中创建只要求 `ci-gate` 的 main 保护规则；若后续发现已有规则，则改为替换并移除 `test-mysql`、`test-mariadb`、`build-pr`。

- [ ] **Step 3: 记录回滚**

在变更说明中写明：回滚时恢复旧 workflow，并把三个旧 check 加回 branch protection；无数据迁移。

- [ ] **Step 4: 提交**

```bash
git add CLAUDE.md openspec/changes/optimize-ci-pipeline
git commit -m "docs: describe parallel CI and single gate"
```

---

## Task 5: 静态验证与首次运行核对

**Files:**
- Verify: `.github/workflows/ci.yml`
- Verify: `.github/workflows/release.yml`
- Test: `/tmp/ci-path-matrix.sh`

**Interfaces:**
- Consumes: 最终 workflow
- Produces: YAML/needs/shell/path/gate 验证结果与首次运行耗时记录

- [ ] **Step 1: 校验 YAML 与 needs**

```bash
python3 - <<'PY'
import yaml
for p in ['.github/workflows/ci.yml', '.github/workflows/release.yml']:
    d = yaml.safe_load(open(p))
    jobs = d['jobs']
    for name, job in jobs.items():
        needs = job.get('needs', [])
        if isinstance(needs, str):
            needs = [needs]
        missing = [n for n in needs if n not in jobs]
        assert not missing, (p, name, missing)
    print(p, 'ok')
PY
```

Expected: 两个文件都输出 `ok`。

- [ ] **Step 2: 校验所有 shell 块**

```bash
python3 - <<'PY'
import yaml, subprocess, tempfile, os
for p in ['.github/workflows/ci.yml', '.github/workflows/release.yml']:
    d = yaml.safe_load(open(p))
    for jname, job in d['jobs'].items():
        for step in job.get('steps', []):
            script = step.get('run')
            if not script:
                continue
            with tempfile.NamedTemporaryFile('w', suffix='.sh', delete=False) as f:
                f.write(script)
                path = f.name
            r = subprocess.run(['bash', '-n', path], capture_output=True, text=True)
            os.unlink(path)
            assert r.returncode == 0, (p, jname, step.get('name'), r.stderr)
    print(p, 'shell ok')
PY
git diff --check
```

Expected: `shell ok` 与无 diff 格式错误。

- [ ] **Step 3: 跑路径与聚合矩阵**

Run: `bash /tmp/ci-path-matrix.sh`

Expected: `path matrix ok`、`quality gate matrix ok`

- [ ] **Step 4: 首个 PR 核对 required check**

推送一个仅文档 PR 与一个 backend-only PR，确认：

- 仅文档 PR 只有 `ci-gate` 等轻量 job，`ci-gate` 成功。
- backend-only PR 运行 `backend-audit`、`backend-check`、`backend-it (mysql)`、`backend-it (mariadb)`，跳过 `frontend`，`ci-gate` 成功。
- 检查列表不再出现 `test-mysql`、`test-mariadb`、`build-pr`。

- [ ] **Step 5: 首次 main 运行核对镜像时序**

合并一个非文档提交，确认：

- `image-build` 与 `backend-*` 并行启动，先产生 `sha-*`。
- `quality-gate` 成功后才出现 `image-promote`，随后 `main`、`latest` 指向同一 digest。
- 记录总耗时；预期从约 9 分钟降到测试关键路径（约 4-5 分钟）加晋升的秒级时间。

- [ ] **Step 6: 失败路径核对**

在一个临时分支制造一次失败测试或失败镜像构建，确认 `image-promote` 跳过、`main`/`latest` 未移动、`ci-gate` 失败；验证后删除临时分支与标签。

---

## Self-Review

- Spec coverage: 变更范围、单一门禁、并行构建与镜像晋升分别由 Task 1、Task 2/3、Task 3 覆盖；保留 MySQL/MariaDB 与六套件在 Task 2。
- Placeholder scan: 计划中的 action 引用均已写成文件内现有的完整 SHA，所有步骤都有具体命令或代码。
- Type consistency: `backend`/`web`/`image`/`run_ci` 输出、`quality-gate`、`image_tag`、`ci-gate` 的命名在 Task 1-3 保持一致。
