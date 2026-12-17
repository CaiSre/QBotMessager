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
import re
import subprocess
import sys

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
