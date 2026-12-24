#!/usr/bin/env python3
"""Enforce CONTRIBUTING.md and AGENTS.md code and architecture rules."""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
MAX_SOURCE_LINES = 500
CORE_CRATE = "kalita-core"
BIN_CRATE = "kalita"
FORBIDDEN_CORE_DEPS = {"tokio", "async-std", "smol", "reqwest", "ureq", "hyper", "mio"}

CORE_NON_TEST_FORBIDDEN = (
    (re.compile(r"\bstd::fs\b"), "std::fs"),
    (re.compile(r"\bstd::process\b"), "std::process"),
    (re.compile(r"\bstd::env\b"), "std::env"),
    (re.compile(r"\basync\s+(fn|move|\{)"), "async"),
)
CORE_ALL_FORBIDDEN = (
    (re.compile(r"\bstd::net\b"), "std::net"),
    (re.compile(r"\bSystemTime\b"), "SystemTime"),
    (re.compile(r"\bInstant\b"), "Instant"),
)
BLOCK_COMMENT_RE = re.compile(r"/\*.*?\*/", re.DOTALL)
LINE_COMMENT_RE = re.compile(r"//[^\n]*")
RUST_HEADER_RE = re.compile(r"\A/\*!(.*?)\*/", re.DOTALL)


def strip_rust_comments(text: str) -> str:
    no_blocks = BLOCK_COMMENT_RE.sub(" ", text)
    return LINE_COMMENT_RE.sub("", no_blocks)


def split_non_test_code(text: str) -> str:
    marker = re.search(r"^\s*#\[cfg\(test\)\]", text, re.MULTILINE)
    return text[: marker.start()] if marker else text


def check_source_file(path: Path, root: Path, errors: list[str]) -> None:
    rel = path.relative_to(root)
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        errors.append(f"{rel}: failed to read UTF-8 source: {exc}")
        return

    line_count = len(text.splitlines())
    if line_count > MAX_SOURCE_LINES:
        errors.append(f"{rel}: {line_count} lines (max {MAX_SOURCE_LINES})")

    if path.suffix != ".rs":
        return

    header = RUST_HEADER_RE.match(text)
    if not header or not re.sub(r"[\s*]", "", header.group(1)):
        errors.append(f"{rel}: must start with a non-empty C-style header doc (/*! ... */)")

    if rel.parts[:3] != ("crates", CORE_CRATE, "src"):
        return

    stripped_all = strip_rust_comments(text)
    for pattern, label in CORE_ALL_FORBIDDEN:
        if pattern.search(stripped_all):
            errors.append(f"{rel}: forbidden {label} in {CORE_CRATE}")

    is_test_file = "tests" in rel.parts or rel.name == "tests.rs"
    if rel.name == "ports.rs" or is_test_file:
        return

    non_test = strip_rust_comments(split_non_test_code(text))
    for pattern, label in CORE_NON_TEST_FORBIDDEN:
        if pattern.search(non_test):
            errors.append(f"{rel}: forbidden {label} in pure {CORE_CRATE}")


def check_crate_manifest(path: Path, root: Path, errors: list[str]) -> None:
    rel = path.relative_to(root)
    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as exc:
        errors.append(f"{rel}: failed to parse Cargo.toml: {exc}")
        return

    pkg = data.get("package")
    crate_name = pkg.get("name") if isinstance(pkg, dict) else None
    if not isinstance(crate_name, str) or not crate_name:
        errors.append(f"{rel}: missing [package].name")
        return

    lints = data.get("lints")
    if not isinstance(lints, dict) or lints.get("workspace") is not True:
        errors.append(f"{rel}: must inherit workspace lints ([lints] workspace = true)")

    dep_tables = ("dependencies", "dev-dependencies", "build-dependencies")
    deps: set[str] = set()
    for table_name in dep_tables:
        table = data.get(table_name)
        if isinstance(table, dict):
            deps.update(table.keys())

    kalita_deps = sorted(d for d in deps if d == BIN_CRATE or d.startswith("kalita-"))
    if crate_name == CORE_CRATE:
        if kalita_deps:
            errors.append(f"{rel}: {CORE_CRATE} must not depend on Kalita crates {kalita_deps}")
        bad_runtime = sorted(deps & FORBIDDEN_CORE_DEPS)
        if bad_runtime:
            errors.append(f"{rel}: {CORE_CRATE} must not depend on I/O or async crates {bad_runtime}")
    elif crate_name != BIN_CRATE:
        illegal = [d for d in kalita_deps if d != CORE_CRATE]
        if illegal:
            errors.append(
                f"{rel}: {crate_name} may depend on {CORE_CRATE} alone among Kalita crates, found {illegal}"
            )


def check_repo(root: Path) -> list[str]:
    errors: list[str] = []
    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for manifest in sorted(crates_dir.glob("*/Cargo.toml")):
            check_crate_manifest(manifest, root, errors)
        for rs_file in sorted(crates_dir.rglob("*.rs")):
            check_source_file(rs_file, root, errors)

    scripts_dir = root / "scripts"
    if scripts_dir.is_dir():
        for py_file in sorted(scripts_dir.rglob("*.py")):
            check_source_file(py_file, root, errors)

    return errors


def main() -> int:
    errors = check_repo(REPO_ROOT)
    if errors:
        for err in errors:
            print(err, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
