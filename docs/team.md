# Self-Managing Agent Teams

English | [Русский](team.ru.md)

Design specification for Kalita's seamless multi-agent coordination (`kalita-team`), planned for `v2.0.0`.
Inspired by *Self-Managing Agent Teams Achieve Collective Intelligence* (`arXiv:2612.34628v1`, Dec 2026) and adapted
to [DOCTRINE.md](../DOCTRINE.md), [docs/architecture.html](architecture.html), and [docs/memory.md](memory.md).

## 1. Product Goal: Zero-Ceremony `1 -> N -> 1` Elasticity

Operators never have to launch a separate swarm mode or configure fixed roles:

1. Start `kalita` normally and give a task.
2. Every run starts with **one agent (`A1`)** using the standard `bash` runner. Simple or sequential tasks stay at
   `N = 1` with zero extra token, process, branch, or disk overhead.
3. `Session.system` (~200 words) stays **strictly static** (Doctrine #7, immutable for `State::can_open`): 2–3 factual
   lines mention the `kalita-team` CLI inside `bash` and reference `$KALITA_WORK/transcript.json` and
   `$KALITA_WORK/out/...` (exported per session/peer alongside `$HOME` in `v0.2.0`), with no prescribed roles,
   workflows, or **mutable limits**. Current caps and team state appear in `kalita-team peers`, broker responses, and
   coordinator-emitted `User { human: false }` notices (without modifying `kalita-core`'s single-session harness meter).
4. Whenever `A1` decides the task benefits from parallel work or independent verification, **the agent calls
   `kalita-team recruit ...`**. The host lazily promotes the session into a team run (`1 -> N`); equal peers coordinate
   via the mutable shared board and direct messages, `wait` and `retire`, and the team collapses cleanly.
5. While `N = 1`, the UI matches `v1.0.0`. When `N > 1`, the status bar shows a compact team summary and total `$`.

### Lifecycle, Termination, and Follow-Up Turns

- **`TeamState` peer statuses:** `Pending`, `Active`, `Idle { stop }`, `Waiting { until }`, `Paused`, `Retired`,
  `Failed { reason }`.
- **FIFO runnable queue (`max_active_members`) and 200 ms `send` coalescing:** `max_active_members` bounds concurrent
  `Asking`/`Running` peers. Newly initialized `RecruitReady` peers (when `active == max_active_members`) and peers
  waking from `Waiting`/`Idle { Done }` enter an explicit coordinator FIFO runnable queue and claim an execution slot
  as one frees, so wakeups and recruits never breach `max_active_members` or fail spuriously. Rapid `send` bursts
  coalesce for 200 ms before enqueueing a wake; **run completion and deadlock resolution are blocked while any peer is
  `Active`, `Pending`, FIFO-queued, or has a pending coalescing wake**, and **any pending coalescing window flushes
  immediately when `active == 0`** (so `send A1 ... && retire` never drops messages or triggers premature completion or
  deadlock).
- **Total `kalita_core::Stop -> TeamState` mapping:**
  - `Stop::Done` -> `Idle { Done }` (frees execution slot; wakeable by `send` or operator input; open `claim` notes
    show `owner_state=idle` in `board search`; in `isolated` mode, dirty `rw` worktrees trigger bounded wake reminders
    before transitioning to `Paused`, see Section 5).
  - `Stop::Parked` (from `kalita-team wait`) -> `Waiting { until }` (frees execution slot).
  - `Stop::Parked` (from `kalita-team retire`) -> `Retired` (atomically releases all open `claim` notes in the same
    WAL batch; frees slot; irreversible).
  - `Stop::Limit | Stop::Truncated | Stop::Refused` (plus team-wide `team_budget_usd` / `team_max_turns` /
    `team_deadline_s`, where deadline expiry gates new `Ask`s, lets in-flight calls finish, and stops held
    `Phase::Ready` peers into `Phase::Idle` / `Paused`) -> **recoverable** `Idle { stop }` / `Paused` (`claim` notes
    show `owner_state=paused`; live sessions and `isolated` worktrees stay intact so the operator can inspect and
    resume or renew caps via `OperatorTurn`).
  - `Stop::Overflow` -> host runs normal fallback unloading (`v0.3.0`) first; only unrecoverable overflow enters
    terminal `Failed { Overflow }` with automatic `claim` release and factual notice to waiting peers.
  - `Stop::Fault`, incomplete `RecruitBegin`, or aborted `Pending` peer -> terminal `Failed { reason }` with automatic
    `claim` release and factual notice to waiting peers.
  - `Stop::Interrupted` -> `Paused` (on `Esc`; open `claim` notes and worktrees stay intact until resume or clean
    completion).
  - `Stop::Crash` (from `Core::recover` after `kill -9`) -> peer/run transitions to `Paused`; operator inspects peer
    states and resumes explicitly.
- **Clean completion vs suspended/paused runs:**
  - **Clean completion** occurs only when zero `Active`, `Pending`, `Waiting`, FIFO-queued, and coalescing-wake peers
    remain **and** every peer is in `Idle { Done }`, `Retired`, or `Failed`. Only on clean completion are remaining
    `isolated` peer worktrees pruned and the finished `kalita/team-<run>` summary presented to the operator. If `A1`
    retired early, the team runs until the last active peer finishes and its final reply (plus a brief board/branch
    summary) is presented to the operator.
  - **Suspended/paused run:** if zero `Active`, `Pending`, FIFO-queued, and coalescing-wake peers remain while any peer
    is `Paused` or recoverable `Idle { Limit | Truncated | Refused }` — **even when other peers remain `Waiting`** —
    the coordinator persists `RunPaused { at }` in `team.jsonl`, suspends all `Waiting` `--timeout` timers, **never
    prunes peer worktrees**, and alerts the operator to inspect and resume (`RunResumed` / `OperatorTurn`) or renew
    caps.
- **Unified sole-waiter and deadlock resolution:** gated strictly on **`!run_paused`** (never firing after `Esc`, crash
  recovery, or a suspended run such as a sibling hitting the dirty-`Idle` pause cap, where `Waiting` `--timeout` timers
  also remain suspended until `RunResumed` / `OperatorTurn`). When `!run_paused`, `active == 0`, `pending == 0`, the
  FIFO runnable queue and coalescing timers are empty, zero `Paused` or recoverable `Idle { Limit | Truncated |
  Refused }` peers exist, and `waiting > 0` (even with `--timeout` timers set, since no worker is running), the host
  first checks whether `team_budget_usd`, `team_max_turns`, or `team_deadline_s` is already exhausted — if so, it
  persists `RunPaused { at }` and halts directly in suspended/`Paused` state without recording a spurious
  `DeadlockWake` strike. Otherwise, the host records `DeadlockWake { peer_id, at }` in `team.jsonl` and
  deterministically wakes **exactly one** `Waiting` peer: **`A1` if `A1` is `Waiting`** (with `[team] no other active
  peers remain`), otherwise the longest-waiting peer tie-broken by **lowest numeric `peer_id` ordinal (`A2 < A10`)**
  then WAL sequence (with `[team] deadlock: no active workers remain`). Progress is recorded durably in `team.jsonl`
  (`PeerProgress { peer_id, kind, at }` for file edits, plus `Board*` and `MergeEnd`). After **3 consecutive
  zero-progress wakes** (counted purely in `TeamState` across all sole-waiter and deadlock wakes, including `A1`), the
  run persists `RunPaused { at }`, transitions to `Paused`, and alerts the operator.
- **Follow-up human turns and explicit operator resume:**
  - `Paused` and recoverable `Idle { Limit | Truncated | Refused }` peers are **never** auto-woken by peer `send`; the
    operator resumes them explicitly via TUI peer selection, CLI `--resume` confirmation, or a new `human: true` turn.
  - If a non-terminal (`Idle`/`Waiting`/`Paused`) root or last-answering peer exists, `human: true` input routes to it
    (or any non-terminal peer chosen in TUI). If **all** peers are `Retired`/`Failed` (`N -> 0`), a follow-up human
    turn opens a fresh session with a brief `human: false` summary of the finished run (`team_run_id`, branch,
    remaining board notes).
  - Each `human: true` turn writes one `OperatorTurn { at }` epoch to `team.jsonl`, refreshing `team_budget_usd`,
    `team_max_turns`, and `team_deadline_s` **once** per operator message (and re-syncing `peer.limits.turns` on peers
    that did not receive `human: true`); board state in `team.jsonl` and `max_total_members` persist within the run
    until a new session starts.
- **Interrupt (`Esc`):** the host sets `Cancel` on all active peers (`Asking`/`Running`), kills all child process
  groups (`bash` and broker `git` subprocesses: `SIGTERM` -> 500 ms -> `SIGKILL`), drains/aborts all in-flight broker
  RPCs (including any pending `(peer_id, ticket)` `manual` approvals), **awaits all `Running` `Executor::run` returns
  and feeds `Input::Ran` (and `Input::Interrupt` for `Asking`/`Ready` peers, plus a follow-up `Input::Interrupt` for
  any peer that re-entered `Phase::Ready` via `go_on`) to `Core::handle`**, reconciles any aborted
  `RecruitBegin`/`IsolatedInit`/`MergeBegin`/`SyncBegin` in `team.jsonl`, persists `RunPaused { at }` (suspending all
  `Waiting` `--timeout` timers and blocking deadlock auto-wakes until explicit operator resume), transitions
  active/runnable peers to `Paused` (all settled at `core.state().phase == Phase::Idle`), and returns control to the
  operator.

## 2. SMAT Primitives over One `bash` Tool

Doctrine #3 stays intact: `Session.tool` remains solely `bash`. The thin CLI clients `kalita-team` (and `kalita-mem`
from `v0.6.0`) live inside `crates/kalita` (via multicall `argv[0]` dispatch or extra `[[bin]]` targets installed,
updated, and removed uniformly by `install.sh`, `kalita update`, and `kalita uninstall` — no 8th crate) and talk to the
host broker over a per-peer `0600` Unix socket. SMAT's `wake` and direct messaging collapse into one `send` primitive,
and board types simplify to `claim` and `note` so models memorize fewer verbs with zero ambiguity.

Both `run_id` and `peer_id` (`A1`, `A2`, ...) are **strictly host-generated** bounded single path components matching
`[A-Za-z0-9_-]+`, never model-chosen. `TeamState::apply` and all host loaders (`--resume`, `kalita clean --teams`)
validate every loaded `run_id`, `peer_id`, and `session_id` against this pattern and reject `u64::MAX` via
`checked_add` on WAL sequence, message, and note IDs.

### 2.1. Team Structure and Direct Messaging

| Command | Effect and semantics |
|---|---|
| `kalita-team recruit --fork\|--fresh [--workspace shared\|isolated\|ro] --note "<handoff>"` | Spawns an equal peer without blocking the recruiter. Default `--workspace`: matches the run's writer mode (`shared` or `isolated`) for `rw` peers, strictly `ro` for `ro` peers (`shared`/`isolated` fail closed). Cap `handoff <= 4 KB`. In initial deferred `IsolatedInit`, reserves a `Pending` peer until the recruiter's `bash` exits cleanly (Section 5). Returns `peer_id` or a factual refusal (`max_total_members`, `max_isolated_worktrees`, `team_budget_usd`, `team_max_turns`, `team_deadline_s`, mixed-workspace refusal including same-batch `shared` while `isolated` is pending, or policy `Denied`). |
| `kalita-team wait [--timeout <sec>] [--note "<reason>"]` | Records pause intent (`--timeout` capped at `1..=3600` s; `--note <= 1 KB`; multiple `wait` calls in one ticket are idempotent, last wins). Committed to `Waiting` **only after `bash` exits cleanly (`Exit::Code(0)`), is not cancelled, and `inbox` is empty**; does not trigger deadlock while `Pending` peers exist. |
| `kalita-team send <peer_id> --body "<text>"` | Unifies SMAT `wake` and direct messaging (`<= 4 KB`, `human: false`, canonical host-tagged prefix `[team msg=<msg_id> from=<id>(rw\|ro)]` in `Record::User.text`). Persists `TeamRecord::PeerMessage { msg_id, .. }` to `team.jsonl` before returning `OK`. Auto-wakes strictly `Waiting` and `Idle { Done }` recipients (200 ms coalescing, flushed immediately when `active == 0`), appends to `inbox` for `Active`, and buffers in `team.jsonl` for `Pending` peers until `RecruitReady`. Returns a factual refusal for `Paused`, `Idle { Limit \| Truncated \| Refused }`, `Retired`, `Failed`, self-`send`, and unknown recipients. Distinguishes `delivered` (`Record::User` in `inbox`) from `consumed` (settled into `Record::Ask`): unconsumed messages on a retiring or aborted-`Pending` peer bounce back a `human: false` notice to the sender persisted in the same atomic `team.jsonl` WAL batch as `PeerRetired` + `ClaimReleased` (bypassing `inbox` backpressure; no-op if sender is `Retired`/`Failed`). Delivery watermarks and `msg_id` dedup against `journal.jsonl` prevent duplicate delivery after `kill -9`. |
| `kalita-team retire [--discard] [--note "<summary>"]` | Records irreversible exit intent (`--note <= 4 KB`). In `isolated` mode, rejects dirty/unsubmitted worktrees both on the RPC and on a post-`Executor::run` re-check unless `--discard` is passed. Committed to `Retired` with atomic `claim` release **only after `bash` exits cleanly (`Exit::Code(0)`)** and is not cancelled. |
| `kalita-team peers` | Factual summary: `id \| state \| tier(rw/ro) \| workspace \| open_claims \| budget_left \| caps`. |

### 2.2. Run-Scoped Mutable Board (4 SMAT Operations)

The board is **strictly separate** from durable project graph memory (`kalita-memory`, [docs/memory.md](memory.md)):

- `project/.kalita/memory/` — long-term project knowledge (`decision`, `invariant`, `pitfall`, `episode`, file anchors,
  `supersedes` chains).
- Run-scoped board — folded from the single versioned WAL `project/.kalita/teams/<run-id>/team.jsonl` using two note
  types: `claim` (auto-released on `Retired`/`Failed`, with `--scope` overlap warnings) and `note` (findings,
  interfaces, statuses, blockers).

| Command | Effect and semantics |
|---|---|
| `kalita-team board post --type claim\|note [--scope <rel-path>] --body "<text>"` | Publishes an entry (`<= 4 KB`); returns `note_id`, `rev`, and overlapping active `claim`s when `--type claim --scope` is set. `--scope` is lexically normalized (rejecting empty, absolute, `..`, `.git`, `.kalita/`), resolved relative to `project/` (`shared`) or `worktrees/<peer>` (`isolated`), rejecting symlinks that escape the workspace root while allowing not-yet-created trailing segments; overlap is component-prefix (`src` overlaps `src/lib.rs`, not `src2`). |
| `kalita-team board search [<query>] [--type claim\|note] [--author ...] [--limit N]` | Searches **active (non-deleted)** latest versions only (zero outdated/released `claim` hits); each result includes `author=<id>(rw\|ro)` and `rev=<n>` inside explicit untrusted peer-data framing. |
| `kalita-team board edit <note_id> [--rev <n>] --body "<text>"` | Updates an active entry in place with optional optimistic CAS `--rev` (rejecting stale revisions and deleted tombstones), accounting for net byte deltas against `max_board_bytes` and total WAL mutation caps. |
| `kalita-team board delete <note_id>` | Marks an entry deleted from all future `search` calls (audit history remains in WAL). |

**Unambiguous board permission matrix:**

- **`rw` peers:** may post `claim` or `note`, edit/delete any active `note` (using optional `--rev` CAS to avoid lost
  updates), and edit/delete **only their own `claim`** entries (preserving owner accountability and automatic `claim`
  release on `Retired`/`Failed`).
- **`ro` peers:** may post **only** `--type note` (never `claim`) and `board edit` / `board delete` **only their own
  notes**.

### 2.3. Broker Git (`isolated` Mode Only)

- `kalita-team sync` — refreshes an `isolated` worktree from `kalita/team-<run>` (3-way merge for `rw` peers; read-only
  snapshot refresh for `ro` peers, Section 5).
- `kalita-team submit --title "<msg>"` (`<= 200 B`) — strictly `rw`-only in `isolated` mode (Section 5).

## 3. Crate Boundaries and Contracts (Doctrine #15–16)

```text
                             +------------+
                             |   kalita   |  binary: config, team coordinator,
                             +-----+------+  broker RPC dispatch, crate wiring
        +--------------+-----------+-----------+--------------+
        v              v           v           v              v
+---------------+ +-----------+ +--------+ +----------+ +------------+
|kalita-provider| |kalita-host| | memory | |kalita-team| | kalita-tui |
+------+--------+ +-----+-----+ +---+----+ +----+-----+ +-----+------+
       +----------------+-----------+-----+-----+-------------+
                                          v
                                  +---------------+
                                  |  kalita-core  |  pure FSM (no I/O/clock/async)
                                  +---------------+
```

### 3.1. Strict Crate Boundaries (Doctrine #16)

- **`kalita-core`**: pure single-session state machine (`Idle`, `Ready`, `Asking`, `Running`), journal, `plan`, and
  port traits. Unaware of teams, peers, or boards.
- **`kalita-team`** (added only in `v2.0.0`): pure library (`forbid(unsafe_code)`, zero `std::fs`, `std::process`,
  `std::net`, `std::env`, clocks, or `async` — enforced in `scripts/check_repo_rules.py` and 100% line coverage in
  `justfile`). Depends **only** on `kalita-core`.
  - Single pure fold `TeamState::apply(&TeamRecord)` over versioned `team.jsonl` (`TEAM_SCHEMA_VERSION = 1`): peer
    lifecycle (`Pending`..`Failed`), board mutations (`BoardPosted`, `BoardEdited`, `BoardDeleted`, atomic
    `ClaimReleased`), `PeerMessage`, `PeerSpend`, `PeerProgress`, `DeadlockWake`, `OperatorTurn`, pause/resume records
    (`RunPaused`, `RunResumed`), and side-effect WAL records (`IsolatedInit`, `WorktreeAttached`,
    `RecruitBegin`/`Ready`, `SyncBegin`/`End`, `MergeBegin`/`End`).
  - Self-contained safe-Rust lexical search over active board notes (tokenization + BM25/trigrams, ~100 lines, zero
    dependency on `kalita-memory`).
  - Explicit `now: Millis` and record `at: Millis` timestamps passed from outside; active deadline accounting excludes
    `Paused` intervals using `saturating_sub` against backward clock jumps.
- **`kalita-host`**: single-peer runtime, portable `bash` runner, disk journal, `git worktree` primitives, and `0600`
  Unix-socket broker transport accepting a minimal handler trait (never imports `kalita-team` or `kalita-memory`).
- **`kalita` binary**: sole home of the multi-agent coordinator (driving N `kalita-host` runners, FIFO runnable queue,
  coalescing timers, budget/turn admission, and `TeamState` under a coordinator mutex), broker RPC dispatch (`mem` /
  `team` / `board` / `git`), thin peer CLI entry points (`kalita-team`, `kalita-mem`), and mapping `kalita-host` and
  `kalita-team` state into `kalita_tui::UiEvent`.
- **`kalita-tui`**: defines and owns `UiEvent` (wrapping `kalita_core::Event` plus plain display DTOs for peer streams,
  team status, board view, and `manual` approval queue) and renders it; depends **only** on `kalita-core` (never on
  `kalita-team` or `kalita-host`).

### 3.2. Minimal `kalita-core` Extensions (`v2.0.0`)

`v2.0.0` bumps `VERSION` above the frozen `v1.0.0` schema (`VERSION = 1` -> `VERSION = 2`) with strict replay and
upgrade rules:

- **Replay vs live `Input::Open` and `v1` safety:** live `Input::Open` accepts **only `s.version == VERSION`**, while
  journal replay (`State::apply` / `Core::recover`) accepts `1..=VERSION`. `State::can_open` requires monotonic
  `s.version >= old.version` (rejecting `2 -> 1` downgrades) alongside matching `format`, `system`, and `tool`.
  `State::is_legal` rejects **both `Record::Seed` and `Record::Stop { why: Stop::Parked }`** inside `v1` journals
  (`session.version < 2`). Because `Record::Open` is legal only in `Phase::Idle` while lazy `1 -> N` promotion runs
  inside `bash` (`Phase::Running`), `--resume` of a `v1` session performs the monotonic `1 -> 2`
  `Input::Open(Session { version: VERSION, .. })` upgrade in `Phase::Idle` **before** the first live `Input::User` turn
  whenever team recruiting is permitted (`max_total_members > 1`); read-only inspection and `max_total_members == 1`
  sessions stay at `v1`. The broker fails closed on `recruit` if `A1.state().session.version < VERSION`, and
  `Core::handle` retains the defensive `session.version < 2` `Park` guard (treating any `Park` as `Park::None` so
  `Core::put` never panics).
- `crates/kalita-core/src/machine.rs` splits into `<= 500`-line submodules with `/*! ... */` headers per
  [CONTRIBUTING.md](../CONTRIBUTING.md).

1. **Lossless fork seeding (`Record::Seed`):**
   - `Record::Seed { items: Vec<Json>, edited: bool, next_ticket: Ticket }` and matching `Input::Seed` (lineage is
     already stored in the preceding `Record::Open(Session { parent: Some(recruiter_session), .. })`).
   - **Legality (`is_legal`):** strictly pristine post-`Open` session at `v2+`:
     `!items.is_empty() && session.version >= 2 && next_ticket < u64::MAX && Phase::Idle && next == 0 &&
     replies == 0 && context.is_empty() && tail.is_empty() && inbox.is_empty() && notes.is_empty() && !edited &&
     !accepted_edit && last_good.is_none()` (keeping future `VERSION > 2` replays of `v2` logs valid).
   - **Apply:** sets `self.context = items`, `self.edited = edited`, **`self.accepted_edit = edited`** (so a later
     `Record::Revert` never clears `edited` and breaks Claude `drop_block`), **`self.next = next_ticket`** (preventing
     `out/<ticket>_*.txt` collisions), `self.last_good = None`, `self.same_start = false`.
   - **Source for `--fork`:** strictly host-validated `recruiter.state()` in memory (never `work/transcript.json` on
     disk!), specifically `last_good.as_deref().unwrap_or(&context)` with `edited = recruiter.state().accepted_edit`
     and `next_ticket = recruiter.state().next`. `recruiter.state().tail` (holding the unpaired `tool_use` for
     `recruit`) is **never copied**. Forged `user`-role `transcript.json` edits are **blocked** in `auto` mode
     (`v0.3.0`). Forking requires the same `Endpoint`/format.
   - **Transitive, leak-free `work/out/` inheritance:** authorized basenames come **strictly from settled pre-`tail`
     `Record::Begin { out }` entries** (excluding `Phase::Running`'s currently-open `out` file and any unsettled `tail`
     calls, never parsed from model-editable `Seed` JSON), resolved **transitively across host-recorded lineage** via a
     host-validated `inherited_out` basename manifest persisted in `RecruitReady` (so `A1 -> A2 -> A3` chains and
     `--resume` inherit the exact settled union). Each basename is validated as a single path component via
     `openat(O_NOFOLLOW | O_RDONLY | O_NONBLOCK)` + `fstat(S_ISREG)` from the parent's `work/out/` `dirfd` and **always
     copied** into a fresh `O_CREAT | O_EXCL | O_WRONLY | O_NOFOLLOW` (`0600`) file under
     `child/work/out/<ticket>_*.txt` (never hard-linking a shared writable inode), while enforcing the team `work/out/`
     file-count and byte caps. Each peer's `bash` receives `$KALITA_WORK` pointing to its own `work/` directory (and in
     `isolated` mode receives the `User { human: false }` `cwd` notice described in Section 5).
