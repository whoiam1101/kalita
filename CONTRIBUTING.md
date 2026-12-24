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

The [hooks](.pre-commit-config.yaml) check formatting, lints, file size, secrets, Markdown, spelling and workflows on
commit, and run the tests on push.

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

- **Type**: `feat`, `fix`, `refactor`, `perf`, `test`, `docs`, `ci`, `chore`.
- **Scope**: crate or area (`core`, `host`, `provider`, `tui`, `docs`, `ci`, `repo`).
- **Subject**: lowercase, imperative mood, no trailing period, max 72 characters.
- **Body**: separated by one blank line; 1–5 short lines or bullets explaining *why* (not a list of edited files).
  May be omitted only for trivial one-line fixes.
- **Issue**: optional footer separated by a blank line (`Refs #123`, `Fixes #123`, or `Closes #123`).
- **Total**: at most 10 lines including blank lines and footer.
