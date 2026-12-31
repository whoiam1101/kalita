# Multi-Axis Review Rubric

Axis rubric and brief contract for Step 4 of [dev-workflow](../SKILL.md). Focus on semantic and
architectural defects that automated `just check` hooks and compiler lints cannot catch.

## Core Axes

Use all four axes by default for code stages.

### 1. Architecture and Contracts

Check:

- Alignment with [DOCTRINE.md](../../../../DOCTRINE.md),
  [docs/architecture.html](../../../../docs/architecture.html), and the target
  [ROADMAP.md](../../../../ROADMAP.md) items.
- Semantic core purity and crate boundaries beyond static import checks (e.g., hidden global state,
  wall-clock assumptions, or leaking host details across `kalita-core` ports).
- `VERSION` in `crates/kalita-core/src/record.rs` is bumped whenever the serialized journal format
  or semantics change.
- Minimal scope ("nothing extra"): no speculative abstractions, unused plumbing, or unjustified
  dependencies.

### 2. Security and Isolation

Check against Kalita's threat model in [DOCTRINE.md](../../../../DOCTRINE.md),
[ROADMAP.md](../../../../ROADMAP.md),
[docs/architecture.html](../../../../docs/architecture.html),
[docs/memory.md](../../../../docs/memory.md), and [docs/team.md](../../../../docs/team.md):

- External isolation honesty and fail-closed boundaries: no OS sandbox claims, config trust
  violations, non-TTY fail-closed refusal for both `manual`/`ask` prompts and unfamiliar `.kalita/`
  (including `.kalita/memory/` and `.kalita/teams/`), and trust confirmation via
  `$XDG_STATE_HOME/kalita/` without auto-resuming foreign state.
- Process and secret hygiene: scrub configured `key_env` from all non-provider host child processes
  (`bash`, host `git`, `$EDITOR`, MCP wrappers), pass `GIT_TERMINAL_PROMPT=0`, defensive CLI flags
  on host `git` (`--no-pager`, `-c core.hooksPath=/dev/null`, `-c core.fsmonitor=false`,
  `-c core.sshCommand=false`, `-c protocol.ext.allow=never`, `-c gc.auto=0`), and neutralized
  `filter.*`/`diff.*`/`merge.*` drivers (or driver/filter-free plumbing), keep `bash` closed
  `stdin` / no TTY / timeout + process-group `SIGTERM -> SIGKILL` / `OutputLimit`, enforce
  `0700`/`0600` permissions and `.kalita/.gitignore` (`*`), and redact secrets before persistence
  (`team.jsonl`, `kalita-memory`, commit titles/diffs) or provider submission.
- Trust boundaries and transcript integrity: user vs project `.kalita/config.toml` restrictions
  (project may only tighten caps or switch `auto` -> `manual`, never redirect keys or silently swap
  local -> remote), blocking forged `user`-role `transcript.json` edits in `auto` mode,
  prompt-injection diff visibility, and ANSI/OSC/C0 sanitization.
- Filesystem, cleanup, and panic safety: `openat` + `O_NOFOLLOW`, symlink/path-traversal resistance
  (`transcript.json`, `--file`/`--scope`, `kalita clean` + `LOCK_NB`), and avoiding panics (e.g.,
  unchecked indexing or misused `#[expect]`) on untrusted input.
- Multi-agent and ecosystem boundaries: authenticated per-peer `0600` Unix-socket broker in
  unguessable per-peer nonce socket dirs within the portable `sun_path` bound (`<= 103` usable
  bytes / `< 104` B), portable peer-credential and PGID verification (`SO_PEERCRED` on Linux;
  `getpeereid`/`LOCAL_PEERCRED` + `LOCAL_PEERPID` on macOS, verifying
  `getpgid(peer_pid) == peer_active_pgid`), honest same-UID broker boundary framing,
  per-session/peer `home/`, broker-enforced `ro` tier and `manual`/policy gate, `human: false`
  tagging, spawn/budget/turn/deadline caps, user-only MCP with explicit per-tool approval, and no
  project-over-user skill shadowing.

### 3. Correctness and Resilience

Check:

- State-machine invariants, boundary values, integer overflow/saturation, and size/depth/output
  caps.