2. **Zero-turn parking (`Stop::Parked` + `Park` enum on `Input::Ran`):**
   - `kalita-core` keeps its existing phases (`Idle`, `Ready`, `Asking`, `Running`) and adds one team-neutral
     `Stop::Parked` (no `Stop::Retired` in core).
   - `Input::Ran` takes `park: Park` (`Park::None | Park::IfQuiet | Park::Always`).
   - **Exact order in `Core::handle` on `Input::Ran`:**
     1. Persist `Record::End { status, item }`.
     2. Check `self.state.cancelled` **first**: if cancelled, skip `edit` and `Park` so `advance()` drains remaining
        `calls` as `RunStatus::NotRun` and emits `Record::Stop { why: Stop::Interrupted }` (`Esc` always wins inside
        `kalita-core`).
     3. Otherwise, apply `Input::Ran.edit` (emitting `Record::Edit` if changed), then evaluate `Park` (treating `Park`
        as `Park::None` when `session.version < 2`):
        - `Park::None` -> normal `advance()`.
        - `Park::IfQuiet` -> check `state.inbox.is_empty()` **first**: if empty, drain remaining `state.calls` as
          `RunStatus::NotRun` and emit `Record::Stop { why: Stop::Parked }` -> `Phase::Idle` (no `Effect::Ask`); if
          non-empty, cancel parking and continue normal `advance()`.
        - `Park::Always` -> unconditionally drain remaining `state.calls` as `RunStatus::NotRun` and emit
          `Record::Stop { why: Stop::Parked }` -> `Phase::Idle` (no `Effect::Ask`).
   - **Per-ticket broker precedence:** `cancelled` (`Esc`) > `retire` (`Park::Always`) > `wait` (`Park::IfQuiet`),
     committed only on `Exit::Code(0)`.
