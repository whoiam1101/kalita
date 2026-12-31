# Roadmap

English | [Русский](ROADMAP.ru.md)

We number releases using the `vX.Y.Z` rules in [CONTRIBUTING.md](CONTRIBUTING.md#versioning).

## Principles

Core design invariants live in [DOCTRINE.md](DOCTRINE.md).

- **No fixed workflows**: keep the system prompt short, describing the environment and tool usage rather than a work
  process.
- **Project-scoped state**: store sessions, caches, project graph memory ([docs/memory.md](docs/memory.md), planned
  outside `kalita-core`), team runs ([docs/team.md](docs/team.md), planned for `v2.0.0`), and agent metadata inside
  `project/.kalita/`, with `kalita clean` for cleanup. Keep endpoints, `key_env` names, repo trust decisions, and
  default policies in user config outside the repository.
- **Safe defaults**: built for isolated machines (dedicated PC, VM, Docker/Podman container, devcontainer, or CI),
  Kalita runs in `auto` mode by default with optional `manual` mode via config or CLI, scrubs configured `key_env`
  variables from all non-provider child processes (`bash`, host `git`, `$EDITOR`, MCP wrappers), and enforces
  budget/turn caps and external repo trust.
- **Pure core**: keep [`kalita-core`](crates/kalita-core) free of I/O, clocks, async, and network code across all
  versions.

## v0.1.0: Core (done)

Pure state machine and contracts in [`kalita-core`](crates/kalita-core).

- [x] Three stable states (`Idle`, `Asking`, `Running`) with ticket validation and crash recovery.
- [x] Versioned `journal.jsonl` schema (`VERSION = 1`) and semantic JSON context diffing.
- [x] Rent-or-buy context unloading planner (`plan`).
- [x] Port traits (`Wire`, `Model`, `Executor`) and `Event` stream at 100% line coverage.

## v0.2.0: Command runner (done)

Build the portable `bash` runner and per-session execution layout in `kalita-host`.

- [x] Implement the portable `bash` runner (Linux and macOS): fresh shell per call, closed `stdin`, no TTY, host pipe
  into `out: File` with exact `OutputLimit` byte counting, 120 KB command limit, default timeout cap, and full
  process-group teardown (`SIGTERM`, then `SIGKILL` after 500 ms) plus child reaping on every `Executor::run` exit path
  (normal exit with lingering background processes or open pipes, `OutputLimit`, timeout, and `Cancel`).
- [x] Establish per-session `sessions/<id>/home/` and `work/` layout (no hardcoded singleton `.kalita/home` or `work/`),
  export per-session `$HOME` and `$KALITA_WORK` to child `bash` (so static `Session.system` references
  `$KALITA_WORK/transcript.json` and `$KALITA_WORK/out/...`), strip configured `key_env` variables from all
  non-provider host child processes (`bash`, host `git`, `$EDITOR`, MCP wrappers), and enforce `0700`/`0600`
  permissions on session directories and files.

## v0.3.0: Journal, memory mirror, and host loop (done)

Finish durable storage and execution orchestration in `kalita-host`.

- [x] Implement append-only `journal.jsonl` with atomic batch writes, chained checksums, single-process lock,
  torn-line truncation, and corruption errors reporting the failing line number.
- [x] Open `transcript.json` with `openat` + `O_NOFOLLOW` on read and write, enforce size and depth caps, return
  rejection reasons when deleted or invalid, and block forged `user`-role edits in `auto` mode.
- [x] Drive the host loop: handle `Stop::Overflow` fallback unloading, apply `plan` unloading while idle, report
  moved project roots via `Record::Open`, and emit `Event::Problem` on unexpected cache misses (`State.missed`).
- [x] Stress-test the host loop with a fake model under random `kill -9`.

## v0.4.0: Config trust and API transport (done)

Establish config trust boundaries in `kalita-host` and build the shared HTTP/SSE transport in `kalita-provider`.

- [x] Split user config (`~/.config/kalita/`: endpoints, `key_env`, default `auto`/`manual` mode, approval rules, and
  caps) from project `.kalita/config.toml` (endpoint name, lower limits, `auto` to `manual`; block key redirection,
  silent local-to-remote endpoint switches, raising caps, and enabling `auto`).
- [x] Store repo trust outside the repository (`$XDG_STATE_HOME/kalita/`), confirm unfamiliar `.kalita/` directories
  (`config.toml`, `memory/`, `sessions/`, `teams/`) without auto-resuming foreign sessions or dotfiles — failing closed
  in non-TTY headless/CI runs — and create `.kalita/.gitignore` (`*`).
- [x] Define `Format`, `Decoder`, `Endpoint`, and `Failure` traits in `kalita-provider` and build the shared HTTP/SSE
  `Model` transport with streaming, retries (`Live::Reset`), 200 ms cancellation, and pre-flight context window checks.

## v0.5.0: API formats, manual gate, and headless CLI (done)

Connect all three API families, add base `manual` enforcement, and ship the `kalita` CLI without TUI.

- [x] Implement `Format` and `Wire` for Anthropic Messages, OpenAI Responses, and Chat Completions, including Claude
  `prefix_mismatch_behavior: "drop_block"` after edits and `portable()` cross-format conversion.
- [x] Author the ~200-word system prompt and canonical `bash(command, timeout_s?, label?)` tool schema.
- [x] Wrap `Executor` with the optional `manual` approval gate (`Exit::Denied` on refusal); fail closed in
  non-interactive headless runs when `manual` approval is requested.
- [x] Ship the headless `kalita` CLI and `kalita clean` (`--cache`, `--sessions`, `--all`) with symlink-safe deletion
  and active-session lock checks.
- [x] Add a minimal release workflow (SHA-pinned actions, minimal tag-only permissions) publishing Linux and macOS
  tarballs, `SHA256SUMS`, and a fail-closed HTTPS-only `curl` installer (`install.sh`) that verifies SHA-256 checksums
  in a private `mktemp -d` and atomically installs `kalita` into `~/.local/bin` without overwriting symlinks.

## v0.6.0: Project graph memory (done)

Add persistent project-scoped graph memory outside `kalita-core` (design in [docs/memory.md](docs/memory.md)).

- [x] Build `kalita-memory` with sharded append-only JSONL (`project/.kalita/memory/events/*.jsonl`), optional
  `snapshot.jsonl` compaction, rebuildable `cache/memory.idx`, and crash-safe fold semantics with an independent schema
  version.
- [x] Record deterministic 0-token episodic and file/commit anchor nodes from `journal.jsonl` and git (scrubbing
  `key_env` and passing `--no-pager -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.sshCommand=false -c
  protocol.ext.allow=never -c gc.auto=0`, `GIT_TERMINAL_PROMPT=0`, and neutralized `filter.*`/`diff.*`/`merge.*`
  drivers on every host `git` call), automatically flagging changed anchors as `[stale]`, with `supersedes` history
  chains and strict per-node size caps.
- [x] Expose a `kalita-mem` CLI over a `0600` per-session authenticated host Unix-socket broker (hosted in an
  unguessable `0700` per-session nonce runtime dir with `sun_path <= 103` usable bytes across Linux/macOS, `mkdtemp`
  fallback scoping `O_NOFOLLOW` to the private `kalita-*` leaf dir and descendants, verifying both peer UID via
  `SO_PEERCRED` on Linux / `getpeereid`/`LOCAL_PEERCRED` + `LOCAL_PEERPID` on macOS and active `bash` PGID, and
  delegating to a minimal handler trait wired by `kalita` so `kalita-host` stays independent of `kalita-memory`) that
  serializes concurrent writes for `v2.0.0`, rejects write RPCs in `ro` sessions/peers, resolves
  `--file`/`anchored_to` strictly relative to the project root via FD-pinned `openat(O_NOFOLLOW | O_NONBLOCK)` +
  `fstat(S_ISREG)` with a bounded file-size cap (rejecting `..`, symlinks escaping the root, `.kalita/`, and
  FIFOs/devices), enforces per-call/per-session write quotas and secret redaction, attaches optional `human: false`
  retrieval notes atomically alongside human turns (preserving `VERSION = 1` and KV cache), and adds
  `kalita clean --memory`.
- [x] Implement pure safe Rust hybrid search (file anchors, BM25/trigrams, 1-2 hop traversal) and ANSI/OSC/C0-sanitized
  terminal visualization via `kalita mem graph` (focused ANSI-16 Unicode trees, graph overview, and safely escaped
  `--format dot|mermaid|json`).

## v0.7.0: Minimal TUI foundation (done)

Build `kalita-tui` around one borderless stream in Alternate Screen (full specification in [docs/tui.md](docs/tui.md),
interactive preview in [docs/tui-preview.html](docs/tui-preview.html)).

- [x] Use Alternate Screen with a borderless primary stream, DEC 2026 synchronized output, keyboard scroll, and
  `OSC 52` copy.
- [x] Reflow layout on `SIGWINCH` across narrow and wide panes with accurate Unicode width, avoiding broken frames or
  manual `Ctrl+L` redraws. Restore terminal state before exit or panic output.
- [x] Stream model replies and host-tailed command output through an ANSI/OSC sanitizer (stripping cursor moves,
  OSC 52, and C0 controls) with bounded preview buffers, 30-60 FPS render coalescing, collapsible command blocks, and
  lightweight markdown/diff styling.
- [x] Add multiline input with Bracketed Paste (`CSI ? 2004 h`), grapheme-cluster editing, portable newlines
  (`Shift+Enter` plus `Alt+Enter`/`Ctrl+J`), history, double-`Ctrl+C`, `Ctrl+Z` suspend/resume, `Esc` interrupt, and
  message queueing.
- [x] Show a priority-truncated status bar (keeping `auto`/`manual` on narrow panes), use the terminal ANSI-16
  semantic palette for light and dark themes, and support Cyrillic keyboard layouts for shortcuts.

## v0.8.0: Operator control and TUI inspection (next)

Give operators direct control over commands, memory, and budgets without adding dashboard panels.

- [ ] Extend the `Executor` approval gate with allow/ask/deny rules and read-only broker policy.
- [ ] Prevent `manual` prompts from stealing typing focus when the input box has text, displaying the full
  ANSI-sanitized command before confirmation.
- [ ] Render bounded, readable `transcript.json` item diffs in the UI to catch prompt injection in model memory.
- [ ] Inspect changed files and unified diffs (`Alt+D` / `F3`) collected via defensive scrubbed host `git` calls
  (excluding `.kalita/` and `.gitignore`, with component-wise `O_NOFOLLOW` on untracked files).
- [ ] View saved `work/out/` files and switch or resume sessions through a compact palette.
- [ ] Trigger structured `Input::Edit` actions (turn rewind, output unload, or `$EDITOR` handoff with scrubbed
  `key_env`) and adjust turn caps, dollar limits, and timeouts from UI and CLI.

## v0.9.0: Daily-driver TUI ergonomics, onboarding, and skills

Make the interactive TUI genuinely daily-driver ready before `v1.0.0` without adding multi-pane chrome or hidden LLM
calls.

- [ ] Add first-run interactive TUI onboarding strictly when the default user config (`$XDG_CONFIG_HOME/kalita/` or
  `~/.config/kalita/config.toml`) is missing (`NotFound`), plus `/config` to view or edit settings later: support
  provider presets and custom `base_url` (allowing omitted `key_env` for local loopback endpoints while validating
  non-empty `key_env` names, checking env presence, and never persisting raw API keys), model, context window, and
  `auto`/`manual` default; write atomically (`0700`/`0600` temp + `renameat` + `fsync`, verifying parent dir and any
  existing target via `O_NOFOLLOW`) while ignoring `.kalita/config.toml`. Keep corrupt/symlinked configs, missing
  explicit `--config` paths (if added), and non-TTY/headless runs fail-closed with exit `1`, and ensure `Esc`/`Ctrl+C`
  abort on first-run writes nothing.
- [ ] Add fast session lifecycle shortcuts (`VERSION = 1`): CLI `-c`/`--continue` (mutually exclusive with
  `--resume`/`--session`) running `$XDG_STATE_HOME/kalita/` repo trust before scanning `.kalita/sessions/` via
  `O_NOFOLLOW` + `LOCK_NB` (never auto-resuming foreign sessions from newly trusted `.kalita/`, preserving
  `Stop::Crash` non-rerun banners / headless exit `4`, starting a fresh session with a notice in interactive TUI or
  failing with exit `1` in headless when no prior session exists); `/new` (`/clear`) and `/fork` in `Phase::Idle`
  (cloning settled host-validated `journal.jsonl` and `O_NOFOLLOW`/`S_ISREG` `work/out/` files into fresh `0600` files
  plus `Record::Open { parent: Some(..) }` without mutating the parent); `/resume` (alias over `v0.8.0` switching); and
  `/rename <title>` storing a bounded sanitized title in an `0600` `O_NOFOLLOW` sidecar metadata file inside
  `sessions/<id>/`.
- [ ] Add live session controls and factual status commands (zero hidden LLM calls): `/model` mid-session switching
  within the same API format in `Phase::Idle` via `Record::Open` and `Endpoint` swap (deferring cross-format
  `portable()` migration to `v2.0.0`'s `Record::Seed`), `/mode` (`auto` <-> `manual` within `.kalita/config.toml`
  tightening bounds without auto-approving pending `manual` cards), `/cost` and `/context` breakdowns from `State` and
  `UnloadTracker`, `/rewind` and `/unload` (aliases over `v0.8.0` `Input::Edit`), `/help`, and `/quit`.
- [ ] Add high-leverage composer primitives and completion alerts: `@path` fuzzy project-file autocomplete triggered
  only after start-of-input or whitespace after repo trust (FD-pinned `openat(O_DIRECTORY | O_NOFOLLOW)` skipping
  symlinks, case-insensitively excluding `.git`/`.kalita`, honoring `.gitignore`/`info/exclude`, with bounded DoS caps
  and single-line sanitization); `! <cmd>` `Phase::Idle`-only local shell passthrough (one active command at a time
  with `Esc` cancellation, full `BashRunner` invariants and `key_env` scrubbing, no `active_pgids`/agent broker socket
  injection, no `work/out/` writes, excluded from `journal.jsonl`/provider context, sanitized bounded output); and
  opt-in completion / `manual`-wait alerts (`notify` = `"off" | "bell" | "osc9"` in `[tui]` with fixed static ASCII
  `OSC 9` payloads, `tmux` DCS passthrough, and suppression in headless/`TERM=dumb`, replay, short turns, and `Esc`).
- [ ] Extend workspace trust (`$XDG_STATE_HOME/kalita/` / `TrustPrompt` / non-TTY fail-closed exit `2`) to untrusted
  repositories containing `AGENTS.md` (or compatible repo instruction files) or project `SKILL.md` directories even
  when `.kalita/` is absent; open all files via FD-pinned `openat(O_NOFOLLOW | O_NONBLOCK | O_NOCTTY)` +
  `fstat(S_ISREG)` with root containment and size/depth caps; attach `AGENTS.md` once on the first human turn and
  on-demand `/skill` bodies at the context tail strictly as untrusted `human: false` notes via `Input::UserWithNote`
  (leaving `Session.system` and `VERSION = 1` unchanged, zero hidden LLM calls, separate user/project namespaces with
  no project-over-user shadowing, and zero host auto-execution of helper scripts outside normal `bash` policy).

## v0.10.0: Secret redaction and token-economics benchmarks

Harden stored session data against secret leaks and measure token economics on actual workloads.

- [ ] Redact known secrets in tool output, `transcript.json` diffs, and graph memory before persistence or provider
  submission, and enforce `0700`/`0600` permissions on `.kalita/`, `journal.jsonl`, and `.kalita/memory/`.
- [ ] Benchmark cost and solve rate for model-edited `transcript.json`, `plan` unloading (starting in `count` mode on
  Claude), and project graph memory — including KV-cache hit rate impact — to decide whether model-edited
  `transcript.json` stays enabled by default or defaults to host/operator-only unloading before `v1.0.0`.

## v1.0.0: Single-agent release

Freeze contracts for the single-agent release.

- [ ] Finalize `Event` serialization (or outer UI envelope), `journal.jsonl` `VERSION = 1`, `kalita-memory` event
  schema version, and `kalita-core` port traits.
- [ ] Lock personal/project config schema (including `[tui]`), CLI flags and deterministic exit codes, and
  `AGENTS.md`/`SKILL.md` discovery paths and namespace rules.
- [ ] Verify crash recovery, process/runner invariants, and automated PTY/`vt100` TUI stability (resize storms, output
  floods, paste, panic restore) across end-to-end checks.

## v1.1.0: Distribution, updates, and uninstall

Expand installation and lifecycle tooling after `v1.0.0`.

- [ ] Publish a Homebrew formula (`homebrew-tap`) updated automatically on release tags.
- [ ] Publish signed provenance/attestations alongside `SHA256SUMS` and add explicit `kalita update` (pinning
  HTTPS-only official origins independent of `.kalita/config.toml`, rejecting silent downgrades by default, deferring
  package-manager installs such as Homebrew to `brew upgrade`, atomic replacement, and zero silent background updates).
- [ ] Add `kalita uninstall` to remove the installed binary (deferring package-manager installs such as Homebrew to
  `brew uninstall`) and optionally clean user config and state outside repositories (`~/.config/kalita/`,
  `$XDG_STATE_HOME/kalita/`) with symlink-safe deletion.

## v2.0.0: Self-managing agent teams

Scale seamlessly from one agent to a self-managing peer team (`1 -> N -> 1`) without a separate swarm mode or preset
workflows, while preserving `v1.0.0` single-agent journal recovery and CLI compatibility (full specification in
[docs/team.md](docs/team.md)).

- [ ] Add a pure `kalita-team` crate (depending only on `kalita-core`, zero I/O/clocks/async, `forbid(unsafe_code)`,
  enforced in `scripts/check_repo_rules.py` and `justfile` at 100% line coverage) folding one versioned append-only
  `project/.kalita/teams/<run-id>/team.jsonl` WAL for peer lifecycle, FIFO slot scheduling, shared caps/budgets,
  durable `PeerMessage` delivery, deterministic deadlock/completion detection, and the run-scoped mutable `claim`/`note`
  board (strictly separate from long-term `kalita-memory`).
- [ ] Extend `kalita-core` minimally (`VERSION = 1 -> 2`, retaining `1..=VERSION` journal replay with monotonic
  upgrades and v1 record guards) for lossless `Record::Seed` fork initialization, `Input::Ran { park }` (`Stop::Parked`
  without an extra LLM turn, `Esc` taking precedence), `has_human_inbox` `Esc` protection, and a team-neutral pre-`Ask`
  hold (`hold_ask` + `Input::Admit`) so finished commands commit durably before budget/slot admission.
- [ ] Wire the multi-agent coordinator, budget/turn admission, and broker RPC dispatch in the `kalita` binary (keeping
  `kalita-host` and `kalita-tui` independent of `kalita-team` and `kalita-memory`), exposing the `kalita-team` CLI over
  per-peer `0700`/`0600` Unix sockets in unguessable nonce dirs (`<short-run>/<peer-nonce>/broker.sock`,
  `sun_path <= 103` usable bytes across Linux/macOS, verifying peer UID + active `bash` PGID) while keeping `bash` as
  the sole API tool and byte-identical static `Session.system`/`Session.tool`.
- [ ] Support zero-ceremony `1 -> N -> 1` elasticity from anchored `A1` (`sessions/<id>/` + atomic `team.ref`),
  user-config caps and policies (`.kalita/config.toml` may only tighten), mutually exclusive `shared` + `ro` and
  `isolated` + `ro` writer modes, monotonic `ro` privileges, and `--workspace isolated` worktrees over defensive host
  `git worktree` calls (scrubbed `key_env`, `GIT_TERMINAL_PROMPT=0`, `--no-pager -c core.hooksPath=/dev/null -c
  core.fsmonitor=false -c core.sshCommand=false -c protocol.ext.allow=never -c gc.auto=0`, neutralized
  `filter.*`/`diff.*`/`merge.*` drivers, deferred `IsolatedInit`, strict fast-forward CAS `submit` scanning committed
  snapshot blobs, 3-way `sync` with `pre_sync_tree`, and clean `kalita/team-<run>` branch output without mutating
  `project/`).
- [ ] Enforce policy, KV-cache discipline, and `kill -9` recovery: require `$XDG_STATE_HOME/kalita/` trust confirmation
  for unfamiliar `.kalita/teams/` (failing closed in non-TTY headless/CI runs); enforce `manual`/`allow`/`ask`/`deny`
  inside the broker tied to `(peer_id, ticket)` (failing closed without a TTY); apply DoS caps, secret redaction,
  ANSI/OSC/C0 sanitization, and `Endpoint.price`/`unload`-gated `plan(cold = true)`; reconcile dual-WAL side effects
  and `RunPaused` on recovery; and add `kalita clean --teams` with `LOCK_NB` and Kalita-only worktree pruning.
- [ ] Define and render `UiEvent` inside `kalita-tui` (wrapping `kalita_core::Event` plus team display DTOs, zero
  dependency on `kalita-team` or `kalita-host`) with a status-bar team summary for `N > 1`, compact peer switcher with
  background throttling, sanitized board inspector, and non-intrusive `manual` approval queue for commands and
  `recruit`/`submit`; define deterministic headless CLI `stderr`/`stdout` output and exit codes.
- [ ] Verify `v2.0.0` with deterministic property tests (`kalita-team` and `kalita-core` v1/v2), `kill -9` WAL fault
  injection, policy and workspace e2e tests (unguessable `<peer-nonce>/broker.sock` + portable UID/PGID auth, broker
  `manual`/headless `Denied`, `ro` escalation refusal, cap-raising refusal, unfamiliar `.kalita/teams/`, `0700`/`0600`
  permissions, `--scope` path-escape refusal, WAL/`submit` secret redaction, settled `Seed` `work/out/` copying, strict
  fast-forward CAS `submit`/`sync`), and automated PTY/`vt100` multi-peer TUI flood/focus/sanitization tests.

## v2.1.0: MCP and ecosystem adapters

Adopt external tool and editor ecosystem adapters last, outside `kalita-core`.

- [ ] Restrict MCP server definitions to user config and connect them via host proxies or CLI wrappers (scrubbing
  configured `key_env`) with explicit per-server/per-tool approval (not inheriting `bash` `auto`) and output caps.
- [ ] Expose structured JSON event streams and editor/CI adapters (such as ACP) over stdio or `0600` Unix sockets.
