#!/usr/bin/env python3
"""读取 workflow 中的真实内联脚本并在临时环境自测。

不复制 workflow 逻辑：每次运行都从 .github/workflows/*.yml 提取实际执行的
run 片段，在临时 git 仓库或最小 mock 命令（gh/curl/docker/date）下执行，覆盖：
- ci.yml 的变更范围与 release-only 判定矩阵
- release.yml 的 tag 版本校验、三文件一致性、minor 预发布标签晋级
- package-cleanup.yml 的多页聚合、org/users 路径、90 天边界与删除确认

仅依赖 Python 标准库。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
CI_YML = REPO_ROOT / ".github" / "workflows" / "ci.yml"
RELEASE_YML = REPO_ROOT / ".github" / "workflows" / "release.yml"
CLEANUP_YML = REPO_ROOT / ".github" / "workflows" / "package-cleanup.yml"
RELEASE_CHECKER = REPO_ROOT / ".github" / "scripts" / "release_only_check.py"

CHECKS = 0

CARGO_BEFORE = (
    '[package]\nname = "qbotmessager"\nversion = "1.0.0"\n\n'
    '[dependencies]\nserde = "1"\n'
)
LOCK_BEFORE = (
    '[[package]]\nname = "qbotmessager"\nversion = "1.0.0"\n\n'
    '[[package]]\nname = "serde"\nversion = "1.0.0"\n'
)
PACKAGE_BEFORE = (
    '{\n  "name": "web",\n  "version": "1.0.0",\n'
    '  "dependencies": {"next": "16.0.0"}\n}\n'
)


def check(condition: bool, message: str) -> None:
    global CHECKS
    CHECKS += 1
    if not condition:
        raise AssertionError(message)


def version_files(version: str) -> dict[str, str]:
    return {
        "backend/Cargo.toml": CARGO_BEFORE.replace('version = "1.0.0"', f'version = "{version}"'),
        "backend/Cargo.lock": LOCK_BEFORE.replace(
            'name = "qbotmessager"\nversion = "1.0.0"',
            f'name = "qbotmessager"\nversion = "{version}"',
        ),
        "web/package.json": PACKAGE_BEFORE.replace('"version": "1.0.0"', f'"version": "{version}"'),
    }


def extract_step_run(workflow: Path, step_name: str) -> str:
    """按缩进提取 `- name: <step_name>` 下 `run: |` 的块标量内容。"""
    lines = workflow.read_text(encoding="utf-8").splitlines()
    step_re = re.compile(r"^(\s*)-\s+name:\s*(.+?)\s*$")
    run_re = re.compile(r"^(\s*)run:\s*\|\s*$")
    for idx, line in enumerate(lines):
        match = step_re.match(line)
        if not match:
            continue
        raw_name = match.group(2).strip()
        if len(raw_name) >= 2 and raw_name[0] == raw_name[-1] and raw_name[0] in "\"'":
            raw_name = raw_name[1:-1]
        if raw_name != step_name:
            continue
        step_indent = len(match.group(1))
        step_end = idx + 1
        while step_end < len(lines):
            if lines[step_end].strip():
                indent = len(lines[step_end]) - len(lines[step_end].lstrip(" "))
                if indent <= step_indent:
                    break
            step_end += 1
        run_idx = None
        run_indent = 0
        for pos in range(idx + 1, step_end):
            run_match = run_re.match(lines[pos])
            if run_match:
                run_idx = pos
                run_indent = len(run_match.group(1))
                break
        if run_idx is None:
            raise AssertionError(f"{workflow.name} 步骤 {step_name!r} 缺少 run: |")
        block: list[str] = []
        pos = run_idx + 1
        while pos < len(lines):
            current = lines[pos]
            if current.strip() == "":
                block.append("")
                pos += 1
                continue
            indent = len(current) - len(current.lstrip(" "))
            if indent <= run_indent:
                break
            block.append(current)
            pos += 1
        non_empty = [item for item in block if item.strip()]
        if not non_empty:
            raise AssertionError(f"{workflow.name} 步骤 {step_name!r} 的 run 为空")
        content_indent = min(len(item) - len(item.lstrip(" ")) for item in non_empty)
        dedented = [item[content_indent:] if item.strip() else "" for item in block]
        return "\n".join(dedented).rstrip("\n") + "\n"
    raise AssertionError(f"{workflow.name} 未找到步骤 {step_name!r}")


def run_bash(
    script: str,
    *,
    cwd: Path,
    env: dict[str, str],
    timeout: int = 60,
) -> subprocess.CompletedProcess[str]:
    full_env = os.environ.copy()
    full_env.update(env)
    return subprocess.run(
        ["bash", "-c", script],
        cwd=cwd,
        env=full_env,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )


def write_mock(bin_dir: Path, name: str, content: str) -> None:
    path = bin_dir / name
    path.write_text(content, encoding="utf-8")
    path.chmod(0o755)


def parse_github_output(path: Path) -> dict[str, str]:
    result: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        key, sep, value = line.partition("=")
        if sep:
            result[key] = value
    return result


def run_git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=repo,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def init_git_repo(repo: Path, base_files: dict[str, str]) -> str:
    repo.mkdir(parents=True, exist_ok=True)
    run_git(repo, "init", "-q")
    run_git(repo, "config", "user.name", "Test")
    run_git(repo, "config", "user.email", "test@example.com")
    run_git(repo, "config", "commit.gpgsign", "false")
    checker = repo / ".github" / "scripts" / "release_only_check.py"
    checker.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(RELEASE_CHECKER, checker)
    for path, content in base_files.items():
        target = repo / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
        run_git(repo, "add", "--", path)
    run_git(repo, "commit", "-q", "-m", "base")
    return run_git(repo, "rev-parse", "HEAD")


def commit_changes(
    repo: Path,
    changes: dict[str, str | None],
    message: str,
) -> tuple[str, str]:
    before = run_git(repo, "rev-parse", "HEAD")
    for path, content in changes.items():
        if content is None:
            run_git(repo, "rm", "-q", "--", path)
            continue
        target = repo / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
        run_git(repo, "add", "--", path)
    run_git(repo, "commit", "-q", "-m", message)
    return before, run_git(repo, "rev-parse", "HEAD")


def detect_script() -> str:
    return extract_step_run(CI_YML, "Detect code changes")


def run_detect(
    script: str,
    repo: Path,
    *,
    event: str,
    before: str = "",
    head: str = "",
    base_ref: str = "",
) -> tuple[subprocess.CompletedProcess[str], dict[str, str]]:
    output = repo / f"github_output_{event}_{abs(hash((before, head, base_ref)))}"
    output.write_text("", encoding="utf-8")
    try:
        proc = run_bash(
            script,
            cwd=repo,
            env={
                "EVENT_NAME": event,
                "BASE_REF": base_ref,
                "BEFORE_SHA": before,
                "HEAD_SHA": head,
                "GITHUB_OUTPUT": str(output),
            },
        )
        parsed = parse_github_output(output)
    finally:
        output.unlink(missing_ok=True)
    return proc, parsed


FULL_SCOPE = {
    "run_ci": "true",
    "backend": "true",
    "web": "true",
    "image": "true",
    "release_bump": "false",
    "release_version": "",
}


def run_push_scenario(
    script: str,
    changes: dict[str, str | None],
    message: str,
) -> tuple[subprocess.CompletedProcess[str], dict[str, str]]:
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)
        init_git_repo(
            repo,
            {
                "backend/Cargo.toml": CARGO_BEFORE,
                "backend/Cargo.lock": LOCK_BEFORE,
                "web/package.json": PACKAGE_BEFORE,
            },
        )
        before, head = commit_changes(repo, changes, message)
        return run_detect(script, repo, event="push", before=before, head=head)


def run_pr_scenario(
    script: str,
    changes: dict[str, str],
) -> tuple[subprocess.CompletedProcess[str], dict[str, str]]:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        repo = root / "repo"
        base = init_git_repo(
            repo,
            {
                "backend/Cargo.toml": CARGO_BEFORE,
                "backend/Cargo.lock": LOCK_BEFORE,
                "web/package.json": PACKAGE_BEFORE,
                "README.md": "# base\n",
            },
        )
        remote = root / "origin.git"
        run_git(root, "init", "--bare", "-q", str(remote))
        run_git(repo, "remote", "add", "origin", str(remote))
        run_git(repo, "push", "-q", "origin", f"{base}:refs/heads/main")
        run_git(repo, "checkout", "-q", "-b", "feature")
        _, head = commit_changes(repo, changes, "pr change")
        run_git(repo, "push", "-q", "origin", "feature")
        return run_detect(
            script,
            repo,
            event="pull_request",
            head=head,
            base_ref="main",
        )


def test_detect_code_changes() -> None:
    script = detect_script()

    # workflow_dispatch 始终全量触发。
    with tempfile.TemporaryDirectory() as tmp:
        proc, got = run_detect(script, Path(tmp), event="workflow_dispatch")
    check(proc.returncode == 0, f"workflow_dispatch 判定失败: {proc.stderr}")
    check(got == FULL_SCOPE, f"workflow_dispatch 输出异常: {got}")

    # 非法/缺失 before SHA 回退全量触发。
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)
        base = init_git_repo(
            repo,
            {
                "backend/Cargo.toml": CARGO_BEFORE,
                "backend/Cargo.lock": LOCK_BEFORE,
                "web/package.json": PACKAGE_BEFORE,
            },
        )
        for label, before in (
            ("空", ""),
            ("全零", "0" * 40),
            ("不存在", "deadbeef" * 5),
        ):
            proc, got = run_detect(
                script,
                repo,
                event="push",
                before=before,
                head=base,
            )
            check(proc.returncode == 0, f"非法 before {label} 判定失败: {proc.stderr}")
            check(got == FULL_SCOPE, f"非法 before {label} 输出异常: {got}")

    cases: list[tuple[str, dict[str, str | None], str, dict[str, str]]] = [
        (
            "docs-only",
            {
                "README.md": "# x\n",
                "docs/guide.yaml": "a: 1\n",
                "docs/message-flow.svg": "<svg/>\n",
                "openspec/changes/demo/config.yaml": "x: 1\n",
                "LICENSE": "MIT\n",
                ".env.example": "A=1\n",
            },
            "docs: update",
            {
                "run_ci": "false",
                "backend": "false",
                "web": "false",
                "image": "false",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "网页图标",
            {"docs/brand/icon.svg": "<svg/>\n"},
            "feat: 更新网页图标",
            {
                "run_ci": "true",
                "backend": "false",
                "web": "true",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "backend-only",
            {"backend/src/main.rs": "fn main() {}\n"},
            "feat: backend",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "false",
                "image": "false",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "web-only",
            {"web/app/page.tsx": "export default function Page() {}\n"},
            "feat: web",
            {
                "run_ci": "true",
                "backend": "false",
                "web": "true",
                "image": "false",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "Docker 构建输入-only",
            {"Dockerfile": "FROM scratch\n", ".dockerignore": "target\n"},
            "build: docker",
            {
                "run_ci": "true",
                "backend": "false",
                "web": "false",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "web 构建配置",
            {"web/next.config.ts": "export default {};\n"},
            "build: web config",
            {
                "run_ci": "true",
                "backend": "false",
                "web": "true",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "workflow 触发全部组件",
            {".github/workflows/extra.yml": "name: Extra\n"},
            "ci: workflow",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "true",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "未知路径兜底",
            {"tools/release.sh": "#!/bin/sh\n"},
            "chore: tool",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "true",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "release-only 成功",
            version_files("1.0.1"),
            "chore(release): v1.0.1",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "true",
                "image": "true",
                "release_bump": "true",
                "release_version": "1.0.1",
            },
        ),
        (
            "release-only breaking 提交信息成功",
            version_files("1.0.2"),
            "chore(release)!: v1.0.2",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "true",
                "image": "true",
                "release_bump": "true",
                "release_version": "1.0.2",
            },
        ),
        (
            "release-only 提交信息不匹配",
            version_files("1.0.1"),
            "chore: bump versions",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "true",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "release-only 缺少文件",
            {
                "backend/Cargo.toml": version_files("1.0.1")["backend/Cargo.toml"],
                "backend/Cargo.lock": version_files("1.0.1")["backend/Cargo.lock"],
            },
            "chore(release): v1.0.1",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "false",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "release-only 多余文件",
            {**version_files("1.0.1"), "README.md": "# changed\n"},
            "chore(release): v1.0.1",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "true",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
        (
            "release-only 版本不一致",
            {
                **version_files("1.0.1"),
                "web/package.json": version_files("1.0.2")["web/package.json"],
            },
            "chore(release): v1.0.1",
            {
                "run_ci": "true",
                "backend": "true",
                "web": "true",
                "image": "true",
                "release_bump": "false",
                "release_version": "",
            },
        ),
    ]
    for label, changes, message, expected in cases:
        proc, got = run_push_scenario(script, changes, message)
        check(proc.returncode == 0, f"push 场景 {label} 判定失败: {proc.stderr}")
        check(got == expected, f"push 场景 {label} 输出异常: {got} != {expected}")

    # PR 使用 origin/<base>...HEAD 作为 diff 来源。
    proc, got = run_pr_scenario(script, {"README.md": "# pr docs\n"})
    check(proc.returncode == 0, f"PR docs 判定失败: {proc.stderr}")
    check(
        got
        == {
            "run_ci": "false",
            "backend": "false",
            "web": "false",
            "image": "false",
            "release_bump": "false",
            "release_version": "",
        },
        f"PR docs 输出异常: {got}",
    )

    proc, got = run_pr_scenario(script, {"backend/src/main.rs": "fn main() {}\n"})
    check(proc.returncode == 0, f"PR backend 判定失败: {proc.stderr}")
    check(
        got
        == {
            "run_ci": "true",
            "backend": "true",
            "web": "false",
            "image": "false",
            "release_bump": "false",
            "release_version": "",
        },
        f"PR backend 输出异常: {got}",
    )

    # PR 上即使只改版本文件也不会触发 release-only 跳过。
    proc, got = run_pr_scenario(script, version_files("1.0.1"))
    check(proc.returncode == 0, f"PR version files 判定失败: {proc.stderr}")
    check(
        got
        == {
            "run_ci": "true",
            "backend": "true",
            "web": "true",
            "image": "true",
            "release_bump": "false",
            "release_version": "",
        },
        f"PR version files 输出异常: {got}",
    )


def make_release_files(
    *,
    cargo_version: str = "1.2.3",
    lock_versions: tuple[str, ...] = ("1.2.3",),
    web_version: str | None = "1.2.3",
) -> dict[str, str]:
    cargo = f'[package]\nname = "qbotmessager"\nversion = "{cargo_version}"\n'
    lock = "".join(
        f'[[package]]\nname = "qbotmessager"\nversion = "{item}"\n\n'
        for item in lock_versions
    )
    lock += '[[package]]\nname = "serde"\nversion = "1.0.0"\n'
    package: dict[str, Any] = {"name": "web"}
    if web_version is not None:
        package["version"] = web_version
    return {
        "backend/Cargo.toml": cargo,
        "backend/Cargo.lock": lock,
        "web/package.json": json.dumps(package) + "\n",
    }


def run_version_match_check(
    script: str,
    files: dict[str, str],
    ref_name: str,
) -> subprocess.CompletedProcess[str]:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for path, content in files.items():
            target = root / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")
        return run_bash(script, cwd=root, env={"REF_NAME": ref_name})


DOCKER_MOCK = """#!/usr/bin/env python3
import json
import os
import sys

