#!/usr/bin/env python3
"""Unit tests for deterministic typed release note generation."""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS_DIR))

import release_notes


def git(cwd: Path, *args: str) -> str:
    env = {
        **os.environ,
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_AUTHOR_NAME": "Test",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "Test",
        "GIT_COMMITTER_EMAIL": "test@example.com",
        "GIT_AUTHOR_DATE": "2026-12-30T12:00:00Z",
        "GIT_COMMITTER_DATE": "2026-12-30T12:00:00Z",
    }
    res = subprocess.run(
        ["git", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false", *args],
        cwd=cwd,
        env=env,
        check=True,
        text=True,
        capture_output=True,
    )
    return res.stdout.strip()


class ReleaseNotesTests(unittest.TestCase):
    def test_render_orders_sections_excludes_release_commit_and_links_issues(self) -> None:
        commits = [
            release_notes.CommitEntry("a" * 40, "aaaaaaa", "fix", "host", "fix lock race", ("#12",)),
            release_notes.CommitEntry("b" * 40, "bbbbbbb", "feat", "core", "add sanitizer"),
            release_notes.CommitEntry("c" * 40, "ccccccc", "security", "cli", "refuse symlinks"),
            release_notes.CommitEntry("d" * 40, "ddddddd", "chore", "repo", "release v0.5.0"),
            release_notes.CommitEntry("e" * 40, "eeeeeee", "test", "cli", "add rollback test"),
            release_notes.CommitEntry("f" * 40, "fffffff", None, None, "Revert old thing"),
        ]
        breaking = [release_notes.BreakingEntry("core", "Remove Event::Sandbox")]

        out = release_notes.render_release_notes(
            tag="v0.5.0",
            prev_tag="v0.4.0",
            repo="whoiam1101/kalita",
            summary="API formats, manual gate, and headless CLI.",
            commits=commits,
            breaking=breaking,
            changelog_files=["changelog/2026-12-30.toml"],
        )

        self.assertNotIn("release v0.5.0", out)
        order = [
            out.index("### breaking"),
            out.index("### security"),
            out.index("### feat"),
            out.index("### fix"),
            out.index("### test"),
            out.index("### other"),
            out.index("### Install"),
            out.index("### Links"),
        ]
        self.assertEqual(order, sorted(order))
        self.assertIn("- **core**: Remove Event::Sandbox", out)
        self.assertIn(
            f"- **host**: fix lock race ([aaaaaaa](https://github.com/whoiam1101/kalita/commit/{'a' * 40})) (#12)",
            out,
        )
        self.assertIn(
            "https://raw.githubusercontent.com/whoiam1101/kalita/v0.5.0/install.sh",
            out,
        )
        self.assertIn("--version v0.5.0", out)
        self.assertIn("https://github.com/whoiam1101/kalita/compare/v0.4.0...v0.5.0", out)
        self.assertIn("[Changelog](https://github.com/whoiam1101/kalita/blob/v0.5.0/changelog/2026-12-30.toml)", out)

    def test_extract_roadmap_summary_strips_status_suffixes(self) -> None:
        roadmap = (
            "## v0.4.0: Config trust (done)\n"
            "## v0.5.0: API formats, manual gate, and headless CLI (next)\n"
        )
        self.assertEqual(
            release_notes.extract_roadmap_summary(roadmap, "v0.5.0"),
            "API formats, manual gate, and headless CLI.",
        )
        self.assertIsNone(release_notes.extract_roadmap_summary(roadmap, "v0.5.1"))

    def test_end_to_end_temp_repo_determinism_and_breaking_diff(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            git(root, "init", "-b", "main")
            (root / "ROADMAP.md").write_text(
                "## v0.1.0: Initial (done)\n## v0.2.0: Next stage (done)\n",
                encoding="utf-8",
            )
            (root / "changelog").mkdir()
            (root / "changelog" / "2026-12-30.toml").write_text(
                'schema = 1\ndate = 2026-12-30\n\n[[refactor]]\nscope = "core"\n'
                'summary = "Old breaking change"\nbreaking = true\n',
                encoding="utf-8",
            )
            git(root, "add", "ROADMAP.md", "changelog/2026-12-30.toml")
            git(root, "commit", "-m", "feat(core): initial commit")
            git(root, "tag", "-a", "v0.1.0", "-m", "v0.1.0: Initial")

            (root / "changelog" / "2026-12-30.toml").write_text(
                'schema = 1\ndate = 2026-12-30\n\n[[feat]]\nscope = "cli"\n'
                'summary = "Add new CLI"\n\n[[refactor]]\nscope = "core"\n'
                'summary = "Old breaking change"\nbreaking = true\n\n'
                '[[refactor]]\nscope = "cli"\nsummary = "New breaking change"\nbreaking = true\n',
                encoding="utf-8",
            )
            git(root, "add", "changelog/2026-12-30.toml")
            git(root, "commit", "-m", "feat(cli): add headless command\n\nWhy body.\n\nCloses #7")
            feat_sha = git(root, "rev-parse", "HEAD")

            (root / "README.md").write_text("hi\n", encoding="utf-8")
            git(root, "add", "README.md")
            git(root, "commit", "-m", "chore(repo): release v0.2.0")
            git(root, "tag", "-a", "v0.2.0", "-m", "v0.2.0: Next stage")

            first = release_notes.generate_release_notes(root, tag="v0.2.0")
            second = release_notes.generate_release_notes(root, tag="v0.2.0")
            self.assertEqual(first, second)
            self.assertTrue(first.startswith("Next stage.\n\n### breaking\n\n- **cli**: New breaking change"))
            self.assertNotIn("Old breaking change", first)
            self.assertNotIn("release v0.2.0", first)
            self.assertIn(f"([{feat_sha[:7]}](https://github.com/whoiam1101/kalita/commit/{feat_sha})) (#7)", first)
            self.assertIn("https://github.com/whoiam1101/kalita/compare/v0.1.0...v0.2.0", first)

    def test_validation_rejects_bad_tags_and_repo(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(ValueError):
                release_notes.generate_release_notes(root, tag="0.5.0")
            with self.assertRaises(ValueError):
                release_notes.generate_release_notes(root, tag="v0.5.0", prev_tag="bad")
            with self.assertRaises(ValueError):
                release_notes.generate_release_notes(root, tag="v0.5.0", repo="bad repo")

    def test_parses_and_renders_memory_scope(self) -> None:
        raw = f"{'m' * 40}\x1fmmmmmmm\x1ffeat(memory): add project graph store\x1fRefs #9\n\x1e"
        parsed = release_notes.parse_commits(raw)
        self.assertEqual(len(parsed), 1)
        self.assertEqual(parsed[0].kind, "feat")
        self.assertEqual(parsed[0].scope, "memory")
        self.assertEqual(parsed[0].summary, "add project graph store")
        self.assertEqual(parsed[0].issues, ("#9",))

        out = release_notes.render_release_notes(
            tag="v0.6.0",
            prev_tag="v0.5.0",
            repo="whoiam1101/kalita",
            summary="Project graph memory.",
            commits=parsed,
            breaking=[],
            changelog_files=[],
        )
        self.assertIn(
            f"- **memory**: add project graph store ([mmmmmmm](https://github.com/whoiam1101/kalita/commit/{'m' * 40})) (#9)",
            out,
        )


if __name__ == "__main__":
    unittest.main()
