# Contributing

## Code

- Start every source file with a brief C-style header doc (`/*! ... */`) describing what it contains and why it exists.
- Comments are welcome when they explain *why* (invariants, trade-offs, non-obvious decisions);
  avoid restating the code.
- Keep every source file at most 500 lines; split large modules and test suites before they grow past that.
- No `unsafe`.
- No dead code, no `allow` to hide it, no code for later.
- Nothing extra: the smallest change that solves the task. A new dependency needs a reason.
- No `unwrap` or `expect` outside tests.

## Tests

- 100% line coverage in `kalita-core`.
- Every fixed bug gets a test that fails without the fix.
- Tests do not depend on network, time or order.

## Setup

Install [just](https://just.systems) and [pre-commit](https://pre-commit.com), then run once:

```sh
just setup
```

The [hooks](.pre-commit-config.yaml) check formatting, lints, file size, Rust headers, crate boundaries, core purity,
secrets, Markdown, spelling, changelog schema, commit messages, and workflows on commit, and run the tests on push.

## Before a pull request

```sh
just check
```

It runs all hooks, lints, tests, coverage and dependency checks. [CI](.github/workflows/ci.yml) repeats them.

A command used often belongs in the [`justfile`](justfile), with a clear `doc` and no comments.

## Commits

One commit, one change. Keep every commit message readable and **at most 10 lines** total:

```text
<type>(<scope>): <imperative summary, <= 72 chars>

<1–5 short lines (<= 72 chars each) explaining why and key trade-offs>

Refs #<issue>
```

- **Type**: `feat`, `fix`, `security`, `refactor`, `perf`, `test`, `docs`, `ci`, `chore`.
- **Scope**: crate or area (`core`, `host`, `memory`, `provider`, `tui`, `cli`, `docs`, `ci`, `repo`).
- **Subject**: lowercase, imperative mood, no trailing period, max 72 characters.
- **Body**: separated by one blank line; 1–5 short lines or bullets explaining *why* (not a list of edited files).
  May be omitted only for trivial one-line fixes.
- **Issue**: optional footer separated by a blank line (`Refs #123`, `Fixes #123`, or `Closes #123`).
- **Total**: at most 10 lines including blank lines and footer.

## Changelog

Record notable changes in [`changelog/`](changelog/README.md) as dated TOML files (`YYYY-MM-DD.toml`). The
`changelog-schema` hook validates the schema on commit and in CI.

## Release notes

GitHub Release descriptions are generated deterministically by [`scripts/release_notes.py`](scripts/release_notes.py)
(`just release-notes vX.Y.Z`) from typed commit subjects, `breaking = true` changelog entries, and `ROADMAP.md`
headings. Keep commit subjects concise and factual because they appear verbatim in releases.

## Versioning

Kalita uses Semantic Versioning (`vX.Y.Z`, matching `workspace.package.version` in [`Cargo.toml`](Cargo.toml) without
the `v` prefix). Bump `Cargo.toml` on release tags rather than per commit:

- **`X` (MAJOR)**: architecture generation or incompatible change to `journal.jsonl` (`VERSION`), `kalita-core` ports,
  config schema, or CLI behavior. `0` marks pre-release development before freezing `v1.0.0`.
- **`Y` (MINOR)**: new [roadmap](ROADMAP.md) milestone while `X = 0` (such as `v0.1.0` core, `v0.2.0` runner), or a
  backward-compatible feature when `X >= 1`. Resets `Z` to `0`.
- **`Z` (PATCH)**: bug fixes, security patches, internal refactors, or docs changes with no new features and no
  breaking changes.

Before `v1.0.0`, incompatible changes bump `Y` (and `VERSION` when the journal format changes) and set `breaking = true`
in `changelog/`. Starting at `v1.0.0`, incompatible changes bump `X`.