- Lifecycle and failure paths: timeouts, signal handling, process-group cleanup, cancellation,
  partial reads/writes, and `kill -9` crash recovery.
- Concurrency, file locks, and file-descriptor or child-process leaks.
- Explicit `flock` release: wrap locked descriptors in a `Drop` guard immediately after `flock`
  succeeds (before retry/inode-verification branches) and call `flock(..., Unlock)` in `Drop` so
  concurrent `fork() -> exec()` cannot pin advisory locks across FD close.
- macOS/BSD portability (since local `just check` runs on Linux): handle `stat.st_mode` via
  `rustix::fs::Mode` rather than `u32` masks/casts, use POSIX/BSD CLI flag order (`chmod -- <mode>
  <file>`, `mktemp -d -- <template>`, `tar -czf <archive> -C <dir>`), pair any `/proc` logic with a
  non-Linux fallback, and manually check `#[cfg(not(target_os = "linux"))]` blocks against
  `clippy::pedantic`.

### 4. Tests and Maintainability

Check:

- Tests assert real invariants and negative/failure paths rather than superficial line execution.
- Tests are deterministic (no network, wall-clock, or execution-order dependence) and every bug
  fix is paired with a regression test that fails without the fix.
- macOS/BSD test portability: canonicalize `TempDir` roots before comparing against child
  `getcwd()`/`HOME` paths (`/var` -> `/private/var`), create test FIFOs with `mkfifo` (not
  `mknodat`), unlock raw `flock` test handles before drop, and allow brief PID 1 zombie settle
  (plus non-Linux `ps` zombie check) after `SIGKILL`.
- Clarity and semantic documentation accuracy: readable decomposition, comments explaining *why*,
  and accurate updates to docs, `ROADMAP*.md`, `README*.md`, and `changelog/` entries.

## Situational Axes

Add or prune axes to match the stage:

- **TUI and Terminal** (add for `kalita-tui` stages): verify terminal invariants in
  [ROADMAP.md](../../../../ROADMAP.md) (`v0.7.0`/`v0.8.0`) and
  [docs/architecture.html](../../../../docs/architecture.html) — Alternate Screen restore on exit
  and panic, ANSI/OSC sanitization, Unicode width and `SIGWINCH` reflow, Bracketed Paste, focus
  preservation during `manual` prompts, Cyrillic shortcuts, and ANSI-16 light/dark themes.
- **Provider Wire and Transport** (add for `kalita-provider` stages): verify transport and format
  invariants in [ROADMAP.md](../../../../ROADMAP.md) (`v0.4.0`/`v0.5.0`) and
  [docs/architecture.html](../../../../docs/architecture.html) — SSE framing and partial chunks,
  retry/reset semantics, cancellation responsiveness, pre-flight context window checks,
  cross-format conversion fidelity, and cache-prefix drop behavior.
- **Docs or tooling-only stages**: run **Architecture and Contracts** and **Tests and
  Maintainability**; include **Security and Isolation** when scripts, hooks, CI workflows,
  permissions, doctrine, architecture/memory/team specs, or guardrail docs (`DOCTRINE*.md`,
  `docs/architecture.html`, `docs/memory*.md`, `docs/team*.md`, `.agents/skills/`, `AGENTS.md`),
  or dependency policy configs (`deny.toml`) change.

## Reviewer Brief Contract

Instruct every reviewer subagent to:

1. Operate strictly read-only without editing files or running state-changing commands.
2. Inspect the actual diff and surrounding code, citing exact `path:line` evidence for every
   finding.
3. Stay strictly within its assigned axis and account for every bullet in that axis before
   returning `PASS`.
4. Return this exact structure:

```markdown
## Axis: <axis name>
Verdict: PASS | CHANGES_REQUESTED

### Blocker
- `path/to/file.rs:42` — <violated invariant or concrete risk>. Fix: <actionable direction>.

### Important
- `path/to/file.rs:88` — <edge case, test gap, or contract drift>. Fix: <actionable direction>.

### Nit
- `path/to/file.rs:120` — <minor polish>.
```

Omit empty severity sections. Use `Blocker` for broken invariants, security vulnerabilities,
crash/data-loss bugs, violated repo rules, or missing acceptance items; `Important` for edge-case
bugs, missing negative tests, or contract drift; `Nit` for low-risk style or clarity polish.
