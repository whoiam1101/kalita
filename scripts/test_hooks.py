#!/usr/bin/env python3
"""Unit tests for custom pre-commit hook scripts."""

from __future__ import annotations

import datetime
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import check_changelog
import check_commit_msg
import check_repo_rules
import release_notes


class ChangelogTests(unittest.TestCase):
    def test_valid_file_with_inline_comment_and_spacing(self) -> None:
        body = (
            "schema = 1\n"
            "date = 2026-12-25\n\n"
            "[[ security ]] # note\n"
            'scope = "host"\n'
            'summary = "Protect git hooks"\n\n'
            "[[feat]]\n"
            'scope = "memory"\n'
            'summary = "Add project graph memory store"\n\n'
            "[[fix]]\n"
            'scope = "core"\n'
            'summary = "Clamp counter overflow"\n'
        )
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "2026-12-25.toml"
            p.write_text(body, encoding="utf-8")
            errs: list[str] = []
            check_changelog.validate_file(p, datetime.date(2026, 12, 25), errs)
            self.assertEqual(errs, [])

    def test_rejects_bad_utf8_multiline_split_and_empty_arrays(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            bad_utf8 = d / "2026-12-25.toml"
            bad_utf8.write_bytes(b"\xff\xfe")
            errs: list[str] = []
            check_changelog.validate_file(bad_utf8, datetime.date(2026, 12, 25), errs)
            self.assertTrue(errs)

            cases = [
                'schema = 1\ndate = 2026-12-25\n\n[[fix]]\nscope = "core"\nsummary = """\n[[feat]]\n"""\n',
                'schema = 1\ndate = 2026-12-25\n\n[[fix]]\nscope = "core"\nsummary = "A"\n\n[[feat]]\nscope = "core"\nsummary = "B"\n\n[[fix]]\nscope = "core"\nsummary = "C"\n',
                'schema = 1\ndate = 2026-12-25\n\n[[fix]]\nscope = "core"\nsummary = "A"\ndetails = []\n',
                'schema = 1\ndate = 2026-12-25\n\n[[fix]]\nscope = "core"\nsummary = "A"\nrefs = []\n',
                'schema = 1\ndate = 2026-12-25\n\n[[fix]]\nscope = "core"\nsummary = "A\tB"\n',
            ]
            for body in cases:
                bad_utf8.write_text(body, encoding="utf-8")
                errs = []
                check_changelog.validate_file(bad_utf8, datetime.date(2026, 12, 25), errs)
                self.assertTrue(errs, f"expected failure for {body!r}")

    def test_rejects_unknown_scope(self) -> None:
        body = (
            "schema = 1\n"
            "date = 2026-12-25\n\n"
            "[[feat]]\n"
            'scope = "unknown"\n'
            'summary = "Reject unregistered scope"\n'
        )
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "2026-12-25.toml"
            p.write_text(body, encoding="utf-8")
            errs: list[str] = []
            check_changelog.validate_file(p, datetime.date(2026, 12, 25), errs)
            self.assertTrue(any("scope" in e for e in errs))

    def test_rejects_symlink_in_changelog_dir(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            target = d / "README.md"
            target.write_text("# hi\n", encoding="utf-8")
            (d / "2026-12-25.toml").symlink_to(target)
            errs = check_changelog.check_dir(d)
            self.assertTrue(any("symlink" in e for e in errs))


class CommitMsgTests(unittest.TestCase):
    def test_valid_messages(self) -> None:
        self.assertEqual(check_commit_msg.validate_message("feat(core): add state machine\n"), [])
        self.assertEqual(check_commit_msg.validate_message("feat(memory): add graph index\n"), [])
        self.assertEqual(
            check_commit_msg.validate_message(
                "security(host): isolate .git read-only\n\nPrevent hook planting via parent rename.\n\nRefs #42\n"
            ),
            [],
        )
        self.assertEqual(check_commit_msg.validate_message("Merge branch 'main'\n"), [])

    def test_invalid_messages(self) -> None:
        bad = [
            "",
            "Feat(core): uppercase type",
            "feat(core): Uppercase summary",
            "feat(core): trailing period.",
            "feat(unknown): bad scope",
            "feat(core): " + "a" * 70,
            "feat(core): missing blank line\nbody line",
            "feat(core): footer stuck to body\n\nBody line\nRefs #12",
            "feat(core): too many lines\n\n" + "\n".join(f"line {i}" for i in range(9)),
        ]
        for msg in bad:
            self.assertTrue(check_commit_msg.validate_message(msg), f"expected failure for {msg!r}")


class RepoRulesTests(unittest.TestCase):
    def test_repo_rules_catches_violations(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            core_src = root / "crates" / "kalita-core" / "src"
            core_src.mkdir(parents=True)
            (root / "crates" / "kalita-core" / "Cargo.toml").write_text(
                '[package]\nname = "kalita-core"\n[dependencies]\ntokio = "1"\n',
                encoding="utf-8",
            )
            (core_src / "lib.rs").write_text("pub fn bad() { let _ = std::fs::read(\"x\"); }\n", encoding="utf-8")

            host_dir = root / "crates" / "kalita-host"
            host_dir.mkdir(parents=True)
            (host_dir / "Cargo.toml").write_text(
                '[package]\nname = "kalita-host"\n[lints]\nworkspace = true\n[dependencies]\nkalita-provider = "0.1"\n',
                encoding="utf-8",
            )
            errs = check_repo_rules.check_repo(root)
            joined = "\n".join(errs)
            self.assertIn("workspace lints", joined)
            self.assertIn("tokio", joined)
            self.assertIn("header doc", joined)
            self.assertIn("std::fs", joined)
            self.assertIn("kalita-provider", joined)

    def test_current_repo_passes(self) -> None:
        self.assertEqual(check_repo_rules.check_repo(check_repo_rules.REPO_ROOT), [])

    def test_scope_lists_match_across_scripts(self) -> None:
        changelog_scopes = check_changelog.SCOPES
        commit_scopes = set(check_commit_msg.SCOPES.split("|"))
        release_scopes = set(release_notes.SCOPES.split("|"))
        self.assertEqual(changelog_scopes, commit_scopes)
        self.assertEqual(changelog_scopes, release_scopes)


if __name__ == "__main__":
    unittest.main()
