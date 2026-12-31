---
name: dev-workflow
description: >-
  Orchestrate Kalita development stages: implement a roadmap stage or multi-file feature, run
  parallel multi-axis reviews, or close and release a stage with commits, push, and tags.
---

# Stage Development Workflow

You are the **orchestrator**. Delegate code changes to implementer subagents and critique to
read-only reviewer subagents. Reserve your own context for scoping, completeness verification,
triage, `just check`, and git/release operations.

Follow [DOCTRINE.md](../../../DOCTRINE.md) for design boundaries,
[CONTRIBUTING.md](../../../CONTRIBUTING.md) for coding, testing, commit, and SemVer rules, and
[changelog/README.md](../../../changelog/README.md) for changelog entries.

**Entry points**: start at Step 1 for a roadmap stage or multi-file feature, Step 4 for a
standalone multi-axis review (treating the requested scope or working diff as the checklist), or
Step 6 for closeout and release of already-reviewed work.

## Human Gates

Pause and wait for explicit user approval at two points:

1. **Plan gate**: required before dispatching code on any roadmap stage, multi-subtask work, or
   change touching multiple crates, security/trust boundaries, or `kalita-core`/journal contracts.
   Skip only for a single-slice, single-area change or an explicit user waiver.
2. **Publish gate**: required before any `git push` or creating/pushing a release tag. If any edit
   occurs after approval, re-run `just check` and re-confirm before pushing.

## 1. Scope and Decompose

1. Record `<stage-base>` (`git rev-parse HEAD`) before any subtask commits.
2. Read [DOCTRINE.md](../../../DOCTRINE.md), the target stage in
   [ROADMAP.md](../../../ROADMAP.md), and the relevant sections of
   [docs/architecture.html](../../../docs/architecture.html). Delegate broad codebase surveys to a
   read-only `research` subagent.
3. Write a concrete **acceptance checklist** mapping every target `ROADMAP.md` bullet, relevant
   `DOCTRINE.md` boundary and `docs/architecture.html` invariant, and required test.
4. Choose the execution shape:
   - **Compact stage** (single slice): one implementer subagent covering the stage.
   - **Multi-subtask stage**: ordered vertical subtasks with explicit file/module ownership so
     concurrent workers edit disjoint paths (land shared traits/contracts first, then run
     independent subtasks sequentially or in isolated workspaces).
5. **Plan gate**: when required by Human Gates, present the decomposition, ownership boundaries,
   and acceptance checklist to the user and wait for approval.

**Done when**: `<stage-base>` is recorded, every target requirement and invariant maps to an
acceptance checklist item, ownership boundaries are explicit, and any required Plan gate is
approved.

## Execution Loop

Run Steps 2–5 and a **Slice Commit** (Step 6) for each slice in order (one slice for a compact
stage; each subtask serially for a multi-subtask stage). Once all subtasks of a multi-subtask stage
land, run a **stage-wide review** (Steps 4–5) across `<stage-base>..HEAD` before **Stage Closeout
and Release** (Step 6).

## 2. Implement and Integrate

1. Launch an implementer subagent with:
   - its exact acceptance checklist items and file/module ownership;
   - pointers to [DOCTRINE.md](../../../DOCTRINE.md), the relevant
     [docs/architecture.html](../../../docs/architecture.html) sections, and
     [CONTRIBUTING.md](../../../CONTRIBUTING.md) constraints, plus the macOS/BSD portability and
     explicit `flock` unlock invariants in [references/review-axes.md](references/review-axes.md)
     when touching host/OS code, shell scripts, or filesystem/process tests;
   - explicit boundaries: edit only assigned ownership paths, leave `git commit`, `git tag`, and
     `git push` to the orchestrator, keep changes minimal with invariant and failure-path tests,
     and verify `just lint` and `just test` pass locally.
2. If the slice ran in an isolated workspace or branch, integrate one slice at a time onto `HEAD`,
   resolve conflicts on shared files (`Cargo.toml`, `lib.rs`, `changelog/`), and remove the
   temporary workspace before integrating the next slice.

**Done when**: the slice is integrated onto `HEAD`, all assigned items are complete, and
`just lint` + `just test` pass on the slice.

## 3. Verify Completeness and Baseline Gates

Run this step on the integrated tree before launching reviewers so review focuses on substance
rather than mechanical failures:

1. Inspect the integrated diff against every item on the acceptance checklist. Verify every
   requirement is fully implemented with minimal scope and every edited path stays within assigned
   ownership.
2. Run `just check`.
3. Send any missing items, out-of-scope edits, or `just check` failures back to the implementer
   and repeat this step.

**Done when**: every checklist item is verified in the integrated diff, edits stay within assigned
ownership, and `just check` exits 0.

## 4. Multi-Axis Review

1. Read [references/review-axes.md](references/review-axes.md) to select active review axes and
   use the Reviewer Brief Contract.