3. **`Esc` protection against `human: false` inbox items (preserving `v1` replay):**
   - Add `has_human_inbox: bool` to `State` (set on `Record::User { human: true }`, cleared in `settle`). In
     `State::apply(Record::Stop)`, preserve `go_on = *why == Stop::Interrupted && !self.inbox.is_empty()` when
     `session.version < 2` (exact `v1` replay compatibility), and for `session.version >= 2` require an active-op
     interrupt: `go_on = *why == Stop::Interrupted && self.has_human_inbox && (matches!(self.phase, Phase::Asking(_))
     || self.cancelled)`. Queued `human: false` peer messages never override `Esc`, and interrupting a held
     `Phase::Ready` peer (`!self.cancelled`) always settles straight to `Phase::Idle`.
4. **Team-neutral pre-`Ask` hold for durable commits (`hold_ask` + `Input::Admit`):**
   - `Core` adds `pub hold_ask: bool` (default `false`, preserving single-agent behavior) and `Input::Admit`, and
     handles `(Input::Interrupt, Phase::Ready)` by emitting `Record::Stop { why: Stop::Interrupted }`.
   - When `hold_ask == true`, `Core::advance` runs `cancelled`, `calls` (`Begin`/`NotRun`), and `Finish` stop checks,
     then pauses in `Phase::Ready` right before the `limits`/`Record::Ask` step.
   - As a result, `Record::End`, `Record::Revert`, `Record::Reply`, and `Record::User` **always commit durably to
     `journal.jsonl` immediately** even when a peer waits for transient budget, turn, or `max_active_members` slot
     contention (never leaving a finished command unjournaled in `Phase::Running` across `kill -9`).
   - Once the host grants a slot and budget/turn reservation (or detects true exhaustion and zeroes `limits`),
     `Core::handle(now, Input::Admit)` runs the `limits` check and atomically emits either `Record::Stop { why:
     Stop::Limit }` or `Record::Ask` + `Effect::Ask(ticket)`.

