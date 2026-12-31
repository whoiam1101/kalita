# Terminal Interface Specification (`kalita-tui` and Headless CLI)

English | [Русский](tui.ru.md)

Design specification for Kalita's terminal interface across `v0.5.0` (headless CLI), `v0.7.0` (minimal TUI foundation),
`v0.8.0` (operator control and inspection), `v0.9.0` (daily-driver ergonomics, onboarding, and skills), `v0.10.0`
(secret redaction), `v1.0.0` (contract freeze and verification), and `v2.0.0` (self-managing agent team monitoring
`1 -> N -> 1`). This is a living design reference: layout and keybinding details may evolve during implementation while
preserving crate boundaries, terminal security invariants, and calm minimalism. Interactive visual preview (Russian):
[tui-preview.html](tui-preview.html).

Aligned with [DOCTRINE.md](../DOCTRINE.md), [ROADMAP.md](../ROADMAP.md), [docs/architecture.html](architecture.html),
[docs/memory.md](memory.md), and [docs/team.md](team.md).

## 1. Philosophy: Calm Minimalism Without Blind Spots

Kalita's interface follows two rules: **zero unnecessary chrome** and **zero operator blind spots**.

- **One borderless stream in Alternate Screen**: the entire terminal belongs to the conversation and command output,
  with no permanent sidebars, multi-pane dashboards, or ASCII boxes around every message.
