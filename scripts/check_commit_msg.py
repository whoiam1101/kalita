#!/usr/bin/env python3
"""Validate git commit messages against CONTRIBUTING.md rules."""

from __future__ import annotations

import re
import sys
from pathlib import Path

TYPES = "feat|fix|security|refactor|perf|test|docs|ci|chore"
SCOPES = "core|host|memory|provider|tui|cli|docs|ci|repo"
SUBJECT_RE = re.compile(rf"^({TYPES})\(({SCOPES})\): ([a-z0-9].*)$")
FOOTER_RE = re.compile(r"^(Refs|Fixes|Closes) #[1-9]\d*$")
BYPASS_PREFIXES = ("Merge ", "Revert ", "fixup! ", "squash! ")

MAX_LINES = 10
MAX_LINE_LEN = 72


def validate_message(raw: str) -> list[str]:
    lines = [line.rstrip("\r") for line in raw.splitlines() if not line.startswith("#")]
    while lines and not lines[-1].strip():
        lines.pop()

    if not lines:
        return ["commit message must not be empty"]

    subject = lines[0]
    if subject.startswith(BYPASS_PREFIXES):
        return []

    errors: list[str] = []
    if len(lines) > MAX_LINES:
        errors.append(f"commit message has {len(lines)} lines (max {MAX_LINES})")

    if len(subject) > MAX_LINE_LEN:
        errors.append(f"subject is {len(subject)} chars (max {MAX_LINE_LEN})")
    if subject.endswith("."):
        errors.append("subject must not end with a period")
    if not SUBJECT_RE.match(subject):
        errors.append(
            f"subject must match '<type>(<scope>): <lowercase summary>' "
            f"(types: {TYPES}; scopes: {SCOPES})"
        )

    for idx, line in enumerate(lines[1:], start=2):
        if len(line) > MAX_LINE_LEN:
            errors.append(f"line {idx} is {len(line)} chars (max {MAX_LINE_LEN})")

    if len(lines) == 1:
        return errors

    if lines[1] != "":
        errors.append("separate subject from body/footer with one blank line")
        return errors

    rest = lines[2:]
    if not rest:
        return errors

    if FOOTER_RE.match(rest[-1]) and len(rest) >= 2 and rest[-2] != "":
        errors.append("separate issue footer from body with one blank line")

    return errors


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: check_commit_msg.py <commit-msg-file>", file=sys.stderr)
        return 2

    msg_path = Path(sys.argv[1])
    try:
        raw = msg_path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        print(f"failed to read {msg_path}: {exc}", file=sys.stderr)
        return 1

    errors = validate_message(raw)
    if errors:
        for err in errors:
            print(f"commit-msg: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