### 3.3. Coordinator Budget and Turn Admission

Run inside the `kalita` binary under the coordinator mutex before calling `Core::handle(now, Input::Admit)` for any
peer held in `Phase::Ready`:

- **USD budget admission (`team_budget_usd`):**
  - Require `team_budget_usd > 0.0` (finite positive cap; fail closed on `NaN`/`Inf`/`<= 0.0`).
  - When `Option<kalita_core::Price>` is `Some(price)`: estimate conservative `est_cost` from estimated context/input
    tokens priced at `price.cache_write.max(price.input)` plus `max_output_tokens` (including reasoning/thinking output
    caps) priced at `price.output`, with fail-closed `NaN`/`Inf`/< 0 guards.
  - When `Option<kalita_core::Price>` is `None`: skip USD reservation, enforce `team_max_turns` + `team_deadline_s`,
    and propagate `team_cost: Option<f64>` as `None` (never silently `0.0`) across `TeamState`, `kalita-team peers`,
    and UI.
  - **Strict evaluation order** (keeping `$0` endpoints disjoint from exhausted budgets):
    1. **True exhaustion** (`team_spent >= team_budget_usd`, or `active_usd_reservations == 0` with
       `team_spent + est_cost > team_budget_usd`): set `peer.limits.cost = 0.0` (catching even `human: true` resetting
       `run_cost = 0.0`) so `Input::Admit` emits `Stop::Limit` -> recoverable `Idle { Limit }` before `Record::Ask`.
    2. **Fits** (`team_spent + sum(active_usd_reservations) + est_cost <= team_budget_usd`): set
       `peer.limits.cost = f64::INFINITY` (never `peer.state().run_cost + 0.0`, avoiding `Core::advance`'s
       `run_cost >= limits.cost` boundary trap on `$0` endpoints or exact boundaries).
    3. **Transient contention** (`active_usd_reservations > 0 && team_spent < team_budget_usd`): keep the peer held in
       `Phase::Ready` in the coordinator queue until an in-flight `Ask` settles (no false `Stop::Limit`).
- **Symmetric turn admission (`team_max_turns`):**
  - Reserve 1 turn per in-flight `Ask` (`team_turns_used + active_turn_reservations + 1 <= team_max_turns`).
  - **Fits:** set `peer.limits.turns = peer.state().turns.saturating_add(remaining_team_turns)` (strictly greater than
    `peer.state().turns`); after `OperatorTurn`, re-sync `peer.limits.turns =
    peer.state().turns.saturating_add(remaining_team_turns)` for all peers that did not receive `human: true`.
  - **Transient contention** (`active_turn_reservations > 0 && team_turns_used < team_max_turns`): keep the peer held in
    `Phase::Ready` until an in-flight `Ask` settles (in case an in-flight `Ask` faults or cancels without consuming a
    turn).
  - **True exhaustion** (`team_turns_used >= team_max_turns`): set `peer.limits.turns = 0` so `Input::Admit` emits
    `Stop::Limit` -> recoverable `Idle { Limit }`.
- **Deadline gating (`team_deadline_s`):** check active elapsed time (excluding `Paused` intervals, using
  `saturating_sub`) before `Input::Admit`; on expiry, allow any in-flight `Asking`/`Running` call to finish its current
  operation without starting new `Ask`s, and explicitly stop every held `Phase::Ready` peer into `Phase::Idle` via
  `Input::Interrupt` (`Stop::Interrupted` -> recoverable `Paused`, refreshed on `OperatorTurn`) so every `Paused` peer
  satisfies `core.state().phase == Phase::Idle`.
- **Idempotent WAL accounting (`PeerSpend`):** record in-memory reservations only when `Input::Admit`'s `Step.effects`
  contains `Effect::Ask(ticket)` and release them on `Reply`/`Fault`/`Interrupt`. `TeamInit` persists
  `a1_start_ticket` (plus any current-run pre-promotion spend/turn baseline), and on every settled `Reply` the
  coordinator persists an idempotent `TeamRecord::PeerSpend { peer_id, ticket, cost: Option<f64>, turns: 1 }` in
  `team.jsonl` keyed by `(peer_id, ticket)`. Crash recovery restricts `PeerSpend` backfill to `Record::Reply` entries
  whose preceding `Record::Ask.ticket >= peer_start_ticket`, so `team_spent` and `team_turns_used` survive `kill -9`
  without double-counting historical solo turns in `A1`'s `journal.jsonl`.

## 4. Storage Layout, Permissions, and `kill -9` Recovery