2. Launch parallel read-only `research` subagents — one per active axis — passing each only its
   assigned axis rubric, the target diff (`git diff` plus any untracked files from
   `git status --short` for an uncommitted slice, or `<stage-base>..HEAD` for stage-wide review),
   and the acceptance checklist.

**Done when**: every launched reviewer returns a structured report (`PASS` or `CHANGES_REQUESTED`)
accounting for every bullet in its assigned axis.

## 5. Triage and Bounded Fix Loop

1. Deduplicate findings across axes, discard false positives, and keep validated `Blocker` and
   `Important` items (apply `Nit` items only when trivial and low-risk).
2. If any edit is needed (including `Nit` edits):
   - Dispatch a fix subagent (or resume the implementer) with the prioritized list, preserving
     ownership and no-git boundaries; add a regression test for every bug fix per
     [CONTRIBUTING.md](../../../CONTRIBUTING.md).
   - Run `just check`.
   - During stage-wide review (where earlier subtasks are already committed), commit validated
     fixes as new atomic `fix(<scope>): ...` commits rather than amending earlier subtasks or
     folding code fixes into the closeout commit.
   - Re-run reviewers on every axis that raised `Blocker` or `Important` findings **plus** any
     other active axis whose domain the fix diff touches (always including `Security and Isolation`
     when production code or security-sensitive files change), passing the exact fix diff
     (`git diff` plus any new untracked files before commit, or `<pre-fix>..HEAD` after commit).
3. Cap post-review fix+re-review cycles at **3 rounds per review gate** (resetting per subtask gate
   and again for the stage-wide gate). If any validated `Blocker` or `Important` finding remains
   unresolved after round 3, stop and escalate to the user with the open findings and options.

**Done when**: `just check` exits 0 and every re-reviewed axis returns `PASS` with zero unresolved
`Blocker`/`Important` findings (or execution has stopped before Step 6 for round-3 user
escalation).

## 6. Commit, Close Stage, Push, and Tag

### Git Safety Guardrails

- Stage explicit paths after reviewing `git status --short` and `git diff --cached` (never use
  `git add -A` or `git add .`).
- Keep all git hooks active (never pass `--no-verify`, `-n`, or `SKIP=...`).
- Never force-push, overwrite tags (`git tag -f`), or rewrite committed/pushed history without
  explicit user approval.

### Slice Commit (compact stage or each subtask)

1. Add or update `changelog/YYYY-MM-DD.toml` if the slice introduces a notable behavior,
   architecture, docs, or tooling change.
2. Run `just check`, stage explicit slice paths, and create one atomic commit following
   [CONTRIBUTING.md](../../../CONTRIBUTING.md) (`<type>(<scope>): <summary>`, max 10 lines).

### Stage Closeout and Release

1. Ensure `changelog/YYYY-MM-DD.toml` covers the stage per
   [changelog/README.md](../../../changelog/README.md).
2. Update completed checkboxes and `(done)`/`(next)` (`(готово)`/`(дальше)`) milestone headings in
   both [ROADMAP.md](../../../ROADMAP.md) and [ROADMAP.ru.md](../../../ROADMAP.ru.md), and update
   [docs/architecture.html](../../../docs/architecture.html) if implementation refined any
   contract.
3. If cutting a SemVer release (`vX.Y.Z` per
   [CONTRIBUTING.md](../../../CONTRIBUTING.md#versioning)):
   - bump `workspace.package.version` in [Cargo.toml](../../../Cargo.toml) and refresh `Cargo.lock`
     with `cargo update --workspace`;
   - update the version badge and crate status table in [README.md](../../../README.md) and
     [README.ru.md](../../../README.ru.md);
   - verify `vX.Y.Z` matches `workspace.package.version` and does not already exist locally or on
     the target remote;
   - preview the deterministic release notes with `just release-notes vX.Y.Z --target HEAD` per
     [references/release-notes.md](references/release-notes.md).
4. Whenever closeout or release edits exist, run a final `just check`, stage explicit paths, and
   create the closeout/release commit.
5. **Publish gate**: present the current branch, target remote/ref, clean `git status --short`,
   commit list against upstream (`@{u}..HEAD` or target ref), `just check` result, any proposed
   tag (`vX.Y.Z`), and the generated release notes preview to the user and wait for approval.
6. After approval:
   - push commits explicitly to the approved remote and branch (`git push <remote> <branch>`);
   - if cutting a release, create an annotated tag (`git tag -a vX.Y.Z -m "vX.Y.Z: <title>"`) and
     push it (`git push <remote> vX.Y.Z`);
     [.github/workflows/release.yml](../../../.github/workflows/release.yml) runs
     `scripts/release_notes.py` to publish the release body. If the commit push succeeds and the
     tag push fails, retry only the tag push.

**Done when**: working tree is clean, `just check` passed on `HEAD`, and all approved commits and
tags are pushed.