args = sys.argv[1:]
with open(os.environ["MOCK_DOCKER_LOG"], "a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\\n")
if args[:3] == ["buildx", "imagetools", "inspect"]:
    sys.exit(0 if os.environ.get("MOCK_IMAGE_EXISTS", "1") == "1" else 1)
if args[:3] == ["buildx", "imagetools", "create"]:
    sys.exit(0)
sys.stderr.write(f"unexpected docker args: {args!r}\\n")
sys.exit(2)
"""


def run_promote(
    script: str,
    *,
    ref_name: str,
    commit: str = "abc123",
    metadata_commit: str | None = None,
    image_exists: bool = True,
    digest: str | None = "sha256:deadbeef",
) -> tuple[subprocess.CompletedProcess[str], list[list[str]]]:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        metadata_dir = root / "metadata"
        metadata_dir.mkdir()
        metadata: dict[str, Any] = {
            "commit": commit if metadata_commit is None else metadata_commit,
        }
        if digest is not None:
            metadata["digest"] = digest
        (metadata_dir / "image-metadata.json").write_text(
            json.dumps(metadata) + "\n",
            encoding="utf-8",
        )
        bin_dir = root / "bin"
        bin_dir.mkdir()
        write_mock(bin_dir, "docker", DOCKER_MOCK)
        docker_log = root / "docker.log"
        docker_log.write_text("", encoding="utf-8")
        proc = run_bash(
            script,
            cwd=root,
            env={
                "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
                "GITHUB_REPOSITORY": "Owner/Repo",
                "GITHUB_SHA": commit,
                "GITHUB_REF_NAME": ref_name,
                "MOCK_DOCKER_LOG": str(docker_log),
                "MOCK_IMAGE_EXISTS": "1" if image_exists else "0",
            },
        )
        calls = [
            json.loads(line)
            for line in docker_log.read_text(encoding="utf-8").splitlines()
            if line
        ]
        return proc, calls


def test_release_workflow() -> None:
    ref_script = extract_step_run(RELEASE_YML, "Release ref must be version tag")
    for ref_type, ref_name, expected_ok in (
        ("tag", "v1.2.3", True),
        ("tag", "v1.2.3-rc.1", True),
        ("tag", "v1.2.3-alpha.1-2", True),
        ("tag", "v10.20.30", True),
        ("tag", "v1.2", False),
        ("tag", "1.2.3", False),
        ("tag", "v1.2.3+build", False),
        ("tag", "v1.2.3-", False),
        ("tag", "v1.2.3.4", False),
        ("tag", "V1.2.3", False),
        ("branch", "v1.2.3", False),
        ("tag", "", False),
    ):
        with tempfile.TemporaryDirectory() as tmp:
            proc = run_bash(
                ref_script,
                cwd=Path(tmp),
                env={"REF_TYPE": ref_type, "REF_NAME": ref_name},
            )
        check(
            (proc.returncode == 0) is expected_ok,
            f"tag 校验 {ref_type}/{ref_name!r} 期望 {expected_ok}，"
            f"实际 rc={proc.returncode} stderr={proc.stderr.strip()}",
        )

    version_script = extract_step_run(
        RELEASE_YML,
        "Tag version must match project version files",
    )

    proc = run_version_match_check(version_script, make_release_files(), "v1.2.3")
    check(
        proc.returncode == 0 and "matches" in proc.stdout,
        f"稳定版版本匹配失败: {proc.returncode} {proc.stdout} {proc.stderr}",
    )

    prerelease = make_release_files(
        cargo_version="1.2.3-rc.1",
        lock_versions=("1.2.3-rc.1",),
        web_version="1.2.3-rc.1",
    )
    proc = run_version_match_check(
        version_script,
        prerelease,
        "v1.2.3-rc.1",
    )
    check(
        proc.returncode == 0 and "matches" in proc.stdout,
        f"预发布版版本匹配失败: {proc.returncode} {proc.stderr}",
    )

    mismatch_cases: list[tuple[str, dict[str, str], str, str]] = [
        (
            "Cargo.toml 不一致",
            make_release_files(cargo_version="1.2.4"),
            "v1.2.3",
            "backend/Cargo.toml",
        ),
        (
            "Cargo.lock 不一致",
            make_release_files(lock_versions=("1.2.4",)),
            "v1.2.3",
            "backend/Cargo.lock",
        ),
        (
            "Cargo.lock 缺少包",
            make_release_files(lock_versions=()),
            "v1.2.3",
            "backend/Cargo.lock versions=[]",
        ),
        (
            "Cargo.lock 重复包",
            make_release_files(lock_versions=("1.2.3", "1.2.3")),
            "v1.2.3",
            "backend/Cargo.lock versions=['1.2.3', '1.2.3']",
        ),
        (
            "package.json 不一致",
            make_release_files(web_version="1.2.4"),
            "v1.2.3",
            "web/package.json",
        ),
        (
            "package.json 缺少 version",
            make_release_files(web_version=None),
            "v1.2.3",
            "web/package.json version=None",
        ),
        (
            "预发布 tag 对应稳定版文件",
            make_release_files(),
            "v1.2.3-rc.1",
            "backend/Cargo.toml",
        ),
    ]
    for label, files, ref_name, expected_fragment in mismatch_cases:
        proc = run_version_match_check(version_script, files, ref_name)
        check(proc.returncode != 0, f"{label} 应失败")
        check(
            expected_fragment in proc.stderr,
            f"{label} 错误信息缺少 {expected_fragment!r}: {proc.stderr}",
        )

    # Cargo.toml 缺少 [package] version 时脚本应非零退出。
    missing_cargo_version = make_release_files()
    missing_cargo_version["backend/Cargo.toml"] = '[package]\nname = "qbotmessager"\n'
    proc = run_version_match_check(version_script, missing_cargo_version, "v1.2.3")
    check(proc.returncode != 0, "Cargo.toml 缺少 version 应失败")

    promote_script = extract_step_run(RELEASE_YML, "Promote the validated image")
    digest = "sha256:deadbeef"
    source = f"ghcr.io/owner/repo@{digest}"

    proc, calls = run_promote(promote_script, ref_name="v1.2.3", digest=digest)
    check(proc.returncode == 0, f"稳定版晋级失败: {proc.stderr}")
    check(
        calls
        == [
            ["buildx", "imagetools", "inspect", source],
            [
                "buildx",
                "imagetools",
                "create",
                "-t",
                "ghcr.io/owner/repo:1.2.3",
                "-t",
                "ghcr.io/owner/repo:1.2",
                source,
            ],
        ],
        f"稳定版晋级参数异常: {calls}",
    )

    proc, calls = run_promote(promote_script, ref_name="v2.0.0", digest=digest)
    check(proc.returncode == 0, f"稳定版 2.0.0 晋级失败: {proc.stderr}")
    check(
        calls[1]
        == [
            "buildx",
            "imagetools",
            "create",
            "-t",
            "ghcr.io/owner/repo:2.0.0",
            "-t",
            "ghcr.io/owner/repo:2.0",
            source,
        ],
        f"稳定版 2.0.0 晋级参数异常: {calls}",
    )

    proc, calls = run_promote(promote_script, ref_name="v1.2.3-rc.1", digest=digest)
    check(proc.returncode == 0, f"预发布版晋级失败: {proc.stderr}")
    check(
        calls
        == [
            ["buildx", "imagetools", "inspect", source],
            [
                "buildx",
                "imagetools",
                "create",
                "-t",
                "ghcr.io/owner/repo:1.2.3-rc.1",
                source,
            ],
        ],
        f"预发布版不应移动 minor 标签: {calls}",
    )

    proc, calls = run_promote(
        promote_script,
        ref_name="v1.2.3",
        metadata_commit="other",
        digest=digest,
    )
    check(proc.returncode != 0, "metadata commit 不一致应失败")
    check("does not match release commit" in proc.stderr, proc.stderr)
    check(calls == [], f"commit 不一致时不应调用 docker: {calls}")

    proc, calls = run_promote(
        promote_script,
        ref_name="v1.2.3",
        image_exists=False,
        digest=digest,
    )
    check(proc.returncode != 0, "源镜像不存在应失败")
    check("Source image not found" in proc.stderr, proc.stderr)
    check(
        calls == [["buildx", "imagetools", "inspect", source]],
        f"源镜像不存在时不应执行晋级: {calls}",
    )

    proc, calls = run_promote(promote_script, ref_name="v1.2.3", digest=None)
    check(proc.returncode != 0, "metadata 缺少 digest 应失败")
    check(calls == [], f"metadata 缺少 digest 时不应调用 docker: {calls}")


GH_MOCK = """#!/usr/bin/env python3
import json
import os
import sys

