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
[docs/architecture.html](../../../../docs/architecture.html), and
[docs/memory.md](../../../../docs/memory.md):

- Fail-closed defaults: sandbox startup and probe failures, `--no-sandbox` forcing `manual` even
  interactively, non-TTY `--no-sandbox` refusal, and config trust violations.
- Sandbox isolation and mounts: `bwrap` namespace, capability, session, env, and network isolation;
  read-only `.git` (including worktree `.git` files and submodules), read-only `.kalita/` stub and
  `work/out`, `--ro-bind` project mode, `seccomp`/Landlock hardening, and proxy SSRF/DNS-rebinding
  blocks (loopback, RFC1918, link-local, IMDS).
- Trust boundaries and transcript integrity: user vs project `.kalita/config.toml` restrictions,
  external repo trust (`$XDG_STATE_HOME/kalita/`) without auto-resuming foreign `.kalita/` state,
  blocking/flagging forged `user`-role transcript edits in `auto` mode, prompt-injection diff
  visibility, and secret redaction before provider submission.
- Filesystem, cleanup, and panic safety: `openat` + `O_NOFOLLOW`, symlink/path-traversal resistance
  (including `kalita clean` and active-session locks), `0700`/`0600` permissions, and avoiding
  panics (e.g., unchecked indexing or misused `#[expect]`) on untrusted input.
- Multi-agent and ecosystem boundaries: child agents never exceed parent rights, authenticated
  Unix-socket broker without raw mailbox exposure, per-agent `.kalita/home`, `human: false`
  tagging, spawn-depth/budget caps, user-only MCP with explicit per-tool approval, and no
  project-over-user skill shadowing.

### 3. Correctness and Resilience

Check:

- State-machine invariants, boundary values, integer overflow/saturation, and size/depth/output
  caps.
- Lifecycle and failure paths: timeouts, signal handling, process-group cleanup, cancellation,
  partial reads/writes, and `kill -9` crash recovery.
- Concurrency, file locks, and file-descriptor or child-process leaks.

### 4. Tests and Maintainability

Check:

- Tests assert real invariants and negative/failure paths rather than superficial line execution.
- Tests are deterministic (no network, wall-clock, or execution-order dependence) and every bug
  fix is paired with a regression test that fails without the fix.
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
  permissions, doctrine, memory-spec, or guardrail docs (`DOCTRINE*.md`, `docs/memory*.md`,
  `.agents/skills/`, `AGENTS.md`), or dependency policy configs (`deny.toml`) change.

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
