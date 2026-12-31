# Kalita

Follow [DOCTRINE.md](DOCTRINE.md) and [CONTRIBUTING.md](CONTRIBUTING.md). Architecture:
[docs/architecture.html](docs/architecture.html).
Run `just check` before finishing.

- [`kalita-core`](crates/kalita-core) has no I/O, clock or async and depends on no other Kalita crate.
- Other crates depend on `kalita-core`, never on each other. Only the `kalita` binary sees them all.
- Changing the journal format requires a new [`VERSION`](crates/kalita-core/src/record.rs).
- Start every Rust file with a brief C-style header doc (`/*! ... */`) and keep every source file at most 500 lines.
- Follow the commit message format in [CONTRIBUTING.md](CONTRIBUTING.md) (`<type>(<scope>): <summary>`, optional body
  and issue footer, max 10 lines).
- Log behavior, architecture, docs, or tooling changes in [changelog/](changelog/README.md) using the dated TOML schema.
- Keep OS/shell code and tests macOS-portable and explicitly `flock(..., Unlock)` guards in `Drop`
  (see [review-axes.md](.agents/skills/dev-workflow/references/review-axes.md)).
- Follow [dev-workflow](.agents/skills/dev-workflow/SKILL.md) for roadmap stages, multi-axis reviews, and releases.
