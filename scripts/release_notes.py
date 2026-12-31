#!/usr/bin/env python3
"""Generate deterministic typed Markdown release notes from git history."""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_REPO = "whoiam1101/kalita"

CANONICAL_SECTIONS: tuple[str, ...] = (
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

SEMVER_TAG_RE = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
TYPES = "|".join(CANONICAL_SECTIONS)
SCOPES = "core|host|memory|provider|tui|cli|docs|ci|repo"
SUBJECT_RE = re.compile(rf"^({TYPES})\(({SCOPES})\): (.+)$")
FOOTER_RE = re.compile(r"^(?:Refs|Fixes|Closes) (#[1-9]\d*)$")
ROADMAP_SUFFIX_RE = re.compile(r"\s+\((?:done|next)\)\s*$")
CHANGELOG_FILE_RE = re.compile(r"^changelog/\d{4}-\d{2}-\d{2}\.toml$")


@dataclass(frozen=True)
class CommitEntry:
    full_sha: str
    short_sha: str
    kind: str | None
    scope: str | None
    summary: str
    issues: tuple[str, ...] = ()


@dataclass(frozen=True)
class BreakingEntry:
    scope: str
    summary: str


def parse_semver(tag: str) -> tuple[int, int, int] | None:
    match = SEMVER_TAG_RE.match(tag)
    if not match:
        return None
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def run_git(repo_root: Path, args: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    cmd = [
        "git",
        "--no-pager",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "gc.auto=0",
        *args,
    ]
    return subprocess.run(
        cmd,
        cwd=repo_root,
        check=check,
        text=True,
        capture_output=True,
    )


def ref_exists(repo_root: Path, ref: str) -> bool:
    res = run_git(repo_root, ["rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"], check=False)
    return res.returncode == 0


def find_previous_tag(repo_root: Path, tag: str, target_ref: str) -> str | None:
    target_ver = parse_semver(tag)
    if target_ver is None:
        return None
    res = run_git(repo_root, ["tag", "--merged", target_ref, "--list", "v*"])
    candidates: list[tuple[tuple[int, int, int], str]] = []
    for raw in res.stdout.splitlines():
        name = raw.strip()
        ver = parse_semver(name)
        if ver is not None and ver < target_ver:
            candidates.append((ver, name))
    if not candidates:
        return None
    candidates.sort()
    return candidates[-1][1]


def git_show_text(repo_root: Path, ref: str, rel_path: str) -> str | None:
    res = run_git(repo_root, ["show", f"{ref}:{rel_path}"], check=False)
    if res.returncode != 0:
        return None
    return res.stdout


def extract_roadmap_summary(roadmap_text: str | None, tag: str) -> str | None:
    if not roadmap_text:
        return None
    prefix = f"## {tag}:"
    for line in roadmap_text.splitlines():
        if line.startswith(prefix):
            title = line[len(prefix) :].strip()
            title = ROADMAP_SUFFIX_RE.sub("", title).strip()
            if title:
                return title if title.endswith(".") else f"{title}."
    return None


def extract_tag_summary(repo_root: Path, tag: str) -> str | None:
    res = run_git(repo_root, ["for-each-ref", "--format=%(contents:subject)", f"refs/tags/{tag}"], check=False)
    if res.returncode != 0:
        return None
    subject = res.stdout.strip()
    if not subject:
        return None
    for prefix in (f"{tag}: ", f"{tag} - ", f"{tag} "):
        if subject.startswith(prefix):
            subject = subject[len(prefix) :].strip()
            break
    if not subject or SUBJECT_RE.match(subject):
        return None
    return subject if subject.endswith(".") else f"{subject}."


def parse_commits(raw_log: str) -> list[CommitEntry]:
    entries: list[CommitEntry] = []
    for record in raw_log.split("\x1e"):
        record = record.strip("\n")
        if not record:
            continue
        parts = record.split("\x1f", 3)
        if len(parts) < 3:
            continue
        full_sha, short_sha, subject = parts[0].strip(), parts[1].strip(), parts[2].strip()
        body = parts[3] if len(parts) == 4 else ""
        issues: list[str] = []
        for line in body.splitlines():
            m_footer = FOOTER_RE.match(line.strip())
            if m_footer and m_footer.group(1) not in issues:
                issues.append(m_footer.group(1))
        m_sub = SUBJECT_RE.match(subject)
        if m_sub:
            entries.append(
                CommitEntry(
                    full_sha=full_sha,
                    short_sha=short_sha,
                    kind=m_sub.group(1),
                    scope=m_sub.group(2),
                    summary=m_sub.group(3),
                    issues=tuple(issues),
                )
            )
        else:
            entries.append(
                CommitEntry(
                    full_sha=full_sha,
                    short_sha=short_sha,
                    kind=None,
                    scope=None,
                    summary=subject,
                    issues=tuple(issues),
                )
            )
    return entries


def load_commits(repo_root: Path, prev_tag: str | None, target_ref: str) -> list[CommitEntry]:
    rev_range = f"{prev_tag}..{target_ref}" if prev_tag else target_ref
    res = run_git(
        repo_root,
        ["log", "--no-merges", "--reverse", "--format=%H%x1f%h%x1f%s%x1f%b%x1e", rev_range, "--"],
    )
    return parse_commits(res.stdout)


def extract_breaking_from_toml(raw: str | None) -> list[BreakingEntry]:
    if not raw:
        return []
    data = tomllib.loads(raw)
    found: list[BreakingEntry] = []
    for section in CANONICAL_SECTIONS:
        items = data.get(section)
        if not isinstance(items, list):
            continue
        for item in items:
            if isinstance(item, dict) and item.get("breaking") is True:
                scope = item.get("scope")
                summary = item.get("summary")
                if isinstance(scope, str) and isinstance(summary, str):
                    found.append(BreakingEntry(scope=scope, summary=summary))
    return found


def find_touched_changelogs(repo_root: Path, prev_tag: str | None, target_ref: str) -> list[str]:
    if prev_tag:
        res = run_git(
            repo_root,
            ["diff", "--name-only", "--diff-filter=AM", prev_tag, target_ref, "--", "changelog"],
        )
    else:
        res = run_git(repo_root, ["ls-tree", "-r", "--name-only", target_ref, "--", "changelog"])
    files = sorted(line.strip() for line in res.stdout.splitlines() if CHANGELOG_FILE_RE.match(line.strip()))
    return files


def find_new_breaking_entries(
    repo_root: Path,
    prev_tag: str | None,
    target_ref: str,
    changelog_files: list[str],
) -> list[BreakingEntry]:
    new_entries: list[BreakingEntry] = []
    for rel_path in changelog_files:
        cur = extract_breaking_from_toml(git_show_text(repo_root, target_ref, rel_path))
        prev = (
            set(extract_breaking_from_toml(git_show_text(repo_root, prev_tag, rel_path)))
            if prev_tag
            else set()
        )
        for entry in cur:
            if entry not in prev and entry not in new_entries:
                new_entries.append(entry)
    return new_entries


def format_commit_bullet(entry: CommitEntry, repo: str) -> str:
    commit_link = f"[{entry.short_sha}](https://github.com/{repo}/commit/{entry.full_sha})"
    issue_suffix = "".join(f" ({issue})" for issue in entry.issues)
    if entry.scope:
        return f"- **{entry.scope}**: {entry.summary} ({commit_link}){issue_suffix}"
    return f"- {entry.summary} ({commit_link}){issue_suffix}"


def render_release_notes(
    *,
    tag: str,
    prev_tag: str | None,
    repo: str,
    summary: str | None,
    commits: list[CommitEntry],
    breaking: list[BreakingEntry],
    changelog_files: list[str],
) -> str:
    release_summary = f"release {tag}"
    filtered = [
        c
        for c in commits
        if not (c.kind == "chore" and c.scope == "repo" and c.summary == release_summary)
    ]

    grouped: dict[str, list[CommitEntry]] = {sec: [] for sec in CANONICAL_SECTIONS}
    other: list[CommitEntry] = []
    for entry in filtered:
        if entry.kind in grouped:
            grouped[entry.kind].append(entry)
        else:
            other.append(entry)

    blocks: list[str] = []
    if summary:
        blocks.append(summary)

    if breaking:
        lines = ["### breaking", ""]
        lines.extend(f"- **{item.scope}**: {item.summary}" for item in breaking)
        blocks.append("\n".join(lines))

    for sec in CANONICAL_SECTIONS:
        items = grouped[sec]
        if not items:
            continue
        lines = [f"### {sec}", ""]
        lines.extend(format_commit_bullet(entry, repo) for entry in items)
        blocks.append("\n".join(lines))

    if other:
        lines = ["### other", ""]
        lines.extend(format_commit_bullet(entry, repo) for entry in other)
        blocks.append("\n".join(lines))

    install_block = "\n".join(
        [
            "### Install",
            "",
            "```sh",
            "curl --proto '=https' --tlsv1.2 -fsSL \\",
            f"  https://raw.githubusercontent.com/{repo}/{tag}/install.sh \\",
            f"  | sh -s -- --version {tag}",
            "```",
            "",
            "Prebuilt tarballs for Linux (`x86_64`, `aarch64`) and macOS (`x86_64`, `aarch64`) "
            "ship with `SHA256SUMS` below.",
        ]
    )
    blocks.append(install_block)

    link_lines = [
        "### Links",
        "",
        f"- [Roadmap](https://github.com/{repo}/blob/{tag}/ROADMAP.md)",
    ]
    if len(changelog_files) == 1:
        path = changelog_files[0]
        link_lines.append(f"- [Changelog](https://github.com/{repo}/blob/{tag}/{path})")
    else:
        for path in changelog_files:
            date_label = Path(path).stem
            link_lines.append(f"- [Changelog ({date_label})](https://github.com/{repo}/blob/{tag}/{path})")
    if prev_tag:
        link_lines.append(f"- Full changelog: https://github.com/{repo}/compare/{prev_tag}...{tag}")
    blocks.append("\n".join(link_lines))

    return "\n\n".join(blocks) + "\n"


def generate_release_notes(
    repo_root: Path,
    *,
    tag: str,
    prev_tag: str | None = None,
    target_ref: str | None = None,
    repo: str = DEFAULT_REPO,
) -> str:
    if parse_semver(tag) is None:
        raise ValueError(f"tag '{tag}' must match vX.Y.Z")
    if prev_tag is not None and parse_semver(prev_tag) is None:
        raise ValueError(f"previous tag '{prev_tag}' must match vX.Y.Z")
    if not REPO_RE.match(repo):
        raise ValueError(f"invalid repository '{repo}'")

    resolved_target = target_ref or (tag if ref_exists(repo_root, tag) else "HEAD")
    if not ref_exists(repo_root, resolved_target):
        raise ValueError(f"git ref '{resolved_target}' not found")

    resolved_prev = prev_tag if prev_tag is not None else find_previous_tag(repo_root, tag, resolved_target)
    if resolved_prev is not None and not ref_exists(repo_root, resolved_prev):
        raise ValueError(f"previous tag '{resolved_prev}' not found")

    roadmap = git_show_text(repo_root, resolved_target, "ROADMAP.md")
    summary = extract_roadmap_summary(roadmap, tag) or extract_tag_summary(repo_root, tag)
    commits = load_commits(repo_root, resolved_prev, resolved_target)
    changelog_files = find_touched_changelogs(repo_root, resolved_prev, resolved_target)
    breaking = find_new_breaking_entries(repo_root, resolved_prev, resolved_target, changelog_files)

    return render_release_notes(
        tag=tag,
        prev_tag=resolved_prev,
        repo=repo,
        summary=summary,
        commits=commits,
        breaking=breaking,
        changelog_files=changelog_files,
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Generate deterministic typed Markdown release notes.")
    parser.add_argument("--tag", required=True, help="Release tag in vX.Y.Z format.")
    parser.add_argument("--prev", default=None, help="Previous SemVer tag (auto-detected when omitted).")
    parser.add_argument("--target", default=None, help="Git ref to inspect (defaults to --tag or HEAD).")
    parser.add_argument("--repo", default=DEFAULT_REPO, help="GitHub owner/repo slug.")
    parser.add_argument("--output", default=None, help="Optional output Markdown file path.")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        notes = generate_release_notes(
            REPO_ROOT,
            tag=args.tag,
            prev_tag=args.prev,
            target_ref=args.target,
            repo=args.repo,
        )
    except (ValueError, subprocess.CalledProcessError, tomllib.TOMLDecodeError) as exc:
        print(f"release-notes: {exc}", file=sys.stderr)
        return 1

    if args.output:
        Path(args.output).write_text(notes, encoding="utf-8")
    else:
        sys.stdout.write(notes)
    return 0


if __name__ == "__main__":
    sys.exit(main())