args = sys.argv[1:]
with open(os.environ["MOCK_GH_LOG"], "a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\\n")

owner = os.environ["MOCK_OWNER"]
if args == ["api", f"/orgs/{owner}"]:
    sys.exit(0 if os.environ.get("MOCK_ORG_EXISTS") == "1" else 1)

if "api" in args and "--paginate" in args and "--slurp" in args:
    with open(os.environ["MOCK_VERSIONS_FILE"], "r", encoding="utf-8") as fh:
        sys.stdout.write(fh.read())
    sys.exit(0)

if "api" in args and "--method" in args and "DELETE" in args:
    version_id = args[-1].rsplit("/", 1)[-1]
    with open(os.environ["MOCK_DELETE_LOG"], "a", encoding="utf-8") as fh:
        fh.write(version_id + "\\n")
    sys.exit(0)

sys.stderr.write(f"unexpected gh args: {args!r}\\n")
sys.exit(2)
"""

CURL_MOCK = """#!/usr/bin/env python3
import json
import os
import sys

args = sys.argv[1:]
with open(os.environ["MOCK_CURL_LOG"], "a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\\n")
url = args[-1]
if "/token?" in url:
    sys.stdout.write(json.dumps({"token": "mock-token"}))
    sys.exit(0)
if "/manifests/" in url:
    tag = url.rsplit("/manifests/", 1)[1]
    with open(os.environ["MOCK_MANIFESTS_FILE"], "r", encoding="utf-8") as fh:
        manifests = json.load(fh)
    sys.stdout.write(json.dumps(manifests.get(tag, {})))
    sys.exit(0)