```text
project/.kalita/                      # 0700
  .gitignore                          # *
  config.toml                         # 0600; may only tighten caps / disable recruiting
  memory/                             # 0700; durable project graph (v0.6.0)
  cache/                              # 0700; rebuildable indexes
  sessions/                           # 0700
    2026-12-30_task/                  # 0700; A1 stays anchored here for its whole lifetime
      session.lock                    # 0600; flock (O_CLOEXEC)
      team.ref                        # 0600; atomic 1 -> N promotion commit point
      journal.jsonl                   # 0600
      work/                           # 0700; exported as $KALITA_WORK (transcript.json and work/out/)
      home/                           # 0700; A1 per-session $HOME (stays put on 1 -> N)
  teams/                              # 0700
    2026-12-30_01JXYZ/                # 0700
      team.lock                       # 0600; flock (O_CLOEXEC)
      team.jsonl                      # 0600; SINGLE WAL for roster, board, DM, budget, git (v1)
      peers/                          # 0700
        A2/                           # 0700
          journal.jsonl               # 0600
          work/                       # 0700; exported as $KALITA_WORK (transcript.json and work/out/)
          home/                       # 0700
      worktrees/                      # 0700; created lazily only in isolated mode
        A1/
        A2/
```

**Per-peer runtime sockets outside `project/.kalita/`** (portable across Linux and macOS, avoiding `AF_UNIX` `sun_path`
overflow and binding peer identity to an unguessable endpoint):

- Each peer gets its own dedicated `0700` directory with an **unguessable per-peer nonce** (not a predictable `<peer>`
  name) and `0600` socket: `$XDG_RUNTIME_DIR/kalita/<short-run>/<peer-nonce>/broker.sock`, passed to that peer's `bash`
  environment (for example via `KALITA_TEAM_SOCK`). The broker identifies the calling peer strictly from the socket
  endpoint, never trusting a caller-supplied peer ID.
- Enforce a portable `sun_path <= 103` usable-byte cap (`< 104` bytes across macOS's 104-byte and Linux's 108-byte
  `AF_UNIX` limits). Validate `$XDG_RUNTIME_DIR` **even when set** (`openat` + `O_NOFOLLOW`, `fstat` verifying
  `uid == host_euid` and mode `0700`, and verifying full `sun_path <= 103` usable bytes); fall back to a private
  `mkdtemp` `0700` directory (`kalita-*`, never a fixed `/tmp/kalita/` path) — scoping `O_NOFOLLOW` to that created
  private leaf directory and its descendants rather than OS-level symlinks such as macOS `/tmp -> /private/tmp` — or
  fail closed whenever unset, unsafe, or overlong.
