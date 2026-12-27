# Roadmap

English | [Русский](ROADMAP.ru.md)

We number releases using the `vX.Y.Z` rules in [CONTRIBUTING.md](CONTRIBUTING.md#versioning).

## Principles

Core design invariants live in [DOCTRINE.md](DOCTRINE.md).

- **No fixed workflows**: keep the system prompt short, describing the environment and tool usage rather than a work
  process.
- **Project-scoped state**: store sessions, caches, project graph memory ([docs/memory.md](docs/memory.md), planned
  outside `kalita-core`), and agent metadata inside `project/.kalita/`, with `kalita clean` for cleanup. Keep
  endpoints, `key_env` names, repo trust decisions, and base security policy in user config outside the repository.
- **Safe defaults**: run in `auto` mode inside a verified offline-by-default sandbox, support `manual` mode via config
  or CLI, and force `manual` mode under `--no-sandbox`.
- **Pure core**: keep [`kalita-core`](crates/kalita-core) free of I/O, clocks, async, and network code across all
  versions.

## v0.1.0: Core (done)

Pure state machine and contracts in [`kalita-core`](crates/kalita-core).

- [x] Three stable states (`Idle`, `Asking`, `Running`) with ticket validation and crash recovery.
- [x] Versioned `journal.jsonl` schema (`VERSION = 1`) and semantic JSON context diffing.
- [x] Rent-or-buy context unloading planner (`plan`).
- [x] Port traits (`Wire`, `Model`, `Executor`) and `Event` stream at 100% line coverage.

## v0.2.0: Sandbox and command runner (next)

Build the fail-closed Linux sandbox and `bash` runner in `kalita-host`.

- [ ] Enforce a full Linux `bwrap` profile: `--clearenv` with an env allowlist, `--unshare-pid --proc /proc`,
  `--unshare-ipc --unshare-uts --unshare-cgroup --unshare-net`, `--new-session --die-with-parent --cap-drop ALL`,
  private `--tmpfs /tmp`, and a minimal `/etc` allowlist.
- [ ] Overmount `project/.kalita/` with a read-only stub and bind `.kalita/home` (RW), current `work/` (RW), and
  `work/out` (RO). Mount `.git` (including worktree `.git` files and submodules) read-only, and support `--ro-bind`
  project read-only mode at the sandbox layer.
- [ ] Fail startup if a probe command reads the real `$HOME` path or `/proc/<host-pid>/environ`, accesses `/dev/tty`,
  or writes outside the workspace.
- [ ] Implement the `bash` runner: fresh shell per call, closed stdin, no TTY, host pipe into `out: File` with exact
  `OutputLimit` byte counting, 120 KB command limit, default timeout cap, and process-group kill (SIGTERM, then
  SIGKILL after 500 ms).

## v0.3.0: Journal, memory mirror, and host loop

Finish durable storage and execution orchestration in `kalita-host`.

- [ ] Implement append-only `journal.jsonl` with atomic batch writes, chained checksums, single-process lock,
  torn-line truncation, and corruption errors reporting the failing line number.
- [ ] Open `transcript.json` with `openat` + `O_NOFOLLOW` on read and write, enforce size and depth caps, return
  rejection reasons when deleted or invalid, and block or flag forged `user`-role edits in `auto` mode.
- [ ] Drive the host loop: handle `Stop::Overflow` fallback unloading, apply `plan` unloading while idle, report
  moved project roots via `Record::Open`, and emit `Event::Problem` on unexpected cache misses (`State.missed`).
- [ ] Stress-test the host loop with a fake model under random `kill -9`.

## v0.4.0: Config trust and API transport

Establish config trust boundaries in `kalita-host` and build the shared HTTP/SSE transport in `kalita-provider`.

- [ ] Split user config (`~/.config/kalita/`: endpoints, `key_env`, sandbox and network policy, default
  `auto`/`manual` mode) from project `.kalita/config.toml` (endpoint name, lower limits, `auto` to `manual`; block
  key redirection, silent local-to-remote endpoint switches, sandbox relaxation, and enabling `auto`).
- [ ] Store repo trust outside the repository (`$XDG_STATE_HOME/kalita/`), confirm unfamiliar `.kalita/` directories
  without auto-resuming foreign sessions or dotfiles, and create `.kalita/.gitignore` (`*`).
- [ ] Define `Format`, `Decoder`, `Endpoint`, and `Failure` traits in `kalita-provider` and build the shared HTTP/SSE
  `Model` transport with streaming, retries (`Live::Reset`), 200 ms cancellation, and pre-flight context window checks.

## v0.5.0: API formats, manual gate, and headless CLI

Connect all three API families, add base `manual` enforcement, and ship the `kalita` CLI without TUI.

- [ ] Implement `Format` and `Wire` for Anthropic Messages, OpenAI Responses, and Chat Completions, including Claude
  `prefix_mismatch_behavior: "drop_block"` after edits and `portable()` cross-format conversion.
- [ ] Author the ~200-word system prompt and canonical `bash(command, timeout_s?, label?)` tool schema.
- [ ] Wrap `Executor` with the base `manual` approval gate (`Exit::Denied` on refusal); fail closed in non-interactive
  headless runs under `--no-sandbox`.
- [ ] Ship the headless `kalita` CLI and `kalita clean` (`--cache`, `--sessions`, `--all`) with symlink-safe deletion
  and active-session lock checks.
- [ ] Add a minimal release workflow (SHA-pinned actions, minimal tag-only permissions) publishing Linux tarballs,
  `SHA256SUMS`, and a fail-closed HTTPS-only `curl` installer (`install.sh`) that verifies SHA-256 checksums in a
  private `mktemp -d` and atomically installs `kalita` into `~/.local/bin` without overwriting symlinks.

## v0.6.0: Project graph memory

Add persistent project-scoped graph memory outside `kalita-core` (design in [docs/memory.md](docs/memory.md)).

- [ ] Build `kalita-memory` with sharded append-only JSONL (`project/.kalita/memory/events/*.jsonl`), optional
  `snapshot.jsonl` compaction, rebuildable `cache/memory.idx`, and crash-safe fold semantics with an independent schema
  version.
- [ ] Record deterministic 0-token episodic and file/commit anchor nodes from `journal.jsonl` and git, automatically
  flagging changed anchors as `[stale]`, with `supersedes` history chains and strict per-node size caps.
- [ ] Expose a sandbox `kalita-mem` CLI over a `0600` per-session authenticated host Unix-socket broker (working under
  `--unshare-net` behind the RO `.kalita/` stub) that rejects write RPCs in `--ro-bind`/`read-only` sessions, resolves
  `--file`/`anchored_to` strictly inside the project root via component-wise `openat` + `O_NOFOLLOW` (rejecting
  symlinks, `..`, and `.kalita/`), enforces per-call/per-session write quotas and secret redaction, attaches optional
  `human: false` retrieval notes atomically alongside human turns (preserving `VERSION = 1` and KV cache), and adds
  `kalita clean --memory`.
- [ ] Implement pure safe Rust hybrid search (file anchors, BM25/trigrams, 1-2 hop traversal) and ANSI/OSC/C0-sanitized
  terminal visualization via `kalita mem graph` (focused ANSI-16 Unicode trees, graph overview, and safely escaped
  `--format dot|mermaid|json`).

## v0.7.0: Minimal TUI foundation

Build `kalita-tui` around one borderless stream in Alternate Screen.

- [ ] Use Alternate Screen with a borderless primary stream, DEC 2026 synchronized output, keyboard scroll, and
  `OSC 52` copy.
- [ ] Reflow layout on `SIGWINCH` across narrow and wide panes with accurate Unicode width, avoiding broken frames or
  manual `Ctrl+L` redraws. Restore terminal state before exit or panic output.
- [ ] Stream model replies and host-tailed command output through an ANSI/OSC sanitizer (stripping cursor moves,
  OSC 52, and C0 controls) with bounded preview buffers, 30-60 FPS render coalescing, collapsible command blocks, and
  lightweight markdown/diff styling.
- [ ] Add multiline input with Bracketed Paste (`CSI ? 2004 h`), grapheme-cluster editing, portable newlines
  (`Shift+Enter` plus `Alt+Enter`/`Ctrl+J`), history, double-`Ctrl+C`, `Ctrl+Z` suspend/resume, `Esc` interrupt, and
  message queueing.
- [ ] Show a priority-truncated status bar (keeping `--no-sandbox` and `auto`/`manual` on narrow panes), use the
  terminal ANSI-16 semantic palette for light and dark themes, and support Cyrillic keyboard layouts for shortcuts.

## v0.8.0: Operator control and TUI inspection

Give operators direct control over commands, memory, and budgets without adding dashboard panels.

- [ ] Extend the `Executor` approval gate with allow/ask/deny rules and sandbox-backed `--ro-bind` read-only mode.
- [ ] Prevent `manual` prompts from stealing typing focus when the input box has text, displaying the full
  ANSI-sanitized command before confirmation.
- [ ] Render bounded, readable `transcript.json` item diffs in the UI to catch prompt injection in model memory.
- [ ] View saved `work/out/` files and switch or resume sessions through a compact palette.
- [ ] Trigger structured `Input::Edit` actions (turn rewind, output unload, or `$EDITOR` handoff) and adjust turn
  caps, dollar limits, and timeouts from UI and CLI.
- [ ] Browse the project memory graph interactively in the terminal (`kalita mem browse` and TUI palette) with
  ANSI/OSC/C0-sanitized rendering, keyboard navigation, incoming/outgoing edges, type/`stale` filters, and `/` search.

## v0.9.0: Network proxy, kernel hardening, and benchmarks

Extend isolation beyond `bwrap` basics and measure token economics on actual workloads.

- [ ] Add an optional host HTTP/HTTPS allowlist proxy (extending `v0.2.0` `--unshare-net`) that blocks loopback,
  RFC1918, link-local, IMDS, and DNS-rebinding targets.
- [ ] Layer `seccomp` and Landlock restrictions on Linux kernels that support them.
- [ ] Redact known secrets in tool output, `transcript.json` diffs, and graph memory before persistence or provider
  submission, and enforce `0700`/`0600` permissions on `.kalita/`, `journal.jsonl`, and `.kalita/memory/`.
- [ ] Benchmark cost and solve rate for context edits, `plan` unloading (starting in `count` mode on Claude), and
  project graph memory to pick defaults and decide whether mid-run unloading is needed before `v1.0.0`.
- [ ] Evaluate optional DAG execution over native `bash` calls on live workloads (measuring latency, turns, cost, solve
  rate, and invalid-DAG rate) before freezing `journal.jsonl` `VERSION` in `v1.0.0`:
  - **Optional lever on the single `bash` tool**: add optional `id` (a model-chosen vertex ID distinct from provider
    `Call.id`) and `after` fields to `bash` so the model may declare a DAG across one `Reply.calls` batch without
    adding a second tool or custom DSL; batches without `id`/`after` keep strict sequential order, while mixed batches
    combining DAG and non-DAG calls fail closed before execution.
  - **Execution semantics**: root vertices with no dependencies run in parallel inside the session's shared workspace
    and sandbox profile (distinct from `v2.0.0` `git worktree` isolation) up to a host concurrency cap; vertices with
    `after: [...]` start only after every parent finishes `RunStatus::Ok`, otherwise descendants skip with
    `RunStatus::NotRun` naming the failed dependency; each vertex keeps its own `Wire::result` and `work/out/` file.
  - **Core and journal invariants**: validate safe `id` charset/length, cycles, duplicate `id`s, and missing `after`
    refs purely in `kalita-core` before running anything (failing invalid batches with `RunStatus::NotRun`); fold
    partial `kill -9` crashes per vertex (`Ok`/`Unknown`/`NotRun`) with per-call `Begin`/`End` records, bumping
    `VERSION` in `crates/kalita-core/src/record.rs` if adopted; tear down all in-flight vertex process groups on cancel
    or interrupt and keep `kalita-mem` broker appends/quotas serialized under concurrency.
  - **Host approval and `transcript.json` safety**: keep whole-graph `manual` and `v0.8.0` `allow`/`ask`/`deny`
    evaluation in a host-layer batch gate outside `kalita-core` before dispatching root `Executor::run` calls (`deny`
    fails closed and skips descendants with `RunStatus::NotRun`; `ask`/whole-graph prompts resolve before spawning and
    render bounded, ANSI/OSC/C0-sanitized `id`, `label`, edges, and full commands without silent truncation); mount
    `transcript.json` read-only inside `bwrap`, ignore `transcript.json` edits host-side across parallel batches, and
    fall back to sequential execution under `--no-sandbox`.

## v1.0.0: Single-agent release

Freeze contracts for the single-agent release.

- [ ] Finalize `Event` serialization (or outer UI envelope), `journal.jsonl` `VERSION`, `kalita-memory` event schema
  version, and `kalita-core` port traits.
- [ ] Lock personal/project config schema and CLI flags.
- [ ] Verify crash recovery, sandbox invariants, and automated PTY/`vt100` TUI stability (resize storms, output
  floods, paste, panic restore) across end-to-end checks.

## v1.1.0: Optional semantic embeddings

Add optional vector search on top of the project memory graph without introducing `unsafe` ML runtimes.

- [ ] Add an optional OpenAI-compatible `/v1/embeddings` client in `kalita-provider` configured strictly in user config
  (supporting cloud APIs and local servers such as Ollama or `llama.cpp`).
- [ ] Store rebuildable vectors in `project/.kalita/cache/memory.idx` tagged with `(model, dims)` and fuse exact
  safe-Rust cosine search with lexical and graph ranking via Reciprocal Rank Fusion.

## v1.2.0: Distribution, updates, and uninstall

Expand installation and lifecycle tooling after `v1.0.0`.

- [ ] Publish a Homebrew formula (`homebrew-tap`) updated automatically on release tags, with caveats noting system
  `bubblewrap` setup on Linux.
- [ ] Publish signed provenance/attestations alongside `SHA256SUMS` and add explicit `kalita update` (pinning
  HTTPS-only official origins independent of `.kalita/config.toml`, rejecting silent downgrades by default, deferring
  package-manager installs such as Homebrew to `brew upgrade`, atomic replacement, and zero silent background updates).
- [ ] Add `kalita uninstall` to remove the installed binary (deferring package-manager installs such as Homebrew to
  `brew uninstall`) and optionally clean user config and state outside repositories (`~/.config/kalita/`,
  `$XDG_STATE_HOME/kalita/`) with symlink-safe deletion.

## v2.0.0: Project-scoped multi-agent swarm

Scale to project-scoped multi-agent coordination while preserving v1 single-agent journal and CLI compatibility.

- [ ] Run a host broker with authenticated Unix-socket mailboxes and serialized access to shared project graph memory
  (never exposing raw mailbox or memory files to sandboxes, and rejecting memory writes from `read-only` child agents)
  so agents wake on incoming messages with brief `Idle` coalescing rather than polling for tokens.
- [ ] Expose sandbox CLI helpers so operators and active agents can spawn subagents and message peers in the same
  project, explained in a few prompt lines with no fixed roles or workflows.
- [ ] Isolate per-agent `.kalita/home`, tag peer messages as untrusted (`human: false`), enforce shared budget
  reservations and spawn-depth caps, and stop child agents from gaining rights the parent lacks.
- [ ] Default concurrent writers to isolated `git worktree` checkouts, with shared-tree and `read-only` options.
- [ ] Extend `kalita-tui` with a compact agent switcher preserving per-agent draft and scroll state, background render
  throttling, a shared message view, and a non-intrusive `manual` approval queue.

## v2.1.0: Alternative executors

Support execution backends beyond local `bash` over the same `Executor` contract.

- [ ] Implement a `docker`/OCI `Executor` backend for container isolation and platforms without `bwrap`.
- [ ] Implement a stateful `IPython` executor inside the sandbox (using a separate session because `Session.tool` is
  immutable) that reports lost variables after interrupts or crashes.

## v2.2.0: Skills and ecosystem standards

Adopt agent standards last, as outer-layer files and tools outside `kalita-core`.

- [ ] Load `AGENTS.md` (and compatible repo instruction files) as initial harness or user context under workspace
  trust, leaving `Session.system` unchanged.
- [ ] Load `SKILL.md` skills and helper scripts on demand from user or project directories in separate namespaces (no
  shadowing of user skills), leaving the base system prompt unchanged.
- [ ] Restrict MCP server definitions to user config and connect them via host proxies or CLI wrappers with explicit
  per-server/per-tool approval (not inheriting `bash` `auto`) and output caps.
- [ ] Expose structured JSON event streams and editor/CI adapters (such as ACP) over stdio or `0600` Unix sockets.
