#!/usr/bin/env python3
"""Validate dated TOML files in changelog/ against schema v1."""

from __future__ import annotations

import datetime
import re
import sys
import tomllib
from pathlib import Path

CHANGELOG_DIR = Path(__file__).resolve().parent.parent / "changelog"
ALLOWED_NON_TOML = {"README.md"}
DATE_FILE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}\.toml$")
SECTION_HEADER_RE = re.compile(r"^\[\[\s*([a-z]+)\s*\]\](?:\s*#.*)?$")
MULTILINE_STRING_RE = re.compile(r'"""|\'\'\'')
FORBIDDEN_LINE_CHARS = ("\n", "\r", "\t", "\x0b", "\x0c", "\u0085", "\u2028", "\u2029")

SECTION_ORDER = (
    "security",
    "feat",
    "fix",
    "perf",
    "refactor",
    "test",
    "docs",
    "ci",
    "chore",
)
SECTION_RANK = {name: idx for idx, name in enumerate(SECTION_ORDER)}
ROOT_META = ("schema", "date")
ROOT_ALLOWED = set(ROOT_META) | set(SECTION_ORDER)

ENTRY_REQUIRED = {"scope", "summary"}
ENTRY_ALLOWED = ENTRY_REQUIRED | {"breaking", "details", "refs"}
SCOPES = {"core", "host", "memory", "provider", "tui", "cli", "docs", "ci", "repo"}
MAX_SUMMARY_LEN = 100


def is_single_line(value: str) -> bool:
    return bool(value) and value == value.strip() and not any(ch in value for ch in FORBIDDEN_LINE_CHARS)


def validate_entry(path: Path, section: str, idx: int, entry: object, errors: list[str]) -> None:
    prefix = f"{path} {section}[{idx}]"
    if not isinstance(entry, dict):
        errors.append(f"{prefix}: expected a table")
        return

    keys = set(entry.keys())
    missing = sorted(ENTRY_REQUIRED - keys)
    extra = sorted(keys - ENTRY_ALLOWED)
    if missing:
        errors.append(f"{prefix}: missing required keys {missing}")
    if extra:
        errors.append(f"{prefix}: unknown keys {extra}")

    scope = entry.get("scope")
    if type(scope) is not str or scope not in SCOPES:
        errors.append(f"{prefix}.scope: expected one of {sorted(SCOPES)}")

    summary = entry.get("summary")
    if type(summary) is not str or not is_single_line(summary):
        errors.append(f"{prefix}.summary: expected a non-empty trimmed single line")
    else:
        if len(summary) > MAX_SUMMARY_LEN:
            errors.append(f"{prefix}.summary: length {len(summary)} exceeds {MAX_SUMMARY_LEN}")
        if summary.endswith("."):
            errors.append(f"{prefix}.summary: remove trailing period")

    if "breaking" in entry and type(entry["breaking"]) is not bool:
        errors.append(f"{prefix}.breaking: expected boolean")

    if "details" in entry:
        details = entry["details"]
        if type(details) is not list or not details:
            errors.append(f"{prefix}.details: expected non-empty array of strings")
        else:
            for j, item in enumerate(details):
                if type(item) is not str or not is_single_line(item):
                    errors.append(f"{prefix}.details[{j}]: expected non-empty trimmed single line")

    if "refs" in entry:
        refs = entry["refs"]
        if type(refs) is not list or not refs:
            errors.append(f"{prefix}.refs: expected non-empty array of strings")
        else:
            for j, item in enumerate(refs):
                if type(item) is not str or not item or any(ch.isspace() for ch in item):
                    errors.append(f"{prefix}.refs[{j}]: expected non-empty string without spaces")