- Authenticate every `accept()` portably by **both** peer UID (`SO_PEERCRED` on Linux;
  `getpeereid`/`LOCAL_PEERCRED` + `LOCAL_PEERPID` on macOS verifying `uid == host_euid`) **and** connecting process
  group (`getpgid(peer_pid) == peer_active_pgid` matching that peer's active `bash` PGID). Under same-UID external
  isolation, these per-peer sockets and `ro` policies are coordination and WAL guardrails rather than adversarial OS
  isolation.
- Use bounded length-prefixed JSON wire framing with strict size caps, explicit partial read/write/EOF handling,
  short `SO_RCVTIMEO`/`SO_SNDTIMEO` on the host broker for reading RPC requests (while the `kalita-team` CLI response
  timeout exceeds the `manual` approval timeout), per-peer concurrency cap (1 active RPC + small bounded backlog
  handled outside the coordinator mutex), and gating on active `Phase::Running(ticket)` with `!cancelled`. Every
  pending `manual` approval is tied to `(peer_id, ticket)` so `bash` exit, timeout, `Cancel`, or EOF aborts it
  immediately, and commits require a post-approval re-check of `Phase::Running(same_ticket) && !cancelled` under the
  coordinator mutex.
- All host FDs open `O_CLOEXEC`. Sockets close and unlink immediately on peer exit; on `--resume` after `kill -9`,
  unlink verified stale sockets after acquiring `team.lock`/`session.lock` (or allocate a fresh invocation nonce
  subdir); `kalita clean --teams` / `--all` sweeps stale runtime socket directories.

### Crash Safety (`kill -9`) and Lazy `1 -> N` Promotion

1. **Anchored `A1` without lock-order inversion or staging races:** on first `recruit`, `sessions/<id>/` and
   `sessions/<id>/home/` never move. Because `A1` already holds `session.lock`, the host creates a `.staging-<nonce>`
   directory (`0700`) under `teams/`, creates and locks `team.lock` (`O_CLOEXEC`), writes `TeamInit`, atomically
   renames it into `teams/<run-id>`, and atomically writes `sessions/<id>/team.ref` (`O_NOFOLLOW` + temp + `rename`).
   `team.ref` is the promotion commit point; `kalita clean --teams` and `--resume` acquire strictly non-blocking
   `LOCK_NB` on `team.lock` before touching any `.staging-*` or pre-`team.ref` directory (preventing races with
   concurrent promotion). Every loader validates `run_id`/`peer_id`/`session_id` (`[A-Za-z0-9_-]+`) and opens
   `team.ref` and descendants exclusively via `openat` + `O_NOFOLLOW`.
2. **Single WAL (`team.jsonl`) without split-brain:** peer lifecycle, board mutations (including atomic
   `ClaimReleased`), `PeerMessage`, `PeerSpend`, `PeerProgress`, `DeadlockWake`, `OperatorTurn`, pause/resume, and
   side-effect records persist in atomic chained-checksum batches with torn-tail truncation.
3. **Dual-WAL commit order and side-effect records:**
   - `RecruitBegin -> RecruitReady`: `RecruitBegin` durably persists the initial `handoff` (with deterministic
     `msg_id`, delivered via `Input::User { human: false }` with `msg_id` dedup before the peer's first `Ask`, so
     crashes before first `Ask` never lose `handoff`), and `RecruitReady` persists the host-validated `inherited_out`
     manifest. Crash recovery marks uncommitted `Pending` peers `Failed` (counted against `max_total_members`), bounces
     buffered messages, and prunes partial dirs/worktrees/refs.
   - `IsolatedInit`: commits `base_oid` and initial worktrees (`worktrees/A1`, `worktrees/A2`, ...) after `A1`'s
     recruiting `bash` exits cleanly; crash or failure before `IsolatedInit` marks pending peers `Failed` and leaves
     writer mode unset.
   - `retire` vs `wait` dual-WAL order: for `retire` (terminal), persist `PeerRetired`, atomic `ClaimReleased`, and any
     unread-on-`retire` bounce notices in the **same atomic `team.jsonl` WAL batch** **before** committing
     `Record::End` + `Stop::Parked` to `journal.jsonl`; for `wait`, commit `Record::End` + `Stop::Parked` to
     `journal.jsonl` under the coordinator mutex, then persist `PeerWaiting` in `team.jsonl`.
   - `SyncBegin -> SyncEnd` and `MergeBegin -> MergeEnd`: before mutating `worktrees/<peer>`, `sync` snapshots the
     peer's pre-sync state into `pre_sync_tree` (via temp `GIT_INDEX_FILE` + `git write-tree`) and persists
     `SyncBegin { peer_id, old_base, target_tip, pre_sync_tree }`, then persists `SyncEnd { peer_id, base_oid:
     target_tip, conflicts }` advancing `peer.base_oid = target_tip` even when conflict markers are written (so
     post-resolution `submit` passes strict `old_tip == peer.base_oid` CAS). On `SyncBegin` crash recovery, recover
     deterministically from `(old_base, pre_sync_tree, target_tip)` — either completing the merge and writing
     `SyncEnd`, or restoring `worktrees/<peer>` cleanly from `pre_sync_tree` without advancing `peer.base_oid` and
     moving the peer to `Paused`. Because `submit` enforces strict fast-forward CAS (`old_tip == peer.base_oid`),
     `MergeBegin` recovery checks actual `refs/heads/kalita/team-<run>` OID — if `actual == new_tip`, record
     `MergeEnd` and advance `peer.base_oid = new_tip` (anchoring subsequent dirty checks strictly to `peer.base_oid`,
     never asserting `worktrees/<peer> == new_tip` or running `git reset --hard`); if `actual != new_tip`, leave
     `peer.base_oid` unchanged (`submit` fails cleanly or requires `sync` if another peer advanced the tip).
4. **Recovery and cleanup:** resuming a crashed run validates trust and IDs, runs `Core::recover` across **all
   non-terminal peers** (`Active`, `Waiting`, `Pending`, etc.), persists `RunPaused { at }` in `team.jsonl` (suspending
   `Waiting` `--timeout` timers and gating deadlock resolution on `!run_paused` until explicit operator resume), moves
   any peer with `Stop::Crash`, previously `Active`, or unmatched `Stop::Parked` to `Paused` in `team.jsonl`, marks
   uncommitted `Pending` peers `Failed`, prunes leftover Kalita-owned worktrees for peers already `Retired` or `Failed`
   in `team.jsonl`, backfills missing `PeerSpend` records only for `Record::Reply` entries whose preceding
   `Record::Ask.ticket >= peer_start_ticket` (using `TeamInit.a1_start_ticket` for `A1`), and never auto-restarts peers
   in the background. `kalita clean --teams` (included in `--all`) uses `LOCK_NB`, deletes via `openat` + `O_NOFOLLOW`,
   sweeps stale runtime socket dirs, and prunes **only Kalita-owned worktrees** (verifying each metadata path resolves
   inside `project/.kalita/teams/<run-id>/worktrees/`, never running blanket `git worktree prune`).

## 5. Workspace Modes, `1 -> N` Transition, and Host Git

**Mutual exclusion of writer modes:** a single team run **never mixes `shared` and `isolated` RW writers**. `ro` peers
are compatible with either mode.

1. **`shared` + `ro` (default zero-ceremony `1 -> N`):**
   - `A1` and `rw` peers work directly in `project/` and coordinate via board `claim` notes; `ro` peers also read
     `project/` with broker-enforced read-only privileges (no `claim`, no `submit`, no `kalita-mem` writes); each peer
     keeps its own `home/` and `work/` directories under `.kalita/`. Once a `shared` peer is recruited,
     `--workspace isolated` is refused for that run.
2. **`isolated` + `ro` (chosen on the first `recruit --workspace isolated` in a git repo):**
   - **Deferred `IsolatedInit` and `Pending` batch semantics:** on the first `recruit --workspace isolated`, the broker
     validates policy/repo (counting `A1`, all pending `isolated`/`ro` peers, and all pre-existing non-terminal `ro`
     peers against `max_isolated_worktrees >= 2` and failing closed if insufficient slots), writes `RecruitBegin`, and
     returns a reserved `Pending` `peer_id`. Multiple `recruit --workspace isolated` (and `--workspace ro`) calls in
     the same `bash` batch all initialize together in one `IsolatedInit` (`worktrees/A1`, `worktrees/A2`, ..., bounded
     by `max_isolated_worktrees`). While `IsolatedInit` is pending, **all** `recruit --workspace ro` calls run-wide
     (from any peer) are gated against the pending `max_isolated_worktrees` count and enrolled in the `IsolatedInit`
     barrier (or refused/deferred until `IsolatedInit` settles), preventing oversubscription or unmigrated `ro` peers.
     Once `isolated` is pending in the batch, a same-call `recruit --workspace shared` is rejected immediately;
     same-call `send <pending>` buffers in `team.jsonl` until `RecruitReady`; same-call `wait` does not trigger
     deadlock while `Pending` peers exist. If `A1`'s recruiting `bash` exits non-zero, times out, hits `OutputLimit`,
     or is cancelled (`Esc`), pending `IsolatedInit` aborts, pending `peer_id`s become `Failed` (counted against
     `max_total_members`), buffered messages bounce, and writer mode stays unset. On `Exit::Code(0)`, `IsolatedInit`
     commits `base_oid` and peer worktrees; `Session.root` (`Record::Open.root`) remains `project/`, while on its next
     `bash`, `A1`'s `cwd` switches to `worktrees/A1` (`project/` is never mutated), accompanied by a
     `User { human: false }` notice to `A1` (and to `--fork`ed `isolated` peers) stating their `cwd` is
     `worktrees/<peer>` so earlier absolute `project/` paths in context do not cause direct writes to `project/`.
   - **`ro` peers in `isolated` mode:** run in a detached snapshot worktree of `refs/heads/kalita/team-<run>`
     (`project/` untouched, counted against `max_isolated_worktrees`, with broker-enforced `ro` privileges disallowing
     `submit`, `claim`, and `kalita-mem` writes), refreshed on spawn/wake or on demand via `kalita-team sync`. Any
     non-terminal `ro` peer recruited before the first `recruit --workspace isolated` is counted by `IsolatedInit`,
     migrated to a snapshot worktree of `kalita/team-<run>` at tip `T` on its next `bash` or `sync`, and records an
     atomic `WorktreeAttached { peer_id, base_oid: T }` (or `SyncEnd`) update in `team.jsonl` advancing
     `peer.base_oid = T`.
   - **Disciplined host `git` operations and scrubbed child environments:**
     - Scrub all configured `key_env` variables from **every** non-provider host child process (`bash`, host `git`,
       `$EDITOR`), and run every host `git` subprocess (`IsolatedInit`, `sync`, `submit`, `kalita clean --teams`) in a
       killable process group with a timeout, `GIT_TERMINAL_PROMPT=0`, and defensive CLI flags: `--no-pager
       -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.sshCommand=false -c protocol.ext.allow=never -c
       gc.auto=0` plus neutralized `filter.*`/`diff.*`/`merge.*` drivers (or filter-free plumbing such as temp
       `GIT_INDEX_FILE` + `git write-tree` / `git merge-tree`) so repository hooks and drivers never execute as host
       children or before `manual` approval.
     - Create peer worktrees via `git worktree add --detach` under `project/.kalita/teams/<run-id>/worktrees/<peer>/`
       without mutating the user's `HEAD`, index, or working tree in `project/`.
     - During `IsolatedInit`, snapshot the initial working state onto `refs/heads/kalita/team-<run>` (handling unborn
       `HEAD` by creating an orphan root commit without touching user `HEAD`), unconditionally excluding `.kalita/` and
       honoring `.gitignore` and `<commondir>/info/exclude` so ignored local credentials (`.env`, `.npmrc`, keys) are
       never staged or committed. Scan modified and untracked working-tree files for secrets before committing using
       FD-pinned traversal (`openat(O_NOFOLLOW | O_NONBLOCK)`), `fstat(S_ISREG)`, and a bounded file-size cap (so
       FIFOs, devices, oversized files, or escaping symlinks cannot hang the broker or read outside the workspace),
       refusing `IsolatedInit` if secrets are detected.
     - Remove only Kalita-owned worktrees (verified inside `project/.kalita/teams/<run-id>/worktrees/`) on peer exit,
       clean completion, `--resume` cleanup of already `Retired`/`Failed` peers, or `kalita clean --teams`.
   - **`kalita-team sync`:** before mutating `worktrees/<peer>`, computes and persists `pre_sync_tree` (via temp
     `GIT_INDEX_FILE` + `git write-tree`) in `SyncBegin { peer_id, old_base, target_tip, pre_sync_tree }`. For `rw`
     peers, performs a 3-way merge of `refs/heads/kalita/team-<run>` (`target_tip`) against `old_base`, writing updated
     files or standard conflict markers while preserving `.gitignore` and non-conflicting untracked files, then commits
     `SyncEnd` advancing **`peer.base_oid = target_tip` even when conflict markers are written** (so post-resolution
     `submit` passes strict `old_tip == peer.base_oid` CAS). For `ro` peers, performs a read-only fast-forward snapshot
     refresh to `target_tip` and commits `SyncEnd` advancing `peer.base_oid = target_tip`.
   - **`kalita-team submit` (immutable snapshot first, direct blob scan, & strict fast-forward CAS):** snapshots
     `worktrees/<peer>` into an immutable git tree/commit OID **first** (via temp `GIT_INDEX_FILE` + `git write-tree` +
     `git commit-tree` parented on `peer.base_oid`, unconditionally excluding `.kalita/` and honoring
     `.gitignore`/`info/exclude`), then secret-scans that immutable commit's blobs directly (eliminating
     scan-to-snapshot TOCTOU) **before** requesting TUI approval. Ties the pending approval to `(peer_id, ticket)`,
     releases the coordinator mutex while waiting, and after approval re-checks
     `Phase::Running(same_ticket) && !cancelled` under the coordinator mutex before advancing
     `refs/heads/kalita/team-<run>` via **strict fast-forward `git update-ref` CAS requiring
     `old_tip == peer.base_oid`** (`MergeBegin`/`MergeEnd`). If `kalita/team-<run>` advanced before or during approval
     (`old_tip != peer.base_oid`), `submit` refuses factually and instructs the peer to run `kalita-team sync` first —
     ensuring the `manual` approval diff matches the exact landed commit. All dirty checks (`retire`, dirty-`Idle`,
     `sync`) anchor strictly to `peer.base_oid` (never asserting `worktrees/<peer> == new_tip` or running
     `git reset --hard`).
   - **Clean branch output, dirty-`Idle` guard, and lazy worktree recreation:**
     - All submitted peer commits integrate onto `kalita/team-<run>` without mutating `project/`.
     - **Dirty `Idle { Done }` guard (all `rw` peers):** if any `rw` peer transitions to `Idle { Done }` with edits
       relative to `peer.base_oid` in its worktree, the host wakes it with a factual reminder (capped at **2 retries**;
       if still dirty after 2 reminders, the peer transitions to `Paused` and alerts the operator).
     - Clean `retire` (verified again after `Executor::run` exits relative to `peer.base_oid`, or with `--discard`) /
       `Failed` prunes only that Kalita-owned worktree.
     - On **clean completion** (never while suspended/paused), remaining Kalita-owned peer worktrees are pruned and the
       operator receives `kalita/team-<run>` plus diff summary (`git diff` / `git merge` at will).
     - **Lazy worktree recreation:** when a follow-up turn or `send` wakes a pruned `Idle { Done }` peer, the host
       validates that `refs/heads/kalita/team-<run>` still matches the last recorded tip OID `T` in `team.jsonl`
       (failing closed if deleted or externally mutated), enforces `max_isolated_worktrees`, lazily recreates
       `worktrees/<peer>` via `git worktree add --detach` at `T`, and persists an atomic
       `WorktreeAttached { peer_id, base_oid: T }` (or `SyncEnd`) WAL record advancing `peer.base_oid = T`.

