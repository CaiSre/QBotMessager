#!/usr/bin/env python3
"""校验 release-only 提交只修改三个项目版本字段。

仅允许：
- backend/Cargo.toml 的 [package] version
- backend/Cargo.lock 中 name = "qbotmessager" 包的 version
- web/package.json 顶层 version

其他任何字段（包括依赖版本）或文件变化都必须走完整 CI 门禁。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ALLOWED_FILES = (
    "backend/Cargo.toml",
    "backend/Cargo.lock",
    "web/package.json",
)
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$")


def normalize_cargo_toml(text: str) -> tuple[str, str]:
    lines = text.splitlines(keepends=True)
    in_package = False
    version_index: int | None = None
    version: str | None = None
    for idx, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            in_package = stripped == "[package]"
            continue
        if not in_package:
            continue
        match = re.match(r'^version = "([^"]+)"$', stripped)
        if match:
            if version_index is not None:
                raise ValueError("Cargo.toml [package] 存在多个 version 行")
            version_index = idx
            version = match.group(1)
    if version_index is None or version is None:
        raise ValueError("Cargo.toml 缺少 [package] version")
    lines[version_index] = 'version = "<VERSION>"\n'
    return "".join(lines), version


def normalize_cargo_lock(text: str) -> tuple[str, str]:
    lines = text.splitlines(keepends=True)
    block: list[int] = []
    found_blocks: list[tuple[list[int], int, str]] = []

    def finish_block() -> None:
        if not block:
            return
        name = None
        version_idx = None
        version = None
        for idx in block:
            stripped = lines[idx].strip()
            if stripped == 'name = "qbotmessager"':
                name = "qbotmessager"
            match = re.match(r'^version = "([^"]+)"$', stripped)
            if match:
                if version_idx is not None:
                    raise ValueError("Cargo.lock 包存在多个 version 行")
                version_idx = idx
                version = match.group(1)
        if name == "qbotmessager":
            if version_idx is None or version is None:
                raise ValueError('Cargo.lock 缺少 qbotmessager 包的 version')
            found_blocks.append((list(block), version_idx, version))

    for idx, line in enumerate(lines):
        if line.strip() == "[[package]]":
            finish_block()
            block = [idx]
        elif block:
            block.append(idx)
    finish_block()

    if len(found_blocks) != 1:
        raise ValueError(
            f'Cargo.lock 中 name = "qbotmessager" 的包必须唯一，实际 {len(found_blocks)} 个'
        )
    _, version_idx, version = found_blocks[0]
    lines[version_idx] = 'version = "<VERSION>"\n'
    return "".join(lines), version


def _skip_json_string(text: str, start: int) -> int:
    if start >= len(text) or text[start] != '"':
        raise ValueError("JSON 字符串起始位置非法")
    idx = start + 1
    while idx < len(text):
        char = text[idx]
        if char == "\\":
            idx += 2
            continue
        idx += 1
        if char == '"':
            return idx
    raise ValueError("JSON 字符串未闭合")


def _skip_json_value(text: str, start: int) -> int:
    if start >= len(text):
        raise ValueError("JSON 值缺失")
    idx = start
    char = text[idx]
    if char == '"':
        return _skip_json_string(text, idx)
    if char in "[{":
        depth = 0
        while idx < len(text):
            char = text[idx]
            if char == '"':
                idx = _skip_json_string(text, idx)
                continue
            if char in "[{":
                depth += 1
            elif char in "]}":
                depth -= 1
                if depth == 0:
                    return idx + 1
            idx += 1
        raise ValueError("JSON 容器未闭合")
    while idx < len(text) and text[idx] not in ",}] \t\r\n":
        idx += 1
    if idx == start:
        raise ValueError("JSON 值格式非法")
    return idx


def _locate_top_level_string(text: str, key: str) -> tuple[int, int, str]:
    idx = 0
    while idx < len(text) and text[idx] in " \t\r\n":
        idx += 1
    if idx >= len(text) or text[idx] != "{":
        raise ValueError("web/package.json 顶层必须是对象")
    idx += 1
    found: tuple[int, int, str] | None = None
    while True:
        while idx < len(text) and text[idx] in " \t\r\n":
            idx += 1
        if idx < len(text) and text[idx] == "}":
            idx += 1
            break
        if idx >= len(text) or text[idx] != '"':
            raise ValueError("web/package.json 顶层字段格式非法")
        key_start = idx
        key_end = _skip_json_string(text, key_start)
        field_name = json.loads(text[key_start:key_end])
        idx = key_end
        while idx < len(text) and text[idx] in " \t\r\n":
            idx += 1
        if idx >= len(text) or text[idx] != ":":
            raise ValueError("web/package.json 顶层字段缺少冒号")
        idx += 1
        while idx < len(text) and text[idx] in " \t\r\n":
            idx += 1
        value_start = idx
        value_end = _skip_json_value(text, value_start)
        if field_name == key:
            if found is not None:
                raise ValueError("web/package.json 顶层存在重复 version")
            if value_end <= value_start or text[value_start] != '"':
                raise ValueError("web/package.json 顶层 version 必须是字符串")
            found = (value_start, value_end, json.loads(text[value_start:value_end]))
        idx = value_end
        while idx < len(text) and text[idx] in " \t\r\n":
            idx += 1
        if idx < len(text) and text[idx] == ",":
            idx += 1
            continue
        if idx < len(text) and text[idx] == "}":
            idx += 1
            break
        raise ValueError("web/package.json 顶层字段分隔符非法")
    while idx < len(text) and text[idx] in " \t\r\n":
        idx += 1
    if idx != len(text):
        raise ValueError("web/package.json 顶层对象后存在多余内容")
    if found is None:
        raise ValueError("web/package.json 缺少顶层 version")
    return found


def normalize_package_json(text: str) -> tuple[str, str]:
    data = json.loads(text)
    if not isinstance(data, dict):
        raise ValueError("web/package.json 顶层必须是对象")
    version = data.get("version")
    if not isinstance(version, str) or not version:
        raise ValueError("web/package.json 缺少顶层 version")
    start, end, parsed_version = _locate_top_level_string(text, "version")
    if parsed_version != version:
        raise ValueError("web/package.json 顶层 version 解析不一致")
    if text[start:end] != json.dumps(version, ensure_ascii=False):
        raise ValueError("web/package.json 顶层 version 必须使用标准字符串字面量")
    return text[:start] + '"<VERSION>"' + text[end:], version


NORMALIZERS = {
    "backend/Cargo.toml": normalize_cargo_toml,
    "backend/Cargo.lock": normalize_cargo_lock,
    "web/package.json": normalize_package_json,
}


def check_changes(before: dict[str, str], after: dict[str, str], changed_files: list[str]) -> tuple[bool, str]:
    changed = sorted(set(changed_files))
    if changed != sorted(ALLOWED_FILES):
        missing = sorted(set(ALLOWED_FILES) - set(changed))
        extra = sorted(set(changed) - set(ALLOWED_FILES))
        return False, f"release-only 只允许三个版本文件变化（缺少={missing}，多余={extra}）"

    versions: dict[str, str] = {}
    for path in ALLOWED_FILES:
        if path not in before or path not in after:
            return False, f"缺少 {path} 的历史或当前内容"
        try:
            norm_before, version_before = NORMALIZERS[path](before[path])
            norm_after, version_after = NORMALIZERS[path](after[path])
        except (ValueError, json.JSONDecodeError) as err:
            return False, f"{path} 解析失败：{err}"
        if norm_before != norm_after:
            return False, f"{path} 除允许的版本字段外仍有其他变化"
        if version_before == version_after:
            return False, f"{path} 版本未变化"
        if not VERSION_RE.match(version_after):
            return False, f"{path} 版本格式非法：{version_after}"
        versions[path] = version_after

    unique = set(versions.values())
    if len(unique) != 1:
        return False, f"三个版本文件版本不一致：{versions}"
    return True, next(iter(unique))


def git_show(rev: str, path: str) -> str | None:
    proc = subprocess.run(
        ["git", "show", f"{rev}:{path}"],
        capture_output=True,
        text=True,
        check=False,
    )
    return proc.stdout if proc.returncode == 0 else None


def git_changed_files(before: str, head: str) -> list[str]:
    proc = subprocess.run(
        ["git", "diff", "--name-only", before, head],
        capture_output=True,
        text=True,
        check=True,
    )
    return [line for line in proc.stdout.splitlines() if line]


def self_test() -> int:
    cargo_before = '[package]\nname = "qbotmessager"\nversion = "1.0.0"\n\n[dependencies]\nserde = "1"\n'
    cargo_after = cargo_before.replace("1.0.0", "1.0.1")
    lock_before = '[[package]]\nname = "qbotmessager"\nversion = "1.0.0"\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\n'
    lock_after = lock_before.replace('name = "qbotmessager"\nversion = "1.0.0"', 'name = "qbotmessager"\nversion = "1.0.1"')
    package_before = '{\n  "name": "web",\n  "version": "1.0.0",\n  "dependencies": {"next": "16.0.0"}\n}\n'
    package_after = package_before.replace('"version": "1.0.0"', '"version": "1.0.1"')
    files = list(ALLOWED_FILES)

    ok, value = check_changes(
        {
            "backend/Cargo.toml": cargo_before,
            "backend/Cargo.lock": lock_before,
            "web/package.json": package_before,
        },
        {
            "backend/Cargo.toml": cargo_after,
            "backend/Cargo.lock": lock_after,
            "web/package.json": package_after,
        },
        files,
    )
    assert ok and value == "1.0.1", (ok, value)

    # Cargo.lock 依赖包版本变化必须拒绝。
    ok, _ = check_changes(
        {
            "backend/Cargo.toml": cargo_before,
            "backend/Cargo.lock": lock_before,
            "web/package.json": package_before,
        },
        {
            "backend/Cargo.toml": cargo_after,
            "backend/Cargo.lock": lock_after.replace('name = "serde"\nversion = "1.0.0"', 'name = "serde"\nversion = "1.0.1"'),
            "web/package.json": package_after,
        },
        files,
    )
    assert not ok, "依赖版本变化不应通过 release-only"

    # Cargo.toml 依赖版本变化必须拒绝。
    ok, _ = check_changes(
        {
            "backend/Cargo.toml": cargo_before,
            "backend/Cargo.lock": lock_before,
            "web/package.json": package_before,
        },
        {
            "backend/Cargo.toml": cargo_after.replace('serde = "1"', 'serde = "2"'),
            "backend/Cargo.lock": lock_after,
            "web/package.json": package_after,
        },
        files,
    )
    assert not ok, "Cargo.toml 依赖变化不应通过 release-only"

    # 任意未知行/字段变化必须拒绝。
    ok, _ = check_changes(
        {
            "backend/Cargo.toml": cargo_before,
            "backend/Cargo.lock": lock_before,
            "web/package.json": package_before,
        },
        {
            "backend/Cargo.toml": cargo_after.replace('name = "qbotmessager"', 'name = "qbotmessager"\nauthors = ["x"]'),
            "backend/Cargo.lock": lock_after,
            "web/package.json": package_after,
        },
        files,
    )
    assert not ok, "未知字段变化不应通过 release-only"

    # web/package.json 除版本外的键顺序或格式变化必须拒绝。
    reordered_package = (
        '{\n  "version": "1.0.1",\n  "name": "web",\n'
        '  "dependencies": {"next": "16.0.0"}\n}\n'
    )
    ok, _ = check_changes(
        {
            "backend/Cargo.toml": cargo_before,
            "backend/Cargo.lock": lock_before,
            "web/package.json": package_before,
        },
        {
            "backend/Cargo.toml": cargo_after,
            "backend/Cargo.lock": lock_after,
            "web/package.json": reordered_package,
        },
        files,
    )
    assert not ok, "package.json 键顺序变化不应通过 release-only"

    reformatted_package = package_after.replace('  "name"', '    "name"')
    ok, _ = check_changes(
        {
            "backend/Cargo.toml": cargo_before,
            "backend/Cargo.lock": lock_before,
            "web/package.json": package_before,
        },
        {
            "backend/Cargo.toml": cargo_after,
            "backend/Cargo.lock": lock_after,
            "web/package.json": reformatted_package,
        },
        files,
    )
    assert not ok, "package.json 缩进变化不应通过 release-only"

    # 版本不一致必须拒绝。
    ok, _ = check_changes(
        {
            "backend/Cargo.toml": cargo_before,
            "backend/Cargo.lock": lock_before,
            "web/package.json": package_before,
        },
        {
            "backend/Cargo.toml": cargo_after,
            "backend/Cargo.lock": lock_after,
            "web/package.json": package_before.replace('"1.0.0"', '"1.0.2"'),
        },
        files,
    )
    assert not ok, "版本不一致不应通过 release-only"

    base_before = {
        "backend/Cargo.toml": cargo_before,
        "backend/Cargo.lock": lock_before,
        "web/package.json": package_before,
    }
    base_after = {
        "backend/Cargo.toml": cargo_after,
        "backend/Cargo.lock": lock_after,
        "web/package.json": package_after,
    }

    def reject(
        label: str,
        *,
        before: dict[str, str] | None = None,
        after: dict[str, str] | None = None,
        changed_files: list[str] | None = None,
    ) -> str:
        actual_before = base_before if before is None else before
        actual_after = base_after if after is None else after
        actual_changed = files if changed_files is None else changed_files
        result, reason = check_changes(actual_before, actual_after, actual_changed)
        assert not result, f"{label} 不应通过 release-only"
        return reason

    # changed_files 缺失或多余都必须拒绝。
    reason = reject("changed_files 缺少文件", changed_files=files[:2])
    assert "缺少" in reason and "web/package.json" in reason, reason
    reason = reject("changed_files 多余文件", changed_files=[*files, "README.md"])
    assert "多余" in reason and "README.md" in reason, reason

    # 版本未变化必须拒绝。
    reason = reject("所有版本未变化", after=base_before)
    assert "版本未变化" in reason, reason
    reason = reject(
        "单个文件版本未变化",
        after={**base_after, "backend/Cargo.lock": lock_before},
    )
    assert "backend/Cargo.lock 版本未变化" in reason, reason

    # 版本格式非法（包括 build metadata）必须拒绝；预发布版本允许。
    reason = reject(
        "Cargo.toml 版本格式非法",
        after={
            **base_after,
            "backend/Cargo.toml": cargo_after.replace('version = "1.0.1"', 'version = "1.0"'),
        },
    )
    assert "版本格式非法" in reason, reason
    reason = reject(
        "版本带 build metadata",
        after={
            **base_after,
            "backend/Cargo.toml": cargo_after.replace('version = "1.0.1"', 'version = "1.0.1+build"'),
        },
    )
    assert "版本格式非法" in reason, reason

    prerelease_cargo = cargo_before.replace('version = "1.0.0"', 'version = "1.0.1-rc.1"')
    prerelease_lock = lock_before.replace(
        'name = "qbotmessager"\nversion = "1.0.0"',
        'name = "qbotmessager"\nversion = "1.0.1-rc.1"',
    )
    prerelease_package = package_before.replace('"1.0.0"', '"1.0.1-rc.1"')
    ok, value = check_changes(
        base_before,
        {
            "backend/Cargo.toml": prerelease_cargo,
            "backend/Cargo.lock": prerelease_lock,
            "web/package.json": prerelease_package,
        },
        files,
    )
    assert ok and value == "1.0.1-rc.1", (ok, value)

    # Cargo.toml 缺少或重复 [package] version 必须拒绝。
    reason = reject(
        "Cargo.toml 缺少 version",
        after={
            **base_after,
            "backend/Cargo.toml": cargo_after.replace('version = "1.0.1"\n', ""),
        },
    )
    assert "缺少 [package] version" in reason, reason
    reason = reject(
        "Cargo.toml 重复 version",
        after={
            **base_after,
            "backend/Cargo.toml": cargo_after.replace(
                'version = "1.0.1"\n',
                'version = "1.0.1"\nversion = "1.0.1"\n',
            ),
        },
    )
    assert "多个 version 行" in reason, reason

    # Cargo.lock 缺少/重复 qbotmessager 包、缺少/重复 version 必须拒绝。
    reason = reject(
        "Cargo.lock 缺少 qbotmessager 包",
        after={
            **base_after,
            "backend/Cargo.lock": '[[package]]\nname = "serde"\nversion = "1.0.0"\n',
        },
    )
    assert "实际 0 个" in reason, reason
    reason = reject(
        "Cargo.lock 重复 qbotmessager 包",
        after={
            **base_after,
            "backend/Cargo.lock": lock_after
            + '\n[[package]]\nname = "qbotmessager"\nversion = "1.0.1"\n',
        },
    )
    assert "实际 2 个" in reason, reason
    reason = reject(
        "Cargo.lock 缺少 qbotmessager version",
        after={
            **base_after,
            "backend/Cargo.lock": '[[package]]\nname = "qbotmessager"\n\n'
            '[[package]]\nname = "serde"\nversion = "1.0.0"\n',
        },
    )
    assert "缺少 qbotmessager 包的 version" in reason, reason
    reason = reject(
        "Cargo.lock 包内重复 version",
        after={
            **base_after,
            "backend/Cargo.lock": '[[package]]\nname = "qbotmessager"\n'
            'version = "1.0.1"\nversion = "1.0.1"\n\n'
            '[[package]]\nname = "serde"\nversion = "1.0.0"\n',
        },
    )
    assert "多个 version 行" in reason, reason

    # web/package.json 顶层非对象、缺少/重复/非字符串 version、尾随内容与转义字面量都必须拒绝。
    reason = reject(
        "package.json 顶层非对象",
        after={**base_after, "web/package.json": "[]\n"},
    )
    assert "顶层必须是对象" in reason, reason
    reason = reject(
        "package.json 缺少 version",
        after={**base_after, "web/package.json": '{\n  "name": "web"\n}\n'},
    )
    assert "缺少顶层 version" in reason, reason
    reason = reject(
        "package.json 重复 version",
        after={
            **base_after,
            "web/package.json": '{\n  "name": "web",\n'
            '  "version": "1.0.0",\n  "version": "1.0.1"\n}\n',
        },
    )
    assert "重复 version" in reason, reason
    reason = reject(
        "package.json 非字符串 version",
        after={
            **base_after,
            "web/package.json": '{\n  "name": "web",\n  "version": 101\n}\n',
        },
    )
    assert "web/package.json 解析失败" in reason, reason
    reason = reject(
        "package.json 尾随内容",
        after={**base_after, "web/package.json": package_after + "{}\n"},
    )
    assert "web/package.json 解析失败" in reason, reason
    reason = reject(
        "package.json 转义 version 字面量",
        after={
            **base_after,
            "web/package.json": '{\n  "name": "web",\n  "version": "1.0.\\u0031"\n}\n',
        },
    )
    assert "标准字符串字面量" in reason, reason

    # before/after 缺少任一允许文件必须拒绝。
    reason = reject(
        "before 缺少文件",
        before={
            "backend/Cargo.toml": cargo_before,
            "backend/Cargo.lock": lock_before,
        },
    )
    assert "缺少 web/package.json" in reason, reason
    reason = reject(
        "after 缺少文件",
        after={
            "backend/Cargo.toml": cargo_after,
            "backend/Cargo.lock": lock_after,
        },
    )
    assert "缺少 web/package.json" in reason, reason

    # git_show / git_changed_files 与 CLI 路径：在临时仓库中验证成功与失败分支。
    with tempfile.TemporaryDirectory() as tmp:
        repo = Path(tmp)

        def run_git(*args: str) -> str:
            proc = subprocess.run(
                ["git", *args],
                cwd=repo,
                capture_output=True,
                text=True,
                check=True,
            )
            return proc.stdout.strip()

        run_git("init", "-q")
        run_git("config", "user.name", "Test")
        run_git("config", "user.email", "test@example.com")
        run_git("config", "commit.gpgsign", "false")
        (repo / "backend").mkdir()
        (repo / "web").mkdir()
        (repo / "backend/Cargo.toml").write_text(cargo_before, encoding="utf-8")
        (repo / "backend/Cargo.lock").write_text(lock_before, encoding="utf-8")
        (repo / "web/package.json").write_text(package_before, encoding="utf-8")
        run_git("add", "backend/Cargo.toml", "backend/Cargo.lock", "web/package.json")
        run_git("commit", "-q", "-m", "base")
        base = run_git("rev-parse", "HEAD")

        (repo / "backend/Cargo.toml").write_text(cargo_after, encoding="utf-8")
        (repo / "backend/Cargo.lock").write_text(lock_after, encoding="utf-8")
        (repo / "web/package.json").write_text(package_after, encoding="utf-8")
        run_git("add", "backend/Cargo.toml", "backend/Cargo.lock", "web/package.json")
        run_git("commit", "-q", "-m", "chore(release): v1.0.1")
        head = run_git("rev-parse", "HEAD")

        old_cwd = os.getcwd()
        try:
            os.chdir(repo)
            assert sorted(git_changed_files(base, head)) == sorted(files)
            assert git_show(head, "backend/Cargo.toml") == cargo_after
            assert git_show(base, "backend/missing.toml") is None
        finally:
            os.chdir(old_cwd)

        script = Path(__file__).resolve()
        cli = subprocess.run(
            [sys.executable, str(script), "--before", base, "--head", head],
            cwd=repo,
            capture_output=True,
            text=True,
            check=False,
        )
        assert cli.returncode == 0 and cli.stdout.strip() == "1.0.1", (
            cli.returncode,
            cli.stdout,
            cli.stderr,
        )

        (repo / "README.md").write_text("# readme\n", encoding="utf-8")
        run_git("add", "README.md")
        run_git("commit", "-q", "-m", "chore(release): v1.0.1")
        extra_head = run_git("rev-parse", "HEAD")
        cli_fail = subprocess.run(
            [sys.executable, str(script), "--before", base, "--head", extra_head],
            cwd=repo,
            capture_output=True,
            text=True,
            check=False,
        )
        assert cli_fail.returncode == 1 and "多余" in cli_fail.stderr, (
            cli_fail.returncode,
            cli_fail.stdout,
            cli_fail.stderr,
        )

    print("release_only_check self-test passed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="校验 OpenSpec/P0 release-only 提交")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--before")
    parser.add_argument("--head")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.before or not args.head:
        parser.error("需要 --before 与 --head，或 --self-test")
    changed = git_changed_files(args.before, args.head)
    before: dict[str, str] = {}
    after: dict[str, str] = {}
    for path in ALLOWED_FILES:
        old = git_show(args.before, path)
        new = git_show(args.head, path)
        if old is not None:
            before[path] = old
        if new is not None:
            after[path] = new
    ok, reason = check_changes(before, after, changed)
    if not ok:
        print(reason, file=sys.stderr)
        return 1
    print(reason)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