- **Facts without commentary (Doctrine #17)**: the UI renders state-machine facts, spend, KV cache, commands, and diffs
  as-is. Every non-human message (`human: false`: `[team]`, `[memory]`, harness notices) stays visually distinct from
  human input.
- **Zero overhead for `N = 1` (Doctrine #18)**: while one agent runs, no team chrome appears. When the run expands
  (`1 -> N`), a compact observation layer appears and collapses cleanly when the team finishes (`N -> 1`).
- **Staged delivery without future scaffolding (Doctrine #18)**: this document describes the end-to-end target design,
  but each milestone (`v0.5.0`, `v0.7.0`, `v0.8.0`, `v0.9.0`, `v2.0.0`) adds only the `UiEvent`/`UiAction` variants,
  modules, and screens needed by that milestone.
- **Roadmap alignment**: the changed-files and unified diff inspector (`ChangedFiles` / `DiffLoaded`, Section 7.1)
  ships in `v0.8.0`; an interactive TUI memory graph browser is intentionally omitted because `kalita mem graph` CLI
  already covers graph visualization ([docs/memory.md](memory.md)), leaving only collapsed `[memory]` attachment markers
  in the TUI stream.
- **Stability over flash**: flicker-free synchronized rendering, strict protection against hostile TTY sequences,
  bounded memory under `stdout` floods, and guaranteed terminal restoration on exit, signals, and panics.

## 2. Crate Boundaries and Contracts (Doctrine #15–16)

`kalita-tui` depends **only** on `kalita-core`. It never imports `kalita-host`, `kalita-provider`, `kalita-memory`, or
`kalita-team`, never invokes `git`, never reads `project/.kalita/` or `~/.config/kalita/`, and opens no network
connections. The `kalita` binary wires all crates together.

```text
kalita-core::Event ──┐
host (tail, git,     ├──▶ [kalita orchestrator] ──▶ UiEvent ──▶ [kalita-tui] (UiState + render)
      broker, trust) │                                                │
team / memory DTO ───┘◀───────────────────────────── UiAction ◀───────┘
```

### 2.1. Startup Configuration (`TuiOptions`)

Because `kalita-tui` never reads config files directly, the `kalita` orchestrator passes a flat `TuiOptions` struct at
startup sourced strictly from user config (`~/.config/kalita/`, `[tui]` section; project `.kalita/config.toml` cannot
alter terminal behavior, `osc52`, or `$EDITOR` selection):

| `[tui]` key | Type / default | Purpose |
|---|---|---|
| `mouse_capture` | `bool` (`true`) | Capture mouse wheel and clicks (toggled live via `F2` / `/mouse`) |
| `osc52` | `bool` (`true`) | Allow write-only clipboard copy via `OSC 52` |
| `subtle_tint` | `bool` (`false`) | Optional soft background tint for diffs/composer when `COLORTERM=truecolor|24bit` |
| `max_prose_width` | `u16` (`100`) | Soft prose wrap width on wide terminals (`width > 110`) |
| `notify` (`v0.9.0+`) | `"off" \| "bell" \| "osc9"` (`"off"`) | Optional completion / `manual`-wait terminal alert |
| `notify_after_s` (`v0.9.0+`) | `u64` (`10`) | Minimum turn duration (seconds) before emitting a completion alert (`manual` alerts immediately) |

Standard environment variables `NO_COLOR` (disables ANSI colors while keeping structural `Bold`/`Dim`/`Underline`) and
`TERM=dumb` (forces headless non-TUI mode) are respected automatically.

### 2.2. Inbound `UiEvent` Stream (Strictly Staged)

`kalita-tui` owns the `UiEvent` enum and flat display DTOs:

- **Stage `v0.7.0` (core loop and baseline `v0.5.0` `manual` mode):**
  - `SessionLoaded { meta: SessionMetaDto, replay: Vec<Record> }` — explicit initialization or `--resume` boundary:
    resets `UiState`, replays stored journal records without live animations, and sets session metadata.
  - `Core(kalita_core::Event)` — `Saved(Vec<Record>)`, `Live(Ticket, Live)`, `Unload { plan, applied }`,
    `Problem(String)`.
  - `CommandOutput { ticket, chunk, truncated_bytes }` — incremental output stream for the active `bash` command.
  - `CommandFinished { ticket, exit_summary, elapsed_ms, total_lines }` — live metadata for a finished command (absent
    on `--resume` journal replay, where blocks degrade cleanly to `Record::End { status }`).
  - `Meta(SessionMetaDto)` — model, `auto`/`manual` policy, `branch: Option<String>` (`None` outside git repositories
    and before repo trust confirmation), and `turns`/`cost`/`window`/`timeout_s` limits.
  - `TrustPrompt(TrustPromptDto)` — unfamiliar `.kalita/` confirmation screen: canonical repo path, `O_NOFOLLOW` list
    of discovered files and subdirectories (`config.toml`, `sessions/`, `memory/`, `teams/`, including unexpected
    symlinks), `.kalita/config.toml` restriction summary, and `trust once` / `trust repo` / `abort`.
  - `ApprovalRequested(ApprovalPromptDto)` — baseline `manual` request (`approval_id`, `ticket`, visibly-escaped
    command text, reason, truncation flag); `v0.7.0` supports `AllowOnce | Deny`.
  - `ApprovalResolved { approval_id, outcome }` — immediately clears a card on decision, timeout, cancel, or process
    exit.
  - `ResumedFromSuspend` — orchestrator signal after `SIGCONT` to restore active TTY modes, re-arm the teardown flag,
    and run `terminal.clear()`.
- **Stage `v0.8.0` (operator control and inspection):**
  - Extend `SessionMetaDto` with `read_only: bool` (`ro` broker mode) and `ApprovalPromptDto` with
    `allow_rule_preview: Option<RulePreviewDto>` (exact rule pattern and `~/.config/kalita/` target path).
  - `ChangedFiles(ChangedFilesDto)` — modified-file summary (`status`, path, `+ins/-del`), recomputed by the host
    strictly after `End` (and `submit`/`sync` in `v2.0.0`), only inside git repositories.
  - `DiffLoaded { path, unified_diff, truncated }` — lazy unified diff loaded on demand.
  - `OutputFileLoaded { out_path, offset, content, total_bytes, truncated }` — paged lazy read of `work/out/` echoing
    `offset`.
  - `TranscriptDiff(TranscriptDiffDto)` — bounded readable diff for `Record::Edit` carrying edit origin
    (`Model | Plan | Operator`) and explicit role highlighting (`user` / `human: true`).
  - `SessionList(Vec<SessionSummaryDto>)` — session summaries for the switch/resume palette.
  - `EditorFinished(EditorResultDto)` — completion of synchronous `$EDITOR` handoff (composer draft return or
    `Input::Edit` result for `transcript.json`).
- **Stage `v0.9.0` (daily-driver ergonomics, onboarding, and skills):**
  - Extend `SessionMetaDto` and `SessionSummaryDto` with `title: Option<String>` (loaded from an `0600` `O_NOFOLLOW`
    sidecar metadata file inside `sessions/<id>/`, keeping `journal.jsonl` at `VERSION = 1`).
  - `OnboardingPrompt(ConfigSetupDto)` — interactive first-run setup (triggered strictly on `NotFound` for the default
    user config `$XDG_CONFIG_HOME/kalita/config.toml` / `~/.config/kalita/config.toml`, never on corrupt/symlinked
    configs) and `/config` view/editor carrying provider presets, custom `base_url` fields, configured endpoints,
    `key_env` presence flags (allowing omitted `key_env` on local loopback endpoints; never passing raw secret values),
    and validation errors.
  - `OptionsUpdated(TuiOptions)` — pushes updated user `[tui]` settings (`notify`, `notify_after_s`, `subtle_tint`,
    `max_prose_width`) live after `SaveConfig`.
  - `PathCandidates(Vec<String>)` — host-collected project-relative paths for `@path` fuzzy autocomplete (gated on repo
    trust, FD-pinned `openat(O_DIRECTORY | O_NOFOLLOW)` skipping symlinks, case-insensitively excluding `.git`/`.kalita`,
    honoring `.gitignore`/`info/exclude`, bounded DoS caps, single-line sanitized).
  - `LocalCommandOutput { id, chunk, truncated_bytes }` / `LocalCommandFinished { id, exit_summary, elapsed_ms }` —
    sanitized bounded output for `! <cmd>` local shell passthrough (excluded from `journal.jsonl`, `work/out/`, and
    provider context; costing zero LLM turns).
  - `ModelList(Vec<ModelOptionDto>)` and `SkillList(Vec<SkillSummaryDto>)` — selectable configured same-format
    endpoints/models (`/model`) and namespaced user/project `SKILL.md` entries (`/skill`).
  - `ContextReport(ContextReportDto)` — host-side `UnloadTracker` and per-turn breakdown supplementing `State` totals
    for `/cost` and `/context`.
- **Stage `v2.0.0` (teams `1 -> N -> 1`):**
  - Per-peer routing: `PeerCore { peer_id, event: kalita_core::Event }` and `peer_id: String` on all per-peer events
    (`CommandOutput`, `CommandFinished`, `OutputFileLoaded`, `TranscriptDiff`, `ApprovalPromptDto`), plus
    `scope: DiffScope` (`TeamBranch | PeerWorktree(peer_id)`) on `DiffLoaded` and `RequestDiff`. On lazy `1 -> N`
    promotion, single-agent state seamlessly maps to `peer_id = "A1"`, preserving `A1`'s active `Ticket` and preview
    buffer.
  - `SessionLoaded` gains `peer_replays: Vec<(String, Vec<Record>)>`, optional `team_snapshot: Option<TeamSnapshotDto>`,
    and initial `team_feed: Vec<TeamFeedItemDto>` so `--resume` and `SwitchSession` after `kill -9` restore history and
    `RunStatus::Unknown` across all peers `A1..AN`.
  - `TeamSnapshot(TeamSnapshotDto)` — full team state aligned 1:1 with [docs/team.md](team.md):
    - peers: `peer_id`, `TeamState` (`Pending | Active | Idle(Stop) | Waiting { rem_s: Option<u64>,
      timer_suspended: bool } | Paused | Retired | Failed(String)`), active core `Phase` (`Asking | Running(label) |
      Ready`), `tier (rw/ro)`, `workspace (shared/isolated)`, `dirty: bool`, `open_claims`, `cost_usd: Option<f64>`;
    - counters and caps: `active_members`, `max_active_members`, `total_members`, `max_total_members`, `fifo_queued`,
      `team_cost_usd: Option<f64>`, `team_budget_usd`, `team_turns_used`, `team_max_turns`,
      `team_deadline_rem_s: Option<u64>`, `run_paused: bool`, `team_branch: Option<String>` (`None` in `shared` mode).
  - `TeamFeed(TeamFeedItemDto)` — chronological markers (`recruit`, `send`, `board`, `submit`, `sync`, `retire`,
    `resumed`, `failed`, `deadlock_wake`, `paused`).
  - `BoardSnapshot(BoardSnapshotDto)` — active `claim`s (`scope`, `owner`, `owner_state: active|idle|paused`,
    `overlap: bool`) and `note`s (`author`, `tier`, `rev`, optional WAL edit history).
  - Extend `ApprovalPromptDto` with `peer_id` and request payload:
    - `Bash { command }`
    - `Recruit { mode: Fork | Fresh, workspace, tier, handoff }`
    - `Submit { snapshot_oid, title, diff_summary, truncated }`
    (all broker requests bind to `(peer_id, ticket)` and `approval_id`).

### 2.3. Outbound `UiAction` Stream (Strictly Staged)

- **Stage `v0.7.0`:**
  - `SubmitText { text: String }` — sends a `human: true` message; while busy, commits immediately via `Input::User`
    into `kalita_core::State.inbox` (Section 5.1).
  - `Interrupt` (`Esc`) — cancels the current step/command.
  - `Approve { approval_id, decision: AllowOnce | Deny }` — answers a `manual` request.
  - `TrustDecision(TrustOnce | TrustPersist | Abort)` — answers unfamiliar `.kalita/`.
  - `Suspend` — synchronous suspend request (`Ctrl+Z`) after TTY teardown.
  - `Quit` — graceful exit.
- **Stage `v0.8.0`:**
  - Extend `Approve` with `AllowRule` (valid only when `allow_rule_preview.is_some()` and explicitly confirmed).
  - `RequestDiff { path }` / `RequestOutputFile { out_path, offset }` / `RequestSessions`.
  - `OpenEditor { target: Composer { draft } | Transcript }` — synchronous external `$EDITOR` handoff (`Transcript` is
    legal only in `Phase::Idle`; rejected with a factual hint while `Asking`/`Running`).
  - `EditContext(ContextEditAction)` — structured `Input::Edit` (turn rewind, output unload; `Phase::Idle` only).
  - `UpdateLimits(LimitsPatchDto)` — adjusts single-agent limits (`turns: Option<u32>`, `cost: Option<f64>`,
    `timeout_s: Option<u32>`); the host enforces finite positive bounds (`is_finite() && > 0`) and never exceeds user
    config ceilings.
  - `SwitchSession(session_id)` — switches sessions (requires settling/confirming active runs; `session.lock`/
    `team.lock` contention, untrusted `.kalita/`, and `v1 -> v2` upgrade errors surface via `Event::Problem`).
- **Stage `v0.9.0`:**
  - `RequestConfig` (`/config`, allowed mid-turn) and `SaveConfig(ConfigPatchDto)` — validates and atomically writes
    the default user config (`0700`/`0600` temp + `renameat` + `fsync`, verifying parent dir and any existing target
    via `O_NOFOLLOW`, ignoring `.kalita/config.toml`, storing only `key_env` names or `None` for local loopback
    endpoints, never raw API keys). Aborting first-run `OnboardingPrompt` via `Esc`/`Ctrl+C` exits cleanly without
    creating or modifying any file; in-session `/config` dismisses the overlay.
  - `NewSession` (`/new`, `/clear`) and `ForkSession` (`/fork`, cloning settled host-validated `journal.jsonl` +
    `O_NOFOLLOW`/`S_ISREG` `work/out/` into fresh `0600` files + `Record::Open { parent: Some(..) }`) — `Phase::Idle`
    only; `RenameSession { title }` (`/rename`, single-line sanitized sidecar metadata, allowed mid-turn).
  - `RequestModels`, `SwitchModel { endpoint, model }` (`/model`, same-format switching via `Record::Open` + host
    `Endpoint` swap, `Phase::Idle` only; cross-format `portable()` deferred to `v2.0.0`'s `Record::Seed`),
    `SetMode(UiMode)` (`kalita-tui`-owned flat DTO for `/mode`, allowed mid-turn within `.kalita/config.toml` tightening
    bounds and never auto-approving already-pending `ApprovalRequested` cards), and `RequestContextReport` (`/cost`,
    `/context`, allowed mid-turn).
  - `RequestPathCandidates { query }` (`@path`, gated on repo trust), `RunLocalCommand { command }` (`! <cmd>`,
    `Phase::Idle` only, max 1 active local command at a time, bypassing `manual` since operator-typed, running with
    `BashRunner` invariants and `key_env` scrubbing without `active_pgids`/agent broker socket injection or `work/out/`
    writes), `CancelLocalCommand { id }` (`Esc` cancels active local command), and `RequestSkills` /
    `InvokeSkill { namespace, name, args }` (`/skill`, attaches `SKILL.md` as an untrusted `human: false` note via
    `Input::UserWithNote` — runs immediately in `Idle` or queues into `State.inbox` when busy, never auto-executing
    helper scripts on the host).
- **Stage `v2.0.0`:**
  - Per-peer routing: `SubmitText { target_peer: Option<String>, text }` (excludes `Pending`, `Retired`, `Failed`),
    `scope: DiffScope` on `RequestDiff`, `peer_id` on `RequestOutputFile`, `OpenEditor`, `EditContext`.
  - `RequestBoard { include_history: bool }`.
  - `ResumePeer(peer_id)` — explicit resume for `Paused` or recoverable `Idle { Limit | Truncated | Refused }` peers.
  - `ResumeRun` — explicit `RunPaused` -> `RunResumed` transition in `team.jsonl`, unpausing suspended `Waiting` timers
    after `Esc` or crash recovery.
  - Extend `LimitsPatchDto` with team caps (`team_budget_usd`, `team_max_turns`, `team_deadline_s`) within user config
    policy.

## 3. Stack, Dependencies, and Module Layout

Choices obey [deny.toml](../deny.toml) (`all-features = true`, licenses `Apache-2.0`/`MIT`/`Unicode-3.0`/`Zlib`,
`multiple-versions = "deny"`), `forbid(unsafe_code)`, and a lean build graph. Every new crate must pass
`cargo deny check` with `default-features = false`:

| Role | Choice | Why (and what was rejected) |
|---|---|---|
| Render engine | `ratatui` (`default-features = false`, `crossterm` feature) | Double-buffered TTY diffing, `TestBackend`, borderless rendering. Uses `ratatui::crossterm` re-export to keep one `crossterm` version. Rejected `cursive` and `iocraft`. |
| Terminal I/O | `crossterm` (via `ratatui::crossterm`) | Raw mode, Alternate Screen, `BracketedPaste`, Kitty keyboard flags, `Resize` on Linux/macOS. |
| Signals & POSIX PTY | `rustix` (`default-features = false`, features `process`, `termios`, `event`, `pipe`; `pty` in `dev-dependencies`) + `signal-hook` | Safe-Rust `SIGTSTP`/`SIGCONT`/`SIGTERM`/`SIGHUP`, `poll` for `tty_reader`, and Linux/macOS PTY tests. Rejected `portable-pty` because it pulls `serial2` (`BSD-2-Clause`, denied by `deny.toml`) and Windows transitives (`winapi`/`bitflags` 1.x). |
| Width & graphemes | `unicode-width` (`^0.2`), `unicode-segmentation` | Exact line wrapping and grapheme-cluster cursor editing (Cyrillic, CJK, ZWJ emoji). |
| Multiline composer | Custom `composer` module | Rejected `tui-textarea` due to frequent `ratatui` version skew (`multiple-versions = "deny"`) and full control over Cyrillic shortcuts, paste chips, and graphemes. |
| Markdown & diff | `pulldown-cmark` (`default-features = false`) + custom unified diff | Minimal safe-Rust parser without `html`. Rejected `syntect` and `tree-sitter` (heavy compile/binary footprint). |
| Virtual terminal | `vt100` (`>= 0.16`, `dev-dependencies` only, `unicode-width ^0.2`) | Deterministic PTY screen-buffer assertions in tests; verified via `cargo deny check`. |

### Event Loop Architecture and True 0 FPS Idle

`kalita-tui` uses no `tokio` or async runtime. To guarantee **true 0 FPS and 0% CPU in `Idle`** without delaying
incoming `UiEvent`s (and without stdin races during `$EDITOR`/`Ctrl+Z`), the loop uses two threads:

1. **Dedicated parkable TTY reader (`tty_reader`)**: waits via `rustix::event::poll` on `[tty_fd, wake_pipe_rd]` (0%
   CPU while idle) and drains non-blocking `crossterm` events only when `tty_fd` is ready, forwarding into a unified
   `LoopMsg::{Input, Ui, Signal}` channel. Writing a byte to `wake_pipe_wr` wakes `poll` immediately (including on
   external `SIGTSTP`), parking the reader and acknowledging stdin release before `$EDITOR` or suspend.
2. **Main UI thread**:
   - when calm in `Idle` (no spinners, timers, or pending coalesced frames), blocks in `rx.recv()` -> 0 FPS;
   - during streaming, spinners, or frame coalescing, uses `rx.recv_timeout(frame_budget)` at 30–60 FPS;
   - during `Waiting` countdowns, uses `rx.recv_timeout(1s)`.

### Shared Sanitizer Ownership and `<= 500`-Line Modules

- **Shared pure sanitizer (`v0.5.0+`):** headless CLI (`v0.5.0`), `kalita mem graph` (`v0.6.0`), and `kalita-tui`
  (`v0.7.0`) all need the same pure ECMA-48/BiDi sanitizer, while outer crates may not depend on each other (Doctrine
  #16). A small pure `kalita_core::sanitize` module (zero I/O, zero new deps, 100% line coverage) lands in `v0.5.0` and
  is shared by all three; `kalita-tui` builds only its `ratatui` SGR->`Style` adapter on top.
- **Staged `crates/kalita-tui/src/` layout** (each source file `<= 500` lines including tests per
  [CONTRIBUTING.md](../CONTRIBUTING.md)):
  - `v0.7.0`: `lib.rs`, `events.rs`, `terminal.rs`, `sgr.rs`, `composer.rs`, `markdown.rs`, `state/` (`mod.rs`,
    `stream.rs`, `approval.rs`), `render/` (`mod.rs`, `stream.rs`, `status.rs`, `composer.rs`).
  - `v0.8.0`: adds `overlay/` (`mod.rs`, `palette.rs`, `diff.rs`, `inspector.rs`).
  - `v0.9.0`: extends `overlay/` with `onboarding.rs`, `completion.rs`, and `help.rs` (plus `notify.rs`).
  - `v2.0.0`: adds `team/` (`mod.rs`, `state.rs`, `strip.rs`, `overlay.rs`).

## 4. Visual Language, Readability, and Polish

### 4.1. Semantic ANSI-16 Palette

By default, only the terminal's ANSI-16 palette on `Color::Reset` is used so light, dark, Solarized Light, and
transparent terminals stay readable. Secondary text uses **`Color::Reset` + `Modifier::DIM`** rather than
`Color::DarkGray` (which disappears on Solarized Light and some macOS Terminal.app light themes):

| Semantics | ANSI-16 color / modifier | Usage |
|---|---|---|
| Primary text | `Reset` | Assistant replies, diff/code bodies |
| Human input | `Cyan` + `Bold` (`❯` / `▎`) | `human: true` turns, active focus |
| Non-human notices (`human: false`) | `Reset` + `Dim` + `[team]`/`[memory]`/`[harness]` | Never confused with human turns |
| Success & cache | `Green` | `RunStatus::Ok`, diff `+` lines, healthy KV cache, active peer |
| Attention & waiting | `Yellow` | `MANUAL`, `Waiting`, `Paused`, `[stale]`, `State.missed`, `Event::Problem` |
| Error & danger | `Red` | `Error`/`Denied`, diff `-` lines, `Failed`, `Stop::Crash`/`Fault`/`Overflow` |
| Coordination & memory | `Magenta` | `Unload`, `Record::Edit`, `Record::Revert`, board `claim`, `1 -> N` |
| Secondary metadata | `Reset` + `Dim` | Timestamps, tokens, collapsed commands, thin `─` rules |

*Optional tint:* when `COLORTERM=truecolor|24bit` and `tui.subtle_tint = true`, a gentle background tint may style diff
lines and the composer; full legibility must hold in plain ANSI-16 and under `NO_COLOR`.

All status icons use **deterministic fixed widths** (avoiding ambiguous 1-vs-2-cell glyphs such as `⚡` or `⏸`) so
single-line bars never drift across terminals.

### 4.2. Rendering `kalita-core` Events and Stream Blocks

Every `kalita-core` event and variant has an explicit presentation:

- **Assistant streaming and retries (`Live`):**
  - `Live(ticket, Live::Text(s))` appends only when `ticket` matches the active `Phase::Asking(ticket)` (stale tickets
    are dropped).
  - `Live(ticket, Live::Reset)` clears uncommitted streaming text for that ticket on provider retry (preventing
    duplicated output) and shows a subtle `↻ retry` marker.
- **`bash` blocks (`Record::Begin` / `CommandOutput` / `Record::End`):**
  - *Running (`Phase::Running`)*: braille spinner + `label` (or first command line) + elapsed timer + last
    `min(6, viewport_rows / 3)` output lines with a left `│` gutter.
  - *Finished (`Record::End { status }` + optional `CommandFinished`)*:
    - `RunStatus::Ok`: collapses to 1 line: `✓ cargo test -p kalita-core · 1.8s · 64L` (or `✓ cargo test -p kalita-core`
      on `--resume` journal replay without `CommandFinished`).
    - `RunStatus::Error` / `Denied`: stays expanded (up to `min(12, viewport_rows / 2)` trailing lines) with a red `✗`
      and status tag (`error` / `timeout` / `output limit` / `denied`).
    - `RunStatus::Interrupted`: collapsed line with yellow `⊘ interrupted`.
    - `RunStatus::NotRun`: dimmed line `· not run` (skipped calls after interrupt/stop).
    - `RunStatus::Unknown` (after `kill -9`, Doctrine #10): yellow/red `? unknown (crash — not rerun)`.
  - Inline shortcut hints (`[Ctrl+X: browse]`) appear only on the selected or most recent block, never repeated on
    every row.
- **Memory edits, cache, and problems:**
  - `Event::Unload { plan, applied }`: `↳ unload: -14.2k tok (~$0.03)` + `(applied)` or `(dry-run)`.
  - `Record::Edit` (`v0.8.0` `TranscriptDiff`): `↳ transcript [model|plan|operator]: -2 / +1 items` (with yellow
    `[! role: user]` warning if `user` items were touched).
  - `Record::Revert`: yellow `↺ transcript edit reverted by provider`.
  - `Event::Problem(msg)`: visible sanitized yellow block `! <msg>` (including unexpected `State.missed` cache misses).
  - `Record::User { human: false }` from `kalita-memory`: collapsed `[memory] 3 nodes attached (1 stale)`.
  - `Record::Stop { why, detail }`: silent for `Done` and `v2.0.0` `Parked`; clear status line with `detail` for
    `Truncated`, `Refused`, `Interrupted`, `Limit`, `Overflow`, `Fault`, `Crash`.
- **Prose wrap width:** on wide terminals (`width > 110`), prose wraps softly at `tui.max_prose_width` (~100), while
  code blocks, tables, `bash` output, and unified diffs use the full width.
- **DEC 2026:** every frame (`CSI ? 2026 h` + `ratatui` diff + `CSI ? 2026 l`) flushes in one buffered `write_all`.

### 4.3. Primary Screen Layout (`N = 1`, width >= 80)

```text
❯ Fix runner teardown timeout and run tests

  Checking SIGTERM -> SIGKILL handling in crates/kalita-host/src/runner.rs.

  ✓ rg -n "SIGTERM" crates/kalita-host · 0.1s · 14L
  ✓ cargo test -p kalita-host · 2.4s · 48L
  ↳ [memory] 2 nodes attached (0 stale)
  ↳ unload: -8.4k tok (~$0.02, applied)

  Updated process-group wait before SIGKILL and added a regression test for a
  lingering child holding an open pipe. All 48 tests passed.
───────────────────────────────────────────────────────────────────────────────
AUTO · Idle · $0.19/$5.00 · 4/40t · ctx 34k/200k (17%) · c:94% · Δ 2 (+38 -11) · claude · main
❯ _
```

*(The `Δ 2 (+38 -11)` segment arrives in `v0.8.0` and hides outside git repos; when endpoint pricing is unknown
`Usage.cost == None`, spend displays as `$—` — never `$0.00`.)*

### 4.4. Priority-Truncated Status Bar and Small-Pane Degradation

The status bar is always 1 row. Segments order strictly `P0 -> P4` left to right and drop strictly right to left —
**`AUTO`/`MANUAL` and active phase never vanish**:

| Priority | Single-agent (`N = 1`) | Team (`N > 1`, `v2.0.0`) |
|---|---|---|
| **P0** (always) | `AUTO`/`MANUAL` (`[!N]`) · `Phase` (`Idle`/`Ask`/`Run 12s`) | `AUTO`/`MANUAL` (`[!N]`) · `A2` · `Phase` |
| **P1** | `$0.19/$5 · 4/40t` (or `$— · 4/40t`) + `[miss!]` if `State.missed > 0` | `team 3/4 · total 5/16 · $1.18/$5` (or `$—`) |
| **P2** | `ctx 17% · c:94%` | `ctx 17% · c:94%` |
| **P3** (`v0.8.0+`) | `Δ 2 (+38 -11)` (git repos only) | `Δ 4 (+128 -31)` (git repos only) |
| **P4** (dropped first) | `claude · main` (`branch` optional) | `claude · kalita/team-...` (optional) |

Example at 58 columns (`N = 1` and `N > 1`):

```text
MANUAL [!1] · Run 12s · $0.19/$5 · 4/40t · ctx 17% · c:94%
AUTO · A2 Run 8s · team 3/4 · total 5/16 · $1.18/$5.00
```

**Small-pane degradation (`height < 20` or `width < 40`):**

- When `height < 20`: decorative `─` separator lines are omitted, composer height clamps to
  `1..=max(1, min(8, height * 30 / 100))`, live/error `bash` previews cap to remaining stream rows, and the diff overlay
  (`Alt+D` / `F3`) switches from split view to single-pane (`Tab`: file list <-> diff).
- Below minimum viable size (`width < 24` or `height < 6`): never panics or corrupts frames — renders a single status
  line (`AUTO · Run · window too small`) with `Esc` and `Ctrl+C` active.

## 5. Ergonomics, Input, Focus Modes, and Keymap

### 5.1. Multiline Composer and Message Queueing

- **Submit and newlines:** `Enter` submits; `Shift+Enter` (when Kitty keyboard flags are active) plus portable
  `Alt+Enter` / `Ctrl+J` insert newlines everywhere (including `tmux` and SSH).
- **Message queue (`[queued: N]`):** submitting while `Asking`/`Running` dispatches `UiAction::SubmitText` and commits
  immediately via `Input::User { human: true }` into `kalita_core::State.inbox` (preserving `kill -9` durability and
  `has_human_inbox` `Esc` semantics from [docs/team.md](team.md)). A line above the composer shows `[queued: 1]` and a
  preview of the latest queued message.
- **Bracketed Paste (`CSI ? 2004 h`):** paste never triggers `Enter`, enforces a `<= 1 MB` cap, passes through the
  sanitizer (stripping ESC/C0/C1/BiDi, normalizing `\r\n`/`\r` -> `\n`), and is **completely ignored** on `Approval`
  and `TrustPrompt` screens (defense against `\x1b[201~` pastejacking). Inside `OnboardingPrompt`/`/config`, paste is
  single-line sanitized into the focused text field and never auto-submits. Pasted text and folded `[pasted N lines]`
  chips **never** trigger `/` commands, `@path` lookups, or `! <cmd>` execution. Large pastes (`> 12` lines or
  `> 1 KB`) fold into an inline chip `[pasted 64 lines]` that can be expanded (`Enter` on the focused chip, `Alt+E`, or
  via `$EDITOR` with `Ctrl+G`) or deleted with a single `Backspace`.
- **Slash commands, `@path`, and `! <cmd>` (`v0.8.0` / `v0.9.0`):**
  - `/` at column 0 of line 1 opens unified command completion/palette supporting inline arguments (`/config`, `/new`,
    `/clear`, `/resume`, `/rename <title>`, `/fork`, `/model`, `/mode`, `/cost`, `/context`, `/rewind`, `/unload`,
    `/skill <ns>:<name> [args]`, `/diff`, `/mouse`, `/copy`, `/help`, `/quit`); unknown `/...` shows a factual hint
    instead of submitting to the model, and a leading space or `//` sends literal `/` text.
  - `@path` triggers strictly at start-of-input or after whitespace (`(^|\s)@`, never mid-word like `foo@bar.com`) once
    repo trust is settled; `Tab` or `Enter` inserts only the normalized relative path token (while the popup is open,
    `Tab` completes `@path` instead of `v2.0.0` peer cycling, and `Esc` closes the popup without interrupting a turn).
  - `! <cmd>` (or `!<cmd>`) triggers strictly on line 1 at column 0 in `Phase::Idle` (empty `!` is ignored; a leading
    space sends literal `!`); at most one local command runs at a time, with `P0` status `Local` and `Esc` sending
    `CancelLocalCommand { id }`.
- **Editing and history:** standard readline bindings work in the composer without conflict (`Ctrl+A`/`Ctrl+E`,
  `Ctrl+U`/`Ctrl+K`, `Ctrl+W`, `Home`/`End`, `Alt+←/→`) strictly by grapheme cluster. `↑`/`↓` on the first/last line
  navigate prompt history derived from in-memory session state and `journal.jsonl` (no separate plaintext history file
  on disk).
- **Cyrillic layout support (ЙЦУКЕН -> QWERTY):** physical-key normalization applies to all `Ctrl+`/`Alt+` chords
  **and** all single-key navigation/confirm bindings in modal screens (Stream Browse, `Approval`, `Roster`/`Feed`/
  `Board`, `Diff`, `OnboardingPrompt`/`/config`, `/model`, `/skill`, `/help`), while leaving free-text fields untouched.
  `OnboardingPrompt`/`/config` and `/cost`/`/context` support scrollable narrow/short panes (`40..=60` cols,
  `height < 20`) and `NO_COLOR` non-color markers (`[ok]`/`[missing]` + `Bold`/`Underline`). `Ctrl+P` (`Ctrl+З`) works
  regardless of keyboard layout.

### 5.2. Synchronous `$EDITOR` Handoff (Security and TTY)

Triggered via `Ctrl+G` (composer draft) or `/edit transcript` (`Phase::Idle` only, `v0.8.0`):

1. `kalita-tui` parks `tty_reader`, runs the full TTY teardown (Section 8.2), and sends `UiAction::OpenEditor`.
2. The orchestrator resolves `$EDITOR`/`$VISUAL` strictly from host env or user config `~/.config/kalita/` (never
   `.kalita/config.toml`), scrubs `key_env` (Doctrine #13), creates a temporary file in a private `0700` dir using
   `O_CREAT | O_EXCL | O_NOFOLLOW` with mode `0600`, and invokes the editor **directly via `argv`** (no `sh -c`
   interpolation).
3. On editor exit, the host reads back via `openat(O_NOFOLLOW)` + `fstat(S_ISREG)` with a size cap, unlinks the temp
   file, validates JSON (for `transcript.json`), and emits `UiEvent::EditorFinished`.
4. `kalita-tui` restores active TTY modes, re-arms the teardown `AtomicBool`, re-queries dimensions, calls
   `terminal.clear()`, and unparks `tty_reader`.

### 5.3. Non-Stealing `manual` Approval Queue

Operator safety in `manual`/`ask` mode (Doctrine #13, `v0.7.0` base, `v0.8.0` rules, `v2.0.0` teams):

- **Never auto-arms `y`/`a`:** arriving `ApprovalRequested` events **never steal keyboard focus** — even when the
  composer is empty (preventing an operator starting a prompt with `y`/`a` from blindly approving a command). A compact
  yellow banner appears above the status bar (truncated on narrow panes):
  `[APPROVAL 1/2] A2(rw): bash "rm -rf build/" · Ctrl+R review`
- **Queue-swap protection:** whenever `ApprovalResolved` removes the currently viewed card (timeout/cancel/exit) and
  shifts to the next card — or when switching cards via `←`/`→` — any active `AllowRule` second-step `Enter`
  confirmation is **immediately cancelled**, and `y`/`a`/`n` disarm for a 400 ms guard window with a header redraw so a
  timed keystroke cannot approve a different `(peer_id, ticket)`.
- **Reviewing and deciding (after explicit `Ctrl+R`):**
  - Displays the full command / `recruit` payload / `submit` diff with **visible escaping** of all control, BiDi, and
    invisible characters (Section 8.1), vertical scrolling, and explicit truncation markers.
  - `y` (`н`) -> `AllowOnce`;
  - `a` (`ф`, `v0.8.0+`) -> `AllowRule` (only when `allow_rule_preview` is `Some`: displays the exact pattern and
    `~/.config/kalita/` target path and requires a second explicit `Enter` confirmation);
  - `n` (`т`) -> `Deny` (`Exit::Denied` for `bash`, broker RPC refusal for `recruit`/`submit`);
  - `Esc` -> **collapses the card back to the pending banner** without denying so the operator can inspect the stream
    or diff first;
  - `←`/`→` -> cycle pending approvals.
- **Strict `AllowRule` boundary:** persisted **exclusively** to user config `~/.config/kalita/` (`0600`, never
  `.kalita/config.toml`), never weakens `deny` rules or `ro` mode, and is **forbidden** (`allow_rule_preview = None`)
  for `recruit`/`submit` and any shell command containing metacharacters, chaining, substitution, redirection, newlines,
  env overrides, or shell wrappers (`;`, `&&`, `||`, `|`, `$(`, `` ` ``, `>`, `<`, `\n`, `VAR=... cmd`, `sh -c`,
  `eval`).

### 5.4. Scrolling, Stream Browse Mode, Mouse, and `OSC 52`

- **Two explicit focus modes:**
  1. **Composer (default):** text entry, readline editing, `PgUp`/`PgDn` scroll the stream without leaving input.
  2. **Stream Browse Mode (`Ctrl+X` / exit via `Esc` or `i`):** focuses individual stream blocks (command, reply,
     `[memory]`, `transcript` diff) with `j`/`k`, `u`/`d`, `g`/`G`, `e` expand/collapse, `o` open `work/out/` or diff,
     `y` copy block.
- **Smart auto-scroll:** sticks to bottom while at the tail; any upward scroll unsticks and shows `↓ new output`,
  re-sticking on reaching the bottom.
- **Mouse and `OSC 52`:**
  - Defaults to `mouse_capture = true` (wheel scroll and clicking blocks/peers); native terminal selection works via
    `Shift+drag` (Linux/`tmux`) or `Option+drag`/`Fn+drag` (macOS). Toggled live with **`F2`** (or `/mouse`).
  - Outbound `OSC 52` (`Ctrl+Y` / `y` in Stream Browse / `/copy`) is strictly **write-only** (never emits `OSC 52;c;?`
    read queries), copies only sanitized and (`v0.10.0+`) secret-redacted text, enforces a `<= 64 KB` cap (wrapping in
    DCS passthrough under `tmux` and emitting a status notice on truncation or macOS Terminal.app), and can be disabled
    via user config `tui.osc52 = false`.
  - **Completion and `manual`-wait alerts (`v0.9.0+`, `tui.notify` = `"off" | "bell" | "osc9"`):** defaults to `"off"`.
    When `"osc9"`, emits **only fixed static ASCII payloads** (e.g. `Kalita: ready` / `Kalita: approval required` —
    zero untrusted repo, branch, title, command, or model interpolation, and never `OSC 9;4;...` progress sequences),
    terminated with BEL and wrapped in `tmux` DCS passthrough (`\x1bPtmux;\x1b\x1b]9;...\x07\x1b\\`). Suppressed in
    headless/`TERM=dumb` mode, during `SessionLoaded` journal replay, on operator `Esc` (`Stop::Interrupted`), and on
    turns shorter than `notify_after_s` (unless `notify_after_s == 0`; `manual` bursts coalesce on `0 -> 1` queue
    transitions and reset the unattended turn timer on operator approval interaction; `! <cmd>` does not trigger
    `notify`).

### 5.5. Conflict-Free Keymap

| Shortcut (QWERTY / ЙЦУКЕН) | Scope | Action |
|---|---|---|
| `Enter` / `Shift+Enter` (`Alt+Enter`, `Ctrl+J`) | Composer | Submit (queues into `State.inbox` when busy) / newline |
| `Ctrl+A`/`E`/`U`/`K`/`W`, `Home`/`End`, `Alt+←/→` | Composer | Standard grapheme-cluster readline editing (no collisions) |
| `PgUp` / `PgDn` | Everywhere | Page-scroll primary stream |
| `Ctrl+X` (`Ctrl+Ч`) | Global | Toggle **Stream Browse Mode** (`j/k/u/d/g/G/e/o/y`) |
| `Ctrl+P` (`Ctrl+З`) or `/` (line 1 col 0) | Global (`v0.8.0+`) | Command palette / slash commands (`v0.8.0`: sessions, limits, rewind, `work/out`, `/diff`, `/mouse`, `/copy`; `v0.9.0`: `/config`, `/new`, `/clear`, `/resume`, `/rename`, `/fork`, `/model`, `/mode`, `/cost`, `/context`, `/unload`, `/skill`, `/help`, `/quit`) |
| `@` (start or after whitespace) / `! <cmd>` (line 1 col 0) | Composer (`v0.9.0+`) | Fuzzy `@path` file autocomplete / `Phase::Idle` local shell passthrough |
| `Ctrl+R` (`Ctrl+К`) | Global | Open `manual` approval queue |
| `Ctrl+O` (`Ctrl+Щ`) | Global (`v0.8.0+`) | Inspect `work/out/` and `transcript.json` diffs |
| `Alt+D` or `F3` (or `/diff`) | Global (`v0.8.0+`) | Changed files and unified diff overlay |
| `Ctrl+G` (`Ctrl+П`) | Composer (`v0.8.0+`) | Edit draft in `$EDITOR` |
| `Ctrl+Y` (`Ctrl+Н`) | Global | Copy last reply / selected block (`OSC 52`) |
| `Ctrl+T` (`Ctrl+Е`) / `Tab` / `Shift+Tab` | `N > 1` (`v2.0.0`) | Team overlay (Roster/Feed/Board) / cycle peers (plus `Alt+1..9`) |
| `F2` (or `/mouse`) | Global | Toggle `mouse_capture` (never `Ctrl+M`!) |
| `Ctrl+L` (`Ctrl+Д`) | Global | Force full redraw (`terminal.clear()`) |
| `Esc` | Contextual | Close overlay / collapse `manual` card / interrupt step (`N > 1`: 500 ms post-overlay grace or double-`Esc` to halt team) |
| `Ctrl+C` (x2 in 2 s) / `Ctrl+Z` (`Ctrl+Я`) | Global | Single clears non-empty composer or shows `Press Ctrl+C again to exit` / `Suspend` |

## 6. Agent Team Monitoring (`1 -> N -> 1`, `v2.0.0`)

Follows [docs/team.md](team.md): teams grow seamlessly from `A1` with no separate swarm mode and collapse back cleanly.

### 6.1. Peer Strip and Focus View

When `N > 1`, a borderless 1-line adaptive peer strip appears at the top of the screen:

```text
[A1 ●]  A2*◐  A3 ◷42s  A4!||  ✓×2   │  Ctrl+T: team  Tab: peer
───────────────────────────────────────────────────────────────────────────────
  [team] A1 recruited A2 (fork, isolated) — "implement parser tests"
  [team] A2 -> A1: "parser tests green, submitted to kalita/team-01J9"
```

- **Fixed-width `TeamState` icons (no ambiguous 1-vs-2 glyphs) and modifiers:**
  - `TeamState`: `.` `Pending`, `●` `Active` (detailed by core `Phase` `◐` `Asking` / `▸` `Running`), `○` `Idle`, `◷`
    `Waiting` (with optional `42s` when `--timeout` is set and timer is not suspended), `||` `Paused` (deterministic
    2-column ASCII), `✓` `Retired`, `✗` `Failed`.
  - Modifiers: `*` — dirty `isolated` worktree; `!` — pending `manual` approval or `Paused`/`Limit`/`Crash`.
- **Overflow handling (`N = 10..16`):**
  1. Below 90 columns, the right-hand legend hides.
  2. Terminal `Retired` peers fold into `✓×N`.
  3. The focused peer and attention-needing peers (`!` — `Approval` or `Paused`) stay pinned; remaining peers window
     horizontally around the focused peer with `<+K` / `+M>` indicators.
- **Per-peer isolation and throttling:** each peer preserves its own scroll anchor and composer draft. `Enter` targets
  the selected non-terminal, non-`Pending` peer (or opens a new session when all peers are `Retired`/`Failed`).
  Background peers batch status updates every 250 ms with bounded ring buffers.

### 6.2. Team Overlay (`Ctrl+T`): Three Tabs

One toggleable overlay (`1` Roster · `2` Feed · `3` Board), dismissed with `Esc`:

1. **Roster:** peer table (`id`, `TeamState`, `Phase`/command, `rw`/`ro`, `shared`/`isolated` + `dirty`, `open_claims`,
   spend `$` or `$—`), FIFO queue (`queued: 1/4`), and team caps (`team_turns_used/max`, `team_budget_usd`,
   `team_deadline_rem_s`). Keys: `Enter` focuses peer stream; `r` (`к`) triggers `ResumePeer` for `Paused` and
   recoverable `Idle { Limit | Truncated | Refused }`; `R` triggers `ResumeRun` when `run_paused = true`.
2. **Feed:** chronological team coordination stream (`recruit`, `claim`, `send`, `submit`, `sync`, `resumed`, `retire`,
   `failed`, `deadlock_wake`, `paused`).
3. **Board:** active `claim`s (`scope`, `owner`, `owner_state`, yellow `[overlap]`) and `note`s (`author(rw|ro)`,
   `rev=N`). Key `h` (`р`) toggles WAL edit history.

## 7. Changed Files, `transcript.json`, and `work/out/` Inspection (`v0.8.0+`)

### 7.1. Changed Files and Unified Diff (`Alt+D` / `F3` / `/diff`)

- **Defensive host collection:** recomputed strictly after `End` (and `submit`/`sync` in `v2.0.0`), only inside git
  repositories. Every host `git` call must:
  - scrub `key_env` and set `GIT_TERMINAL_PROMPT=0`;
  - pass `--no-pager -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.sshCommand=false -c
    protocol.ext.allow=never -c gc.auto=0 --no-ext-diff --no-textconv`, neutralize `diff.*`/`merge.*`, use filter-free
    plumbing (or explicit `filter.<name>.clean` neutralization on untrusted repos), and separate paths with `--`;
  - unconditionally exclude `.kalita/` and respect `.gitignore` + `<commondir>/info/exclude` (keeping ignored `.env`
    secrets out of UI/clipboard);
  - read untracked files (including nested paths) via component-by-component `openat(..., O_DIRECTORY | O_NOFOLLOW)`
    plus final `openat(O_NOFOLLOW | O_NONBLOCK)` + `fstat(S_ISREG)` with a size cap;
  - run inside a killable process group with timeout and output byte caps;
  - allowlist `RequestDiff` paths against the current `ChangedFilesDto` and redact secrets (`v0.10.0+`).
- **Layout:** split view (`width >= 90`) with file list on the left and unified diff on the right; single-pane `Tab`
  toggle on narrow/short panes. In `v2.0.0` (`isolated`), files group under `kalita/team-<run>` vs peer `worktree`s
  (marking `unsubmitted` files and open `claim`s).

### 7.2. `transcript.json` and `work/out/` Inspector (`Ctrl+O`)

- **`transcript.json` diffs (`v0.8.0`):** `TranscriptDiffDto` surfaces edit origin (`Model` / `Plan` / `Operator`),
  affected message roles (`user`/`assistant`/`tool`, highlighting `user` edits), and a bounded diff with visible
  escaping and secret redaction (`v0.10.0+`).
- **Safe `work/out/` reads:** `RequestOutputFile { out_path, offset }` accepts **only** single-component filenames
  recorded in `Record::Begin { out }` for the active session (or `peer_id` in `v2.0.0`), opens via
  `openat(work_out_dirfd, name, O_NOFOLLOW | O_RDONLY | O_NONBLOCK)` + `fstat(S_ISREG)`, reads a bounded page from
  `offset`, and applies secret redaction (`v0.10.0+`) and strict sanitization.

## 8. Terminal Security, Resilience, and Performance

*Threat-model boundary (Doctrine #12):* Kalita assumes external machine isolation (dedicated PC, VM, or container).
Terminal sanitization, the `manual` queue, and `ro` indicators are operator and UI guardrails, not an embedded OS
sandbox.

### 8.1. Stateful ECMA-48 and BiDi Sanitizer

All external text passes through a deterministic **stateful ECMA-48 automaton** (one instance per `CommandOutput`,
`LocalCommandOutput`, and `Live` stream, with a `<= 256`-byte pending-sequence cap so sequences like `\x1b]52;...` split
across chunk boundaries can neither bypass filtering nor grow memory unboundedly).

Filtered classes: 7-bit `ESC` (`CSI`, `OSC` including `OSC 52`/`OSC 8`/`OSC 0,2`, `DCS`, `APC`, `PM`, `SOS`, plus
2-byte/nF `ESC` such as `ESC c`, `ESC ( 0`, `ESC 7`/`8`), 8-bit `C1` (`0x80..=0x9F`, including `0x90`, `0x98`, `0x9B`,
`0x9D`, `0x9E`, `0x9F`), `C0` (`0x00..=0x1F`), `0x7F` (`DEL`), Unicode BiDi overrides (`U+202A..=U+202E`,
`U+2066..=U+2069`, `U+200E..=U+200F`, `U+061C`), and invisible `Cf`/Tag characters (`U+200B..=U+200D`, `U+FEFF`,
`U+E0000..=U+E007F`).

Four strict modes:

1. **Single-line strict** (`git` paths, `PathCandidates`, `label`, `submit --title`, `board --scope`,
   `Failed(reason)`, session titles, `SkillSummaryDto`, `ModelOptionDto`): also collapses `\n`, `\r`, `\t` to spaces,
   preventing line-forging in headers, tables, and pickers.
2. **Multi-line strict** (Markdown, `board`, `PeerMessage`, `memory`, `OutputFileLoaded`, `Event::Problem`, headless
   `stderr`, and headless `stdout` when `stdout` is a TTY): preserves `\n` and spaces-expanded tabs while stripping all
   forbidden sequences. `pulldown-cmark` rendering **never emits `OSC 8`**.
3. **Visible escaping (WYSIWYG)** (`ApprovalPromptDto`, `TranscriptDiff`, `DiffLoaded`): renders hidden
   ESC/C0/`\r`/`0x7F`/C1/BiDi/Tag characters as explicit tokens (`\x1b`, `\r`, `\u{202E}`) with a `[! hidden chars]`
   warning, eliminating WYSIWYG/TOCTOU mismatches.
4. **`CommandOutput` / `LocalCommandOutput` SGR-to-`Style` parser:** normalizes `\r`/`\r\n` progress overwrites and
   maps only a strict basic SGR allowlist (`0`, `1`, `2`, `30..=37`, `39`, `90..=97`; rejecting `7` inverse, `8`
   conceal, colon sub-params `:`, private markers `?`/`>`, and any compound code containing a disallowed param) into
   typed `ratatui::style::Style` `Span`s with line-end reset. **Zero raw `ESC` bytes ever enter `ratatui::Buffer`.**

Host-side streaming secret redaction (`v0.10.0+`) uses line buffering / tail overlap so secrets split across
`CommandOutput` / `LocalCommandOutput` chunks cannot leak; redaction also applies to `DiffLoaded`, `OutputFileLoaded`,
`TranscriptDiff`, `BoardSnapshot`, `TeamFeed`, and `[memory]` (`Record::User { human: false }`) notes.

### 8.2. Terminal Hygiene, Signals, and Panics

- **Single idempotent TTY teardown** (guarded by an `AtomicBool` re-armed upon `$EDITOR`/`SIGCONT` re-entry, with
  atomic `kitty_enabled` and `mouse_capture` flags; lock-free and ignoring write errors):
  1. `CSI ? 2026 l` (end synchronized block first);
  2. `PopKeyboardEnhancementFlags` **only if** `kitty_enabled == true`;
  3. disable `mouse_capture` (if enabled);
  4. disable Bracketed Paste (`CSI ? 2004 l`);
  5. leave Alternate Screen and show cursor;
  6. `stdout.flush()`;
  7. disable raw mode.
- **Panic hook and signals:** runs the TTY teardown first, then **sanitizes, redacts, and bounds** the panic payload
  before printing to `stderr`. Stack unwinding's `Drop` guard sees the `AtomicBool` already set and skips duplicate
  Kitty pop. `SIGTERM` and `SIGHUP` invoke the same teardown before exit.
- **`Ctrl+Z` (`SIGTSTP`/`SIGCONT`) and `SIGWINCH`:** in raw mode `Ctrl+Z` (`Ctrl+Я`) arrives as a key event, parks
  `tty_reader`, runs TTY teardown, and sends `UiAction::Suspend` (orchestrator raises `SIGTSTP` via `rustix`). On
  `SIGCONT` (`ResumedFromSuspend`), all active modes restore, dimensions re-query, `terminal.clear()` runs, and
  `tty_reader` unparks. `SIGWINCH` coalesces to the next frame tick with lazy height recalculation and
  `(block_id, line_offset)` scroll anchoring.

### 8.3. Memory Caps and Backpressure

- Each command block (agent `bash` and `v0.9.0` `! <cmd>`) holds a bounded preview ring buffer (`<= 256` lines /
  `<= 64 KB`); full agent logs remain in `work/out/` and page on demand.
- Stream layout is virtualized: only visible blocks lay out per frame, with lazy height-cache invalidation on width
  changes.
- The `UiEvent` channel coalesces `CommandOutput`/`LocalCommandOutput`/`Live` bursts without delaying critical events
  (`Saved`, `ApprovalRequested`, `Problem`, `Interrupt`, `SessionLoaded`).

### 8.4. Critical Screens: Onboarding, Unfamiliar Workspace, and `kill -9` Recovery

- **Startup modal precedence (`v0.9.0+`):** `OnboardingPrompt` (missing default user config `NotFound`) ->
  `TrustPrompt` (unfamiliar `.kalita/`, `AGENTS.md`, or project `SKILL.md`) -> active session.
- **First-run `OnboardingPrompt` (`v0.9.0`):** triggered only on `NotFound` for the default user config path in
  interactive TTY mode (corrupt/symlinked configs and non-TTY runs fail closed with exit `1`). Ignores
  `.kalita/config.toml`; `Esc`/`Ctrl+C` exits cleanly without creating or modifying any file.
- **Unfamiliar `.kalita/` or repo instructions (`v0.4.0` / `v0.7.0` TUI / `v0.9.0` / `v2.0.0`):** scanned via
  `O_NOFOLLOW`; config, sessions, memory, teams, git branch, and (`v0.9.0+`) repo `AGENTS.md`, project `SKILL.md`, and
  `@path` completion stay unloaded until operator choice (including fresh clones without `.kalita/` that contain
  `AGENTS.md` or project `SKILL.md`). Even after trusting, **foreign sessions, team runs, and dotfiles never
  auto-resume** — explicit selection, `--resume`, or (on an already-trusted repo) `-c`/`--continue` is required.
- **`kill -9` recovery (`Stop::Crash`):** shows a clear banner naming the interrupted command (`RunStatus::Unknown`,
  never auto-rerun per Doctrine #10, including under `-c`/`--continue`) with quick access to `work/out/`; for `N > 1`,
  displays a `RunPaused` banner listing `Paused` peers and explicit `ResumeRun` (`R` in Roster or banner action).

## 9. Headless CLI (Non-Interactive Mode, `v0.5.0+`, `v0.9.0`, and `v2.0.0`)

Activated whenever `stdin` **or** `stdout` is not a TTY, `TERM=dumb`, or `--non-interactive` (`-p` / `--print`) is
passed:

- **Streams:** `stdout` emits **only** the final completing agent's answer (passed through multi-line strict
  sanitization **when `stdout` is a TTY**, left raw when piped); `stderr` emits deterministic sanitized progress,
  `Event::Problem`, and error lines (prefixed `[peer:<id>]` when `N > 1`). Headless and `TERM=dumb` runs **never**
  emit `BEL` or `OSC 9` notifications.
- **Fail closed without TTY:** missing/corrupt default user config fails closed with exit `1` (never launching
  onboarding); any `manual`/`ask` prompt (`bash`, `recruit`, `submit`) or unconfirmed `.kalita/` / `AGENTS.md` /
  project `SKILL.md` without a TTY fails closed immediately with exit `2`, never hanging for input. `-c`/`--continue`
  (mutually exclusive with `--resume`/`--session`) checks repo trust first, fails with exit `1` if no prior session
  exists in headless mode, and exits `4` on `Stop::Crash` without rerunning.
- **Deterministic exit codes:**

| Code | Meaning (`N = 1` and `N > 1`) |
|---|---|
| `0` | Clean completion (`Stop::Done`; in `v2.0.0`, clean team completion where all peers are `Idle { Done }` / `Retired` or partial `Failed` with remaining peers succeeding, see [docs/team.md](team.md)) |
| `1` | General configuration, journal, I/O error, or `Stop::Fault` |
| `2` | Policy refusal (`Exit::Denied`, non-TTY fail-closed `manual`/`ask` or unfamiliar `.kalita/`, `Stop::Refused`) |
| `3` | Budget, turn, context window, or deadline exhaustion (`Stop::Limit`, `Stop::Truncated`, `Stop::Overflow`, `team_budget_usd` / `team_max_turns` / `team_deadline_s`) |
| `4` | Incomplete paused or crashed state (`Stop::Crash`, `Paused` / `RunPaused` without completion, or all-`Failed` in `v2.0.0`) |
| `130` | Operator interrupt (`Stop::Interrupted` / `SIGINT`) |

## 10. Phased Delivery and Verification Plan

### 10.1. Alignment with [ROADMAP.md](../ROADMAP.md)

| Milestone | Scope across `kalita-core`, `kalita-tui`, and CLI |
|---|---|
| `v0.5.0` | Pure `kalita_core::sanitize`; headless CLI (`--non-interactive`/`-p`, `stdout`/`stderr`, exit codes, non-TTY fail-closed `manual` and `.kalita/`). |
| `v0.7.0` | `kalita-tui` crate: `TuiOptions`, `SessionLoaded`, Alternate Screen, borderless stream, DEC 2026, 0 FPS idle (`tty_reader`), `SIGWINCH` reflow, panic/`SIGTERM`/`Ctrl+Z` restore, `TrustPrompt`, baseline non-stealing `manual` (`AllowOnce`/`Deny`), composer (Bracketed Paste, graphemes, Cyrillic, `State.inbox` queue), Stream Browse Mode, Markdown without `OSC 8`, SGR->`Style`, ANSI-16 status bar, `OSC 52`. |
| `v0.8.0` | `AllowRule` (`~/.config/kalita/` only + preview), `ro` metadata, changed-files & unified diff inspector (`Alt+D`/`F3`), `transcript.json` diffs & paged `work/out/` (`Ctrl+O`), palette (`Ctrl+P`), `SwitchSession`, `Input::Edit` & synchronous `$EDITOR` handoff, `UpdateLimits`, `[memory]` markers. |
| `v0.9.0` | First-run TUI config onboarding (`NotFound` only) & `/config` (atomic `0700`/`0600`, local empty `key_env` ok, zero raw keys), CLI `-c`/`--continue`, `/new` (`/clear`), `/resume`, `/rename`, `/fork`, same-format `/model`, `/mode`, `/cost`/`/context`, `/rewind`, `/unload`, `/help`, `/quit`, `@path` autocomplete, `Phase::Idle` `! <cmd>` local shell with `Esc` cancel, opt-in static `bell`/`OSC 9` alerts, trust-gated `AGENTS.md` + on-demand `SKILL.md` (`/skill`) via `Input::UserWithNote`. |
| `v0.10.0` | Host-side streaming secret redaction across `CommandOutput`, `LocalCommandOutput`, `DiffLoaded`, `OutputFileLoaded`, `TranscriptDiff`, `OSC 52`, and memory/journal storage. |
| `v1.0.0` | Freeze `UiEvent`/`UiAction`, `[tui]` config schema, and CLI exit codes; full single-agent verification. |
| `v2.0.0` | Per-peer routing (`peer_id`, `1 -> N` `A1` promotion, `SessionLoaded` per-peer replay), adaptive peer strip (`N = 1..16`), background throttling, team overlay (Roster / Feed / Board), `ResumePeer` / `ResumeRun`, worktree diff grouping, multi-peer `manual` queue (`bash`/`recruit`/`submit`), headless `[peer:<id>]`. |

### 10.2. Three-Tier Automated Test Matrix

All tests are deterministic (no network, order, or wall-clock dependence; unit tests inject virtual `now: Millis`; PTY
tests pin `TERM=xterm-256color`, dimensions, synchronization barriers instead of `sleep`, strict timeouts, and child
reaping per [CONTRIBUTING.md](../CONTRIBUTING.md)):

1. **Tier 1 — Pure unit/snapshot tests (`TestBackend` + `now: Millis`):**
   - `kalita_core::sanitize` & SGR->`Style`: 7-bit ESC, 8-bit C1, `0x7F`, `OSC 52`/`OSC 8`, BiDi/Tag, SGR 7/8 rejection,
     cross-chunk ESC/UTF-8 splits, all 4 modes (zero raw `ESC` in `ratatui::Buffer`).
   - Core-to-UI mapping: `Live::Reset` and stale-ticket drops, `Event::Problem`, `Record::Revert`, every `RunStatus`
     and `Stop`, `Usage.cost == None` (`$—`, never `$0.00`), `SessionLoaded` state reset.
   - Status-bar priority truncation at 40 / 60 / 80 / 140 cols (`AUTO`/`MANUAL` and `State.missed` preserved) and
     small-pane degradation (`50x15` and `< 24x6` without panics).
   - Composer and focus: graphemes (Cyrillic, ZWJ), Bracketed Paste (cap, chip, expand, ignored in `Approval`/`Trust`),
     ЙЦУКЕН chords and modal single-keys, `/` only at col 0, Stream Browse Mode (`Ctrl+X`), `State.inbox` queue.
   - `v0.7.0` safety & modes: `ApprovalRequested` arrival on empty and non-empty composer never arms `y`/`a`;
     `ApprovalResolved` queue-swap and `←`/`→` reset focus and cancel pending `AllowRule`; `Esc` collapses without
     `Deny`; `TrustPrompt`, `Stop::Crash` (`RunStatus::Unknown`), and `NO_COLOR`.
   - `v0.8.0`: `AllowRule` rejection on metacharacters/`recruit`/`submit`, `ChangedFiles`/unified diff (narrow/wide,
     `[truncated]`, non-git `branch: None`), `TranscriptDiff` (origin + `role: user` highlight), paged
     `OutputFileLoaded`, `Ctrl+P` palette, `SwitchSession`, `Phase::Idle` guard on `EditContext`/`OpenEditor`,
     `UpdateLimits` bounds.
   - `v0.9.0`: onboarding/`/config` validation (rejecting raw secrets/invalid env names while allowing omitted
     `key_env` on local loopback endpoints, narrow/short panes, ЙЦУКЕН, `NO_COLOR`, clean `Esc` abort),
     `/new`/`/clear`/`/rename`/`/fork`/`/model`/`/mode`/`/cost`/`/context`/`/rewind`/`/unload`/`/help`/`/quit` plus
     `Phase::Idle` guards (and `SetMode` preserving pending `manual` cards), `@path` boundary (`foo@bar.com` ignored)
     and Bracketed Paste non-triggering for `/`/`!`/`@`, `! <cmd>` sanitized bounded local blocks + `CancelLocalCommand`,
     namespaced `/skill` invocation, and `notify` static `OSC 9`/`bell` emission and suppression (`now: Millis`, short
     turns, `Esc`, `SessionLoaded` replay, `manual` burst coalescing).
   - `v0.10.0`: host-side streaming secret redaction across chunk splits in `CommandOutput`, `LocalCommandOutput`,
     `DiffLoaded`, `OutputFileLoaded`, `TranscriptDiff`, and `OSC 52`.
   - `v2.0.0`: `N = 1` (0 chrome) -> `A1` promotion -> `N = 16` peer-strip overflow at 60 cols, `SessionLoaded`
     per-peer replay (`A1..AN`), per-peer scroll & draft preservation, `Waiting(None)` vs `Waiting(Some)` +
     `timer_suspended`, `ResumePeer` (`Paused` + `Idle { Limit }`) and `ResumeRun`, `Board` overlap/`owner_state`, and
     250 ms background throttling via `now: Millis`.
2. **Tier 2 — Interactive PTY tests (`rustix::pty` + `vt100`):**
   - `SIGWINCH` resize storm (140x40 -> 50x15 -> 20x5 -> 120x35) during streaming with zero artifacts or manual `Ctrl+L`;
   - real Bracketed Paste (`\x1b[200~...\x1b[201~`) and pastejacking defense in `Approval`/`TrustPrompt`;
   - `bash` flood (megabytes of `stdout` + split ESC injections) with responsive `Esc` and bounded RAM;
   - TTY restoration (DEC 2026 end, Alternate Screen, raw mode, no duplicate Kitty pop) on normal exit, double-`Ctrl+C`,
     `Ctrl+Z` (`SIGTSTP`/`SIGCONT`), `SIGTERM`, and synthetic panic with sanitized panic payload verification;
   - synchronous `$EDITOR` handoff (stub editor script verifying TTY release, `0600` temp file, resume, and redraw);
   - (`v0.9.0`) first-run onboarding atomic `0700`/`0600` save and clean `Esc`/`Ctrl+C` abort with TTY restore,
     `! <cmd>` streaming + `Esc` PGID teardown + scrubbed `key_env`, real `BEL`/static `OSC 9` (plus `tmux` DCS)
     emission/suppression, and interactive `-c`/`--continue` with `TrustPrompt`/`Stop::Crash`;
   - (`v2.0.0`) multi-peer flood with background throttling, `board`/`DM`/`submit` sanitization, and `manual` focus.
3. **Tier 3 — Non-interactive piped CLI tests without PTY (`std::process::Command`):**
   - (`v0.5.0` and `v2.0.0`) `stdout` (final answer only) vs `stderr` (`[peer:<id>]` and `Event::Problem`), TTY
     `stdout` sanitization under `--non-interactive`, forced headless under `TERM=dumb`;
   - deterministic exit-code matrix (`0`, `1`, `2`, `3`, `4`, `130`);
   - (`v0.9.0`) missing or corrupt/symlinked default user config failing closed with exit `1` without hanging,
     headless `-c`/`--continue` (latest session resume, no-prior-session exit `1`, mutual exclusion with
     `--resume`/`--session`, untrusted `.kalita/` exit `2`, `Stop::Crash` exit `4`), untrusted repo `AGENTS.md` /
     project `SKILL.md` fail-closed exit `2`, and zero `BEL`/`OSC 9` emitted in headless/`TERM=dumb` mode;
   - fail-closed refusal (`code 2`) on `manual`/`ask` (`bash`, `recruit`, `submit`) and unfamiliar `.kalita/` when
     `stdin` or `stdout` is not a TTY.