## 6. Token Economics and KV Cache (Doctrine #7)

1. **Identical team prefix:** `Session.system` and `Session.tool` are **byte-identical** across all peers; `peer_id`
   and `handoff` append at the tail as `User { human: false }`, giving near-free prefix cache hits on `--fork`.
2. **Board edits over history edits:** editing/deleting board notes updates all future readers via append-only `search`
   without invalidating any peer's KV-cache prefix.
3. **`wait` + `plan(cold = true)`:** when a peer's `wait` exceeds `cache_ttl_s`, the host runs
   [`kalita_core::plan`](../crates/kalita-core/src/plan.rs) with `cold = true` strictly while `Phase::Idle` and
   **before** delivering the wake message, honoring `Endpoint.price` and `Endpoint.unload` (`Off` / `Count` / `On`) —
   in `Count` mode emitting only `Event::Unload { applied: false }` without triggering Claude `drop_block`.

## 7. Policy, Limits, and Safety (Doctrine #6, #8, #12, #13, #17)

OS and host isolation comes from the external environment (dedicated PC, VM, Docker/Podman container, devcontainer, or
CI runner) rather than an embedded sandbox. Under same-UID external isolation, per-peer sockets and `ro` policies act
as coordination and WAL guardrails rather than adversarial OS isolation. Within that environment, the host broker and
coordinator enforce policy, caps, trust boundaries, and data hygiene:

- **Config trust boundary (`~/.config/kalita/` vs `.kalita/config.toml`):** all caps and policies (`max_active_members`
  default `4`, `max_total_members` default `16`, `max_isolated_worktrees`, `team_budget_usd` inheriting `Limits.cost`,
  `team_max_turns`, `team_deadline_s`, allowed workspace modes, `allow`/`ask`/`deny` rules for `recruit`/`submit`,
  board/DM/WAL quotas) live in user config with strict lower bounds (`max_total_members >= 1`,
  `max_active_members >= 1`, `max_active_members <= max_total_members`, `max_isolated_worktrees >= 2` required for
  `isolated` mode, `team_budget_usd > 0.0`). Project `.kalita/config.toml` may **only tighten** them (or set
  `max_total_members = 1`).