def validate_section_order(
    path: Path, text: str, data: dict[str, object], has_meta: bool, errors: list[str]
) -> None:
    if has_meta and list(data.keys())[:2] != list(ROOT_META):
        errors.append(f"{path}: file must start with `schema` followed by `date`")

    if MULTILINE_STRING_RE.search(text):
        errors.append(f"{path}: multiline TOML strings are not allowed")
        return

    counts: dict[str, int] = {}
    closed_sections: set[str] = set()
    current_section = ""
    max_rank = -1
    max_section = ""
    for lineno, raw in enumerate(text.splitlines(), start=1):
        stripped = raw.strip()
        if not stripped.startswith("[["):
            continue
        match = SECTION_HEADER_RE.match(stripped)
        if not match or match.group(1) not in SECTION_RANK:
            errors.append(f"{path}:{lineno}: invalid section header {stripped!r}")
            continue
        section = match.group(1)
        rank = SECTION_RANK[section]
        if current_section and section != current_section:
            closed_sections.add(current_section)
        if section in closed_sections:
            errors.append(f"{path}:{lineno}: section [[{section}]] must not be split across other sections")
        elif rank < max_rank:
            errors.append(
                f"{path}:{lineno}: section [[{section}]] must appear before [[{max_section}]] "
                f"(order: {', '.join(SECTION_ORDER)})"
            )
        if rank > max_rank:
            max_rank = rank
            max_section = section
        current_section = section
        counts[section] = counts.get(section, 0) + 1

    for section in SECTION_ORDER:
        if section not in data:
            continue
        entries = data[section]
        if type(entries) is list and counts.get(section, 0) != len(entries):
            errors.append(f"{path}.{section}: write each entry as a [[{section}]] table")


def validate_file(path: Path, expected_date: datetime.date, errors: list[str]) -> None:
    try:
        text = path.read_text(encoding="utf-8")
        data = tomllib.loads(text)
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as exc:
        errors.append(f"{path}: failed to parse TOML: {exc}")
        return

    keys = set(data.keys())
    missing = sorted(set(ROOT_META) - keys)
    extra = sorted(keys - ROOT_ALLOWED)
    if missing:
        errors.append(f"{path}: missing required keys {missing}")
    if extra:
        errors.append(f"{path}: unknown keys {extra}")

    schema = data.get("schema")
    if type(schema) is not int or schema != 1:
        errors.append(f"{path}.schema: expected integer 1")

    file_date = data.get("date")
    if type(file_date) is not datetime.date:
        errors.append(f"{path}.date: expected TOML date {expected_date.isoformat()}")
    elif file_date != expected_date:
        errors.append(f"{path}.date: {file_date.isoformat()} does not match filename {expected_date.isoformat()}")

    present_sections = [s for s in SECTION_ORDER if s in data]
    if not present_sections:
        errors.append(f"{path}: expected at least one section from {list(SECTION_ORDER)}")
        return

    validate_section_order(path, text, data, not missing, errors)

    for section in present_sections:
        entries = data[section]
        if type(entries) is not list or not entries:
            errors.append(f"{path}.{section}: expected non-empty array of tables")
            continue
        for idx, entry in enumerate(entries):
            validate_entry(path, section, idx, entry, errors)


def check_dir(directory: Path) -> list[str]:
    if not directory.is_dir():
        return [f"missing {directory}/ directory"]

    errors: list[str] = []
    for path in sorted(directory.iterdir()):
        if path.is_symlink():
            errors.append(f"{path}: symlinks are not allowed in changelog/")
            continue
        if not path.is_file():
            errors.append(f"{path}: unexpected non-file entry in changelog/")
            continue
        if path.name in ALLOWED_NON_TOML:
            continue
        if not DATE_FILE_RE.match(path.name):
            errors.append(f"{path}: filename must match YYYY-MM-DD.toml")
            continue
        try:
            expected_date = datetime.date.fromisoformat(path.stem)
        except ValueError:
            errors.append(f"{path}: invalid calendar date in filename")
            continue
        validate_file(path, expected_date, errors)
    return errors


def main() -> int:
    errors = check_dir(CHANGELOG_DIR)
    if errors:
        for err in errors:
            print(err, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