sys.stderr.write(f"unexpected curl args: {args!r}\\n")
sys.exit(2)
"""

DATE_MOCK = """#!/usr/bin/env python3
import json
import os
import sys

with open(os.environ["MOCK_DATE_LOG"], "a", encoding="utf-8") as fh:
    fh.write(json.dumps(sys.argv[1:]) + "\\n")
sys.stdout.write(os.environ["MOCK_FIXED_CUTOFF"] + "\\n")
"""


@dataclass
class CleanupResult:
    proc: subprocess.CompletedProcess[str]
    gh_calls: list[list[str]]
    curl_calls: list[list[str]]
    date_calls: list[list[str]]
    deleted: list[str]


def gh_version(
    version_id: int,
    name: str,
    *,
    tags: list[str] | None = None,
    created_at: str = "2025-01-01T00:00:00Z",
) -> dict[str, Any]:
    return {
        "id": version_id,
        "name": name,
        "created_at": created_at,
        "metadata": {"container": {"tags": tags or []}},
    }


def read_json_lines(path: Path) -> list[list[str]]:
    return [
        json.loads(line)
        for line in path.read_text(encoding="utf-8").splitlines()
        if line
    ]


def cleanup_script() -> str:
    return extract_step_run(CLEANUP_YML, "Clean up expired untagged images")


def run_cleanup(
    *,
    repository: str = "Acme/My-App",
    org_exists: bool = True,
    versions_pages: list[list[dict[str, Any]]],
    manifests: dict[str, dict[str, Any]] | None = None,
    minimum_age_days: str = "90",
    dry_run: str = "true",
    confirm_delete: str = "",
    fixed_cutoff: str = "2026-01-01T00:00:00Z",
) -> CleanupResult:
    script = cleanup_script()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        bin_dir = root / "bin"
        bin_dir.mkdir()
        write_mock(bin_dir, "gh", GH_MOCK)
        write_mock(bin_dir, "curl", CURL_MOCK)
        write_mock(bin_dir, "date", DATE_MOCK)
        versions_file = root / "versions.json"
        versions_file.write_text(json.dumps(versions_pages), encoding="utf-8")
        manifests_file = root / "manifests.json"
        manifests_file.write_text(json.dumps(manifests or {}), encoding="utf-8")
        gh_log = root / "gh.log"
        gh_log.write_text("", encoding="utf-8")
        delete_log = root / "delete.log"
        delete_log.write_text("", encoding="utf-8")
        curl_log = root / "curl.log"
        curl_log.write_text("", encoding="utf-8")
        date_log = root / "date.log"
        date_log.write_text("", encoding="utf-8")
        proc = run_bash(
            script,
            cwd=root,
            env={
                "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
                "GITHUB_REPOSITORY": repository,
                "MINIMUM_AGE_DAYS_INPUT": minimum_age_days,
                "DRY_RUN_INPUT": dry_run,
                "CONFIRM_DELETE_INPUT": confirm_delete,
                "GITHUB_ACTOR": "actor",
                "GH_TOKEN": "token",
                "MOCK_OWNER": repository.split("/", 1)[0],
                "MOCK_ORG_EXISTS": "1" if org_exists else "0",
                "MOCK_VERSIONS_FILE": str(versions_file),
                "MOCK_MANIFESTS_FILE": str(manifests_file),
                "MOCK_GH_LOG": str(gh_log),
                "MOCK_DELETE_LOG": str(delete_log),
                "MOCK_CURL_LOG": str(curl_log),
                "MOCK_DATE_LOG": str(date_log),
                "MOCK_FIXED_CUTOFF": fixed_cutoff,
            },
        )
        return CleanupResult(
            proc=proc,
            gh_calls=read_json_lines(gh_log),
            curl_calls=read_json_lines(curl_log),
            date_calls=read_json_lines(date_log),
            deleted=[
                line
                for line in delete_log.read_text(encoding="utf-8").splitlines()
                if line
            ],
        )


def test_package_cleanup() -> None:
    # minimum_age_days 输入校验：89 拒绝、非法整数拒绝、90 接受。
    multi = [
        [
            gh_version(
                1,
                "sha256:tagged-latest",
                tags=["latest", "1.2"],
                created_at="2025-06-01T00:00:00Z",
            ),
            gh_version(
                2,
                "sha256:child-amd64",
                created_at="2025-06-02T00:00:00Z",
            ),
            gh_version(3, "sha256:old", created_at="2025-06-03T00:00:00Z"),
        ],
        [],
        [
            gh_version(
                4,
                "sha256:tagged-v1",
                tags=["v1.0.0"],
                created_at="2025-06-04T00:00:00Z",
            ),
            gh_version(
                5,
                "sha256:child-arm64",
                created_at="2025-06-05T00:00:00Z",
            ),
            gh_version(
                6,
                "sha256:old-too",
                created_at="2025-06-06T00:00:00Z",
            ),
        ],
    ]
    multi_manifests = {
        "1.2": {
            "manifests": [
                {"digest": "sha256:child-amd64"},
                {"digest": "sha256:child-arm64"},
            ]
        },
        "latest": {"manifests": [{"digest": "sha256:child-amd64"}]},
        "v1.0.0": {"manifests": [{"digest": "sha256:child-arm64"}]},
    }

    for bad_age in ("89", "abc", "90.5"):
        result = run_cleanup(
            versions_pages=[],
            minimum_age_days=bad_age,
        )
        check(result.proc.returncode != 0, f"minimum_age_days={bad_age} 应失败")
        check(result.gh_calls == [], f"输入非法时不应调用 gh: {result.gh_calls}")
    result = run_cleanup(versions_pages=[], minimum_age_days="90")
    check(result.proc.returncode == 0, f"minimum_age_days=90 应通过: {result.proc.stderr}")

    # 多页聚合、空页、orgs 路径、多架构子 digest 保护、dry-run。
    result = run_cleanup(
        repository="Acme/My-App",
        org_exists=True,
        versions_pages=multi,
        manifests=multi_manifests,
        dry_run="true",
    )
    check(result.proc.returncode == 0, f"多页清理失败: {result.proc.stderr}")
    check(
        "Protected tags: 1.2 latest v1.0.0" in result.proc.stdout,
        result.proc.stdout,
    )
    check("Protected manifest digests: 4" in result.proc.stdout, result.proc.stdout)
    check("Deletion candidates: 2" in result.proc.stdout, result.proc.stdout)
    check(
        "3\t2025-06-03T00:00:00Z\tsha256:old" in result.proc.stdout,
        result.proc.stdout,
    )
    check(
        "6\t2025-06-06T00:00:00Z\tsha256:old-too" in result.proc.stdout,
        result.proc.stdout,
    )
    check("\n1\t" not in result.proc.stdout and "\n2\t" not in result.proc.stdout,
          result.proc.stdout)
    check("\n4\t" not in result.proc.stdout and "\n5\t" not in result.proc.stdout,
          result.proc.stdout)
    check(result.deleted == [], f"dry-run 不应删除: {result.deleted}")
    check(
        result.gh_calls[0] == ["api", "/orgs/Acme"],
        f"org 探测异常: {result.gh_calls[0]}",
    )
    versions_call = next(
        call for call in result.gh_calls if "--paginate" in call
    )
    check(
        "--slurp" in versions_call
        and "-H" in versions_call
        and "Accept: application/vnd.github+json" in versions_call
        and versions_call[-1]
        == "/orgs/Acme/packages/container/my-app/versions",
        f"versions API 参数异常: {versions_call}",
    )
    token_calls = [call for call in result.curl_calls if "/token?" in call[-1]]
    check(
        len(token_calls) == 1
        and "scope=repository:acme/my-app:pull" in token_calls[0][-1],
        f"token 请求异常: {token_calls}",
    )
    manifest_urls = [
        call[-1] for call in result.curl_calls if "/manifests/" in call[-1]
    ]
    check(
        sorted(manifest_urls)
        == [
            "https://ghcr.io/v2/acme/my-app/manifests/1.2",
            "https://ghcr.io/v2/acme/my-app/manifests/latest",
            "https://ghcr.io/v2/acme/my-app/manifests/v1.0.0",
        ],
        f"manifest 请求异常: {manifest_urls}",
    )
    check(
        result.date_calls
        == [["-u", "-d", "90 days ago", "+%Y-%m-%dT%H:%M:%SZ"]],
        f"cutoff 计算参数异常: {result.date_calls}",
    )

    # users 路径探测。
    result = run_cleanup(
        repository="Acme/My-App",
        org_exists=False,
        versions_pages=[
            [gh_version(1, "sha256:old", created_at="2025-01-01T00:00:00Z")]
        ],
        manifests={},
    )
    check(result.proc.returncode == 0, f"users 路径清理失败: {result.proc.stderr}")
    check(
        result.gh_calls[0] == ["api", "/orgs/Acme"],
        f"org 探测异常: {result.gh_calls[0]}",
    )
    users_versions_call = next(
        call for call in result.gh_calls if "--paginate" in call
    )
    check(
        users_versions_call[-1]
        == "/users/Acme/packages/container/my-app/versions",
        f"users API 路径异常: {users_versions_call}",
    )
    check("Protected tags: <none>" in result.proc.stdout, result.proc.stdout)
    check("Deletion candidates: 1" in result.proc.stdout, result.proc.stdout)
    check(
        all("/manifests/" not in call[-1] for call in result.curl_calls),
        f"无受保护 tag 时不应请求 manifest: {result.curl_calls}",
    )

    # 0 页与仅空页。
    for pages in ([], [[]], [[], []]):
        result = run_cleanup(versions_pages=pages, manifests={})
        check(result.proc.returncode == 0, f"空分页失败: {result.proc.stderr}")
        check(
            "Protected tags: <none>" in result.proc.stdout
            and "Deletion candidates: 0" in result.proc.stdout,
            result.proc.stdout,
        )
        check(result.curl_calls and len(result.curl_calls) == 1, result.curl_calls)

    # 重复页：受保护 tag 去重后只请求一次 manifest。
    duplicate_page = [
        gh_version(
            1,
            "sha256:tagged",
            tags=["latest"],
            created_at="2025-01-01T00:00:00Z",
        )
    ]
    result = run_cleanup(
        versions_pages=[duplicate_page, duplicate_page],
        manifests={"latest": {"manifests": [{"digest": "sha256:amd64"}]}},
    )
    check(result.proc.returncode == 0, f"重复页失败: {result.proc.stderr}")
    check("Protected tags: latest" in result.proc.stdout, result.proc.stdout)
    check("Protected manifest digests: 2" in result.proc.stdout, result.proc.stdout)
    check("Deletion candidates: 0" in result.proc.stdout, result.proc.stdout)
    manifest_urls = [
        call[-1] for call in result.curl_calls if "/manifests/" in call[-1]
    ]
    check(
        manifest_urls == ["https://ghcr.io/v2/acme/my-app/manifests/latest"],
        f"重复页不应重复请求 manifest: {manifest_urls}",
    )

    # 90 天边界：created_at == cutoff 保留，早 1 秒删除，79/89 天由输入校验拦截。
    boundary_cutoff = "2026-01-01T00:00:00Z"
    boundary_versions = [
        [
            gh_version(
                10,
                "sha256:equal",
                created_at="2026-01-01T00:00:00Z",
            ),
            gh_version(
                11,
                "sha256:after",
                created_at="2026-01-01T00:00:01Z",
            ),
            gh_version(
                12,
                "sha256:before1s",
                created_at="2025-12-31T23:59:59Z",
            ),
            gh_version(13, "sha256:old", created_at="2025-01-01T00:00:00Z"),
            gh_version(
                14,
                "sha256:tagged",
                tags=["latest"],
                created_at="2025-01-01T00:00:00Z",
            ),
        ]
    ]
    boundary_manifests = {
        "latest": {"manifests": [{"digest": "sha256:child"}]}
    }
    result = run_cleanup(
        org_exists=True,
        versions_pages=boundary_versions,
        manifests=boundary_manifests,
        fixed_cutoff=boundary_cutoff,
        dry_run="true",
    )
    check(result.proc.returncode == 0, f"边界 dry-run 失败: {result.proc.stderr}")
    check("Deletion candidates: 2" in result.proc.stdout, result.proc.stdout)
    check(
        "12\t2025-12-31T23:59:59Z\tsha256:before1s" in result.proc.stdout,
        result.proc.stdout,
    )
    check(
        "13\t2025-01-01T00:00:00Z\tsha256:old" in result.proc.stdout,
        result.proc.stdout,
    )
    check("\n10\t" not in result.proc.stdout, result.proc.stdout)
    check("\n11\t" not in result.proc.stdout, result.proc.stdout)
    check("\n14\t" not in result.proc.stdout, result.proc.stdout)
    check(result.deleted == [], f"dry-run 不应删除: {result.deleted}")
    check(
        "no versions were deleted" in result.proc.stdout,
        result.proc.stdout,
    )

    # 非 dry-run 确认字符串校验。
    for wrong_confirm in ("", "wrong"):
        result = run_cleanup(
            versions_pages=boundary_versions,
            manifests=boundary_manifests,
            fixed_cutoff=boundary_cutoff,
            dry_run="false",
            confirm_delete=wrong_confirm,
        )
        check(
            result.proc.returncode != 0,
            f"confirm_delete={wrong_confirm!r} 应失败",
        )
        check(
            "Set confirm_delete to delete-untagged" in result.proc.stderr,
            result.proc.stderr,
        )
        check(result.deleted == [], f"确认失败不应删除: {result.deleted}")

    # 实际删除只删除候选版本。
    result = run_cleanup(
        org_exists=True,
        versions_pages=boundary_versions,
        manifests=boundary_manifests,
        fixed_cutoff=boundary_cutoff,
        dry_run="false",
        confirm_delete="delete-untagged",
    )
    check(result.proc.returncode == 0, f"实际删除失败: {result.proc.stderr}")
    check(result.deleted == ["12", "13"], f"删除列表异常: {result.deleted}")
    check(
        "Deleted 2/2 versions." in result.proc.stdout,
        result.proc.stdout,
    )
    delete_calls = [call for call in result.gh_calls if "DELETE" in call]
    check(len(delete_calls) == 2, f"DELETE 调用次数异常: {delete_calls}")
    for call, version_id in zip(delete_calls, ("12", "13")):
        check(
            call[-1]
            == f"/orgs/Acme/packages/container/my-app/versions/{version_id}",
            f"DELETE 路径异常: {call}",
        )


def self_test() -> int:
    for path in (CI_YML, RELEASE_YML, CLEANUP_YML, RELEASE_CHECKER):
        check(path.is_file(), f"缺少 {path}")
    test_detect_code_changes()
    test_release_workflow()
    test_package_cleanup()
    print(f"workflow_checks_test self-test passed ({CHECKS} checks)")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="自测 GitHub workflow 内联判定逻辑")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    parser.error("仅支持 --self-test")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())