- **Unfamiliar `.kalita/teams/` trust (Doctrine #13):** `$XDG_STATE_HOME/kalita/` confirmation covers `.kalita/teams/`;
  foreign team runs from cloned repos never open or auto-resume without explicit operator approval and **fail closed in
  non-TTY headless/CI runs**.
- **Broker-enforced policy gate:** `manual` mode defaults `recruit` and `submit` to `ask` (failing closed without a
  TTY). Policy checks execute **inside the host broker RPC handler** (keyed to the peer's unguessable
  `<peer-nonce>/broker.sock` verified portably by peer UID and active `bash` PGID), preventing accidental bypasses via
  shell wrappers or scripts. Approval prompts display the full ANSI/OSC/C0-sanitized RPC payload (`recruit` flags +
  `handoff`; `submit` title + touched-file/diff summary). Every pending approval is tied to `(peer_id, ticket)` so
  `bash` exit, timeout, `Cancel`, or socket EOF immediately aborts it, and commits require a post-approval re-check of
  `Phase::Running(same_ticket) && !cancelled` under the coordinator mutex. The `bash` command timeout stays active
  during `manual` approval wait alongside a bounded approval timeout (exceeded by the `kalita-team` CLI response
  timeout): if `bash` times out while waiting for approval, the pending approval aborts and neither `submit` nor
  `recruit` commits. For `submit`, the immutable snapshot OID + direct blob secret scan + strict fast-forward CAS
  ensure the approved diff matches the exact landed commit.
- **Monotonic privileges on `recruit`:** recruited peers inherit and cannot weaken `ro`/`rw` tier, `manual` mode, or
  approval rules.
- **ID validation, DoS caps, secret redaction, and sanitization:** host-generated IDs (`run_id`, `peer_id`,
  `session_id`) are strictly validated against `[A-Za-z0-9_-]+`. Payload caps (`<= 4 KB` note/`handoff`/`send`/
  `retire`, `<= 1 KB` `wait`, `<= 200 B` `submit --title`), per-call/per-peer rate and count quotas on **all** RPC
  verbs (including `recruit`, `submit`, `sync`, `board`, `send`, `wait`, `retire`, `peers`), bounded per-peer `inbox`
  message/byte cap with factual backpressure (bypassed only by unread-on-`retire` bounces), active board caps
  (`max_board_notes`, `max_board_bytes` tracking `edit` net deltas), total per-run WAL mutation caps
  (`max_team_wal_records`/`max_team_wal_bytes`), and team `work/out/` file-count and byte caps protect coordinator
  state. Secret redaction runs before persisting to `team.jsonl` (board, logged `--scope`, `PeerMessage`, `handoff`,
  `wait --note`, `retire --note`) and `submit --title`, alongside the `IsolatedInit`/`submit` file secret scanner.
  ANSI/OSC/C0 sanitization cleans every broker string and git conflict filename before TUI/CLI display.

## 8. Interface (`kalita-tui` and Headless CLI)

- **TUI (`kalita-tui` defining and rendering `UiEvent`, independent of `kalita-team` and `kalita-host`):**
  - Identical to `v1.0.0` while `N = 1` (no dashboard chrome).
  - For `N > 1`, the status bar adds a compact priority-truncated block (`team 3/4 · total 5/16 · $1.18/$5.00`) that
    never hides `auto`/`manual`.
  - Brief lifecycle markers appear in the primary stream (`[team] A1 recruited A2 (fork, shared)`,
    `[team] A2 retired`).
  - Compact peer switcher (all statuses `Pending`/`Active`/`Idle`/`Waiting`/`Paused`/`Retired`/`Failed`, explicit
    resume of `Paused` peers, per-peer draft and scroll preservation, background render throttling) and
    ANSI/OSC/C0-sanitized board inspector (with edit history toggle).
  - Non-intrusive `manual` approval queue covering all peers' commands and broker-gated `recruit`/`submit` requests
    (displaying `peer_id` and the full ANSI/OSC/C0-sanitized command or RPC payload/diff summary without stealing focus
    when the input box has text).
- **Headless CLI:**
  - When `N > 1`, progress/event lines stream to `stderr` prefixed with `[peer:<id>]`, while `stdout` emits only the
    final completing peer's answer for clean piping.
  - Exit codes: `0` on clean completion (`Idle { Done }` / `Retired`), non-zero on budget/deadline exhaustion, `Denied`,
    `Paused` termination, or all-`Failed` termination.
  - Any unfamiliar `.kalita/teams/` directory or `manual`/`ask` prompt (command, `recruit`, `submit`) without a TTY
    fails closed (`Denied`).

## 9. Verification and Tests (`v2.0.0`)

1. **`kalita-team` (100% line coverage in `justfile`, pure deterministic property tests):**
   - `TeamState` invariants: duplicate `peer_id`, invalid ID format, `u64::MAX` ID overflow rejection, `Pending`
     commit/abort, `RecruitReady` without `RecruitBegin`, `send` refusal on `Paused`/`Idle { Limit|Truncated|Refused }`
     /`Retired`/`Failed`/self, double `retire`, FIFO `max_active_members` queue (covering both `RecruitReady` and
     woken peers) + coalescing flush on `active == 0`, transient budget/turn contention vs true exhaustion,
     `NaN`/negative caps, `Option<kalita_core::Price> == None` + `team_max_turns`, `PeerSpend` idempotency,
     `DeadlockWake`/`PeerProgress` pure-fold determinism (numeric ordinal `A2 < A10`, `A1` in 3-wake cap, `!run_paused`
     gating after `Esc`/crash/suspended runs with `Waiting` timers suspended), `WorktreeAttached` `base_oid` updates,
     backward-clock `saturating_sub`, `OperatorTurn`, total `kalita_core::Stop` mapping.
   - Board & DM invariants: tombstone rejection, `--rev` CAS, overlapping component-prefix `claim` detection, atomic
     `claim` release on `Retired`/`Failed`, `rw` own-`claim` vs shared-`note` rules, `ro` permission matrix (`note`
     only, own notes only), active + total WAL mutation caps, `send` rate caps, `inbox` backpressure (bypassed on
     unread bounce), and `PeerMessage` `msg_id` deduplication.
2. **`kalita-core` (100% line coverage, crash property tests):**
   - `VERSION = 1 -> 2` compatibility: live `Input::Open` restricted to `VERSION`, `1..=VERSION` replay rejecting
     `2 -> 1` downgrades and rejecting both `Record::Seed` and `Stop::Parked` in `v1` logs, `Phase::Idle` `1 -> 2`
     upgrade on `--resume` (with broker fail-closed on `A1.session.version < VERSION`), and `Park` guard on `v1`.
   - `Record::Seed`: `accepted_edit == edited`, `next == next_ticket`, `next_ticket < u64::MAX`, `session.version >= 2`
     (future-replay safe), non-empty pristine-state checks, `tail` excluded.
   - `Input::Ran { park }` & `hold_ask` / `Input::Admit`: `cancelled` beating `edit` and `Park`, `edit` applied before
     `Stop::Parked`, `inbox` checked before draining `calls` as `NotRun`, zero extra `Effect::Ask`, `Phase::Ready`
     durability across `kill -9`, `v1` `go_on` replay compatibility vs `v2` `go_on` (`has_human_inbox && (Asking ||
     cancelled)`), `Input::Interrupt` settling held `Phase::Ready` peers to `Phase::Idle` (including on `Esc` and
     `team_deadline_s`), and `Esc` with `human: false` in `inbox`.
3. **Host, policy, and `kill -9` integration tests (with fake model):**
   - `kill -9` WAL fault injection: `1 -> 2` promotion pre/post `team.ref` (plus concurrent `kalita clean` staging
     race), `IsolatedInit` commit/abort/crash, `RecruitBegin..Ready` (durable `handoff`), `SyncBegin..End` (crash
     recovery from `pre_sync_tree` and `SyncEnd` advancing `peer.base_oid = target_tip` even with conflict markers),
     `MergeBegin..End` (strict fast-forward CAS advancing `peer.base_oid` when `actual == new_tip`, refusing stale base
     to require `sync`), torn `team.jsonl` tails, watermarked `PeerSpend` backfill (`ticket >= peer_start_ticket`),
     atomic `PeerRetired`+`ClaimReleased`+unread-bounce WAL batch and `msg_id` dedup, `RunPaused` + `Paused` recovery
     across all non-terminal peers (preventing `Waiting` deadlock auto-wake and pruning leftover worktrees for already
     `Retired`/`Failed` peers), stale socket cleanup on `--resume`, and `kalita clean --teams` under `LOCK_NB`
     (Kalita-only worktree pruning).
   - Policy, broker, and hygiene tests: unguessable `<peer-nonce>/broker.sock` + portable UID/PGID authentication,
     `sun_path <= 103`-byte cap and invalid/overlong `$XDG_RUNTIME_DIR` fallback (`mkdtemp` leaf-scoped `O_NOFOLLOW`),
     `sh -c` broker RPC bypass in `manual`/headless -> `Denied`, pending `(peer_id, ticket)` approval abort on `bash`
     exit/timeout/`Cancel`/EOF plus post-approval re-check, `ro -> rw` refusal, `.kalita/config.toml` cap raising ->
     refusal, rejecting `board post --scope` traversal/`.git`/`.kalita/`/escaping symlinks, redacting secrets written to
     `team.jsonl` (`board`, `--scope`, `PeerMessage`, `handoff`, `wait --note`, `retire --note`) and `submit --title`,
     scrubbed `key_env` and defensive host `git` flags (repo hooks never run), gitignored credential exclusion and
     FD-pinned `IsolatedInit` / direct-blob `submit` secret rejection (zero secrets committed to `kalita/team-<run>`),
     transitive `A1 -> A2 -> A3` settled `work/out/` fresh-file copy inheritance (no hard links, no live output leak or
     path smuggling), unfamiliar `.kalita/teams/` confirmation (failing closed without a TTY), `0700`/`0600` perms, and
     > 120-byte repo path.
   - Workspace e2e tests: `shared`/`isolated` mutual exclusion (including same-batch pending and run-wide `ro` gating
     while `IsolatedInit` is pending), pre-existing `ro` peer migration (`WorktreeAttached` advancing `peer.base_oid`)
     and slot counting on `IsolatedInit`, `isolated` + `ro` RO snapshot + `sync`, `IsolatedInit`/`--fork` `cwd` notice
     while `Session.root` stays `project/`, unborn `HEAD`, post-conflict-resolution `submit` passing strict CAS, dirty
     `retire` post-exit re-check refusal relative to `peer.base_oid` without `--discard`, dirty `Idle` 2-retry cap ->
     `Paused` across all `rw` peers (plus suspended-run `RunPaused` blocking sibling `Waiting` auto-wake),
     suspended/paused runs preserving worktrees, clean completion pruning + lazy worktree recreation (refusing
     deleted/mutated ref and persisting `WorktreeAttached`), and full `1 -> N -> 1` producing clean branch
     `kalita/team-<run>` without mutating `project/`.
4. **Automated TUI & headless tests (`PTY`/`vt100`):** multi-peer output floods with background throttling, narrow
   status-bar truncation preserving `auto`/`manual`, ANSI/OSC/C0 injection via board/DM/`submit`, multi-peer `manual`
   queue (commands + `recruit`/`submit`) preserving focus, and headless `stderr`/`stdout` separation.
5. **Repo tooling (`v2.0.0`):** enforce `kalita-team` purity in `scripts/check_repo_rules.py`, add `-p kalita-team` to
   `justfile` (`cover`), add `team` to `SCOPES` (`CONTRIBUTING.md`, `changelog/README.md`,
   `scripts/check_changelog.py`, `scripts/check_commit_msg.py`), and record `breaking = true` in `changelog/` on the
   `VERSION` bump.
