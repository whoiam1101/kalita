# Self-Managing Agent Teams

English | [Русский](team.ru.md)

Design specification for Kalita's seamless multi-agent coordination (`kalita-team`), planned for `v2.0.0`.
Inspired by *Self-Managing Agent Teams Achieve Collective Intelligence* (`arXiv:2612.34628v1`, Dec 2026) and adapted
to [DOCTRINE.md](../DOCTRINE.md), [docs/architecture.html](architecture.html), and [docs/memory.md](memory.md).

## 1. Product Goal: Zero-Ceremony `1 -> N -> 1` Elasticity

Operators never have to launch a separate swarm mode or configure fixed roles:

1. Start `kalita` normally and give a task.
2. Every run starts with **one agent (`A1`)** inside the standard `bwrap` sandbox. Simple or sequential tasks stay at
   `N = 1` with zero extra token, process, branch, or disk overhead.
3. `Session.system` (~200 words) stays **strictly static** (Doctrine #7, immutable for `State::can_open`): 2–3 factual
   lines mention the `kalita-team` CLI inside `bash`, with no prescribed roles, workflows, or **mutable limits**.
   Current caps and team state appear in the factual harness meter (`human: false`), `kalita-team peers`, and broker
   responses.
4. Whenever `A1` decides the task benefits from parallel work or independent verification, **the agent calls
   `kalita-team recruit ...`**. The host lazily promotes the session into a team run (`1 -> N`); equal peers coordinate
   via the mutable shared board and direct messages, `wait`, `wake`, and `retire`, and the team collapses cleanly.
5. While `N = 1`, the UI matches `v1.0.0`. When `N > 1`, the status bar shows a compact team summary and total `$`.

### Lifecycle, Termination, and Follow-Up Turns

- **`TeamState` peer statuses:** `Active`, `Idle { stop }`, `Waiting { until }`, `Paused`, `Retired`,
  `Failed { reason }`.
- **FIFO runnable queue (`max_active_members`):** `max_active_members` bounds concurrent `Asking`/`Running` peers.
  Peers waking from `Waiting`/`Idle` enter a coordinator FIFO runnable queue and claim an execution slot as one frees,
  so wakeups never breach `max_active_members` or fail spuriously.
- **Total `kalita_core::Stop -> TeamState` mapping:**
  - `Stop::Done` -> `Idle { Done }` (frees execution slot; remains wakeable by `send` or human input; open `claim`
    notes show `owner_state=idle` in `board search`).
  - `Stop::Parked` (from `kalita-team wait`) -> `Waiting { until }` (frees execution slot).
  - `Stop::Parked` (from `kalita-team retire`) -> `Retired` (atomically releases all open `claim` notes in the same
    WAL batch; frees slot; irreversible).
  - `Stop::Limit | Stop::Truncated | Stop::Refused` (plus team-wide `team_budget_usd` / `team_max_turns` /
    `team_deadline_s`) -> **recoverable** `Idle { stop }` / `Paused` (`claim` notes show `owner_state=paused`; live
    sessions stay intact so the operator can renew budget via `OperatorTurn`).
  - `Stop::Overflow` -> host runs normal fallback unloading (`v0.3.0`) first; only unrecoverable overflow enters
    terminal `Failed { Overflow }` with automatic `claim` release and factual notice to waiting peers.
  - `Stop::Fault` or incomplete `RecruitBegin` -> terminal `Failed { reason }` with automatic `claim` release and
    factual notice to waiting peers.
  - `Stop::Interrupted` -> `Paused` (on `Esc`; open `claim` notes stay until resume or run completion).
  - `Stop::Crash` (from `Core::recover` after `kill -9`) -> run transitions to `Paused`; operator inspects peer states
    and resumes explicitly.
- **Normal completion:** a run completes when zero `Active` and zero `Waiting` peers remain (all peers are `Idle`,
  `Paused`, `Retired`, or `Failed`).
  - If `A1` is `Waiting` and no other `Active` peers remain, the host wakes `A1` with
    `[team] no other active peers remain` so `A1` can verify and answer the operator.
  - If `A1` retired early, the team keeps running until the last active peer finishes; its final reply (plus a brief
    board/branch summary) is presented to the operator.
- **Deadlock resolution:** if `active == 0` and `waiting > 0` (even with `--timeout` timers set, since no worker is
  running), the host deterministically wakes exactly one peer — longest waiting, tie-broken by lowest `peer_id` — with
  `human: false` note `[team] deadlock: no active workers remain`. After 3 consecutive zero-progress deadlock wakes
  (no file edits, board mutations, or `submit` calls), the run transitions to `Paused` and alerts the operator.
- **Follow-up human turns:**
  - If a non-terminal (`Idle`/`Waiting`/`Paused`) root or last-answering peer exists, `human: true` input routes to it
    (or any non-terminal peer chosen in TUI).
  - If **all** peers are `Retired`/`Failed` (`N -> 0`), a follow-up human turn opens a fresh session with a brief
    `human: false` summary of the finished run (`team_run_id`, branch, remaining board notes).
  - Each `human: true` turn writes one `OperatorTurn` epoch to `team.jsonl`, refreshing `team_budget_usd` and
    `team_max_turns` **once** per operator message; board state in `team.jsonl` and `max_total_members` persist within
    the run until a new session starts.
- **Interrupt (`Esc`):** the host sets `Cancel` on all active peers (`Asking`/`Running`), kills all child process
  groups (`bwrap` and broker `git` subprocesses: `SIGTERM` -> 500 ms -> `SIGKILL`), **drains/aborts all in-flight
  broker RPCs**, transitions non-terminal peers to `Paused`, and returns control to the operator.

## 2. SMAT Primitives over One `bash` Tool

Doctrine #3 stays intact: `Session.tool` remains solely `bash`. A read-only sandbox CLI `kalita-team` (separate thin
binary/wrapper, distinct from the pure `crates/kalita-team` library) talks to the host broker over a `0600` Unix
socket. SMAT's `wake` and direct messaging collapse into one `send` primitive, and board types simplify to `claim` and
`note` so models memorize fewer verbs with zero ambiguity.

Both `run_id` and `peer_id` (`A1`, `A2`, ...) are **strictly host-generated** safe ASCII identifiers (`[A-Za-z0-9_-]`),
never model-chosen.

### 2.1. Team Structure and Direct Messaging

| Command | Effect and semantics |
|---|---|
| `kalita-team recruit --fork\|--fresh [--workspace shared\|isolated\|ro] --note "<handoff>"` | Spawns an equal peer without blocking the recruiter. Default `--workspace`: matches the run's writer mode (`shared` or `isolated`) for `rw` peers, strictly `ro` for `ro` peers (`shared`/`isolated` fail closed). Cap `handoff <= 4 KB`. Returns `peer_id` or a factual refusal (`max_total_members`, `team_budget_usd`, `team_max_turns`, `team_deadline_s`, `--no-sandbox`, mixed-workspace refusal, or policy `Denied`). |
| `kalita-team wait [--timeout <sec>] [--note "<reason>"]` | Records pause intent (`--timeout` capped at `1..=3600` s; `--note <= 1 KB`). Committed to `Waiting` in the WAL **only after the current `bash` exits cleanly (`Exit::Code(0)`) and `inbox` is empty**. |
| `kalita-team send <peer_id> --body "<text>"` | Unifies SMAT `wake` and direct messaging (`<= 4 KB`, `human: false`, sender tier tag `from=<id>(rw\|ro)`). Persists `TeamRecord::PeerMessage { msg_id, .. }` to `team.jsonl` before returning `OK` (without writing prematurely to `journal.jsonl` since `Core::handle(Input::User)` synchronously emits `Ask`), wakes `Waiting`/`Idle` recipients with 200 ms coalescing in the coordinator, or appends to `inbox` if `Active`. Errors on `Retired`/`Failed`/unknown recipients; delivery watermarks / `msg_id` dedup against `journal.jsonl` prevent duplicate delivery after `kill -9`; unread messages on a newly `Retired` recipient bounce back a `human: false` notice. |
| `kalita-team retire [--discard] [--note "<summary>"]` | Records irreversible exit intent (`--note <= 4 KB`). In `isolated` mode, rejects dirty/unsubmitted worktrees unless `--discard` is passed. Committed to `Retired` with atomic `claim` release **only after `bash` exits cleanly (`Exit::Code(0)`)**. |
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
| `kalita-team board post --type claim\|note [--scope <rel-path>] --body "<text>"` | Publishes an entry (`<= 4 KB`); returns `note_id` and any overlapping active `claim`s when `--type claim --scope` is set. `--scope` is validated component-wise with `openat` + `O_NOFOLLOW` inside project root (rejecting `..`, symlinks, and `.kalita/`). |
| `kalita-team board search [<query>] [--type claim\|note] [--author ...] [--limit N]` | Searches **active (non-deleted)** latest versions only, guaranteeing zero outdated/released `claim` retrievals. |
| `kalita-team board edit <note_id> --body "<text>"` | Updates an active entry in place; rejects edits to deleted entries (tombstone monotonicity). |
| `kalita-team board delete <note_id>` | Marks an entry deleted from all future `search` calls (audit history remains in WAL). |

**Unambiguous `ro` peer board matrix:**

- `ro` peers may post **only** `--type note` (never `claim`).
- `ro` peers may `board edit` / `board delete` **only their own notes**.

### 2.3. Broker Git (`isolated` Mode Only)

- `kalita-team sync` and `kalita-team submit --title "<msg>"` (`<= 200 B`) — available only to `rw` peers in `isolated`
  (`git worktree`) mode (Section 5).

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

- **`kalita-core`**: pure single-session state machine (`Idle`, `Asking`, `Running`), journal, `plan`, and port traits.
  Unaware of teams, peers, or boards.
- **`kalita-team`** (added only in `v2.0.0`): pure library (`forbid(unsafe_code)`, zero `std::fs`, `std::process`,
  `std::net`, `std::env`, clocks, or `async` — enforced in `scripts/check_repo_rules.py` and 100% line coverage in
  `justfile`). Depends **only** on `kalita-core`.
  - Single pure fold `TeamState::apply(&TeamRecord)` over versioned `team.jsonl` (`TEAM_SCHEMA_VERSION = 1`): peer
    lifecycle, board mutations (`BoardPosted`, `BoardEdited`, `BoardDeleted`, atomic `ClaimReleased`), `PeerMessage`,
    `OperatorTurn`, and WAL records (`IsolatedInit`, `RecruitBegin`/`Ready`, `MergeBegin`/`End`).
  - Self-contained safe-Rust lexical search over active board notes (tokenization + BM25/trigrams, ~100 lines, zero
    dependency on `kalita-memory`).
  - Explicit `now: Millis` passed from outside; deadline accounting excludes `Paused` intervals.
- **`kalita-host`**: single-peer runtime, `bwrap` sandbox, `bash` runner, disk journal, hardened `git worktree`
  primitives, and `0600` Unix-socket broker transport accepting a minimal handler trait (never imports `kalita-team` or
  `kalita-memory`).
- **`kalita` binary**: sole home of the multi-agent coordinator (driving N `kalita-host` runners, the FIFO runnable
  queue, and `TeamState` under a coordinator mutex), broker RPC dispatch (`mem` / `team` / `board` / `git`), budget
  reservations, and the outer UI envelope (`UiEvent`) for `kalita-tui`.
- **`kalita-tui`**: renders `UiEvent` (peer streams, team status, board view, `manual` approval queue) with zero
  dependency on `kalita-team` or `kalita-host`.

### 3.2. Minimal `kalita-core` Extensions (`v2.0.0`)

`v2.0.0` bumps `VERSION` above the frozen `v1.0.0` schema (`VERSION = 1` -> `VERSION = 2`), while retaining
`1..=VERSION` replay in `State::can_open` / `Core::recover` and rejecting newer-only records inside `v1` logs.
`crates/kalita-core/src/machine.rs` splits into `<= 500`-line submodules with `/*! ... */` headers per
[CONTRIBUTING.md](../CONTRIBUTING.md).

1. **Lossless fork seeding (`Record::Seed`):**
   - `Record::Seed { items: Vec<Json>, edited: bool, next_ticket: Ticket }` and matching `Input::Seed` (lineage is
     already stored in the preceding `Record::Open(Session { parent: Some(recruiter_session), .. })`).
   - **Legality (`is_legal`):** strictly pristine post-`Open` session at the new `VERSION`:
     `!items.is_empty() && session.version == VERSION && Phase::Idle && next == 0 && replies == 0 && context.is_empty()
     && tail.is_empty() && inbox.is_empty() && notes.is_empty() && !edited && !accepted_edit && last_good.is_none()`.
   - **Apply:** sets `self.context = items`, `self.edited = edited`, **`self.accepted_edit = edited`** (so a later
     `Record::Revert` never clears `edited` and breaks Claude `drop_block`), **`self.next = next_ticket`** (preventing
     `out/<ticket>_*.txt` collisions), `self.last_good = None`, `self.same_start = false`.
   - **Source for `--fork`:** strictly host-validated `recruiter.state()` in memory (never `work/transcript.json` on
     disk!), specifically `last_good.as_deref().unwrap_or(&context)` with `edited = recruiter.state().accepted_edit`
     and `next_ticket = recruiter.state().next`. `recruiter.state().tail` (holding the unpaired `tool_use` for
     `recruit`) is **never copied**. Forged `user`-role `transcript.json` edits are **blocked** in `auto` mode
     (`v0.3.0`). Forking requires the same `Endpoint`/format.
   - **Safe `work/out/` inheritance:** authorized filenames come **strictly from the recruiter's host-recorded
     `Record::Begin { out }` entries** (never parsed from model-editable `Seed` JSON). Each is validated as a single
     basename via `openat` + `O_NOFOLLOW` (regular file only, counted against the team `work/out/` disk cap) and
     exposed individually RO at its original `child/work/out/<ticket>_*.txt` path (preserving literal links inside
     byte-identical `Seed` without mounting the live `parent/work/out/` directory).
2. **Zero-turn parking (`Stop::Parked` + `Park` enum on `Input::Ran`):**
   - `kalita-core` keeps its **three stable phases** (`Idle`, `Asking`, `Running`) and one team-neutral `Stop::Parked`
     (no `Stop::Retired` in core).
   - `Input::Ran` takes `park: Park` (`Park::None | Park::IfQuiet | Park::Always`).
   - **Exact order in `Core::handle` after `Record::End`:**
     - `Park::None` -> normal `advance()`.
     - `Park::IfQuiet` -> check `state.inbox.is_empty()` **first**: if empty, drain remaining `state.calls` as
       `RunStatus::NotRun` and emit `Record::Stop { why: Stop::Parked }` -> `Phase::Idle` (no `Effect::Ask`); if
       non-empty, cancel parking and continue normal `advance()`.
     - `Park::Always` -> unconditionally drain remaining `state.calls` as `RunStatus::NotRun` and emit
       `Record::Stop { why: Stop::Parked }` -> `Phase::Idle` (no `Effect::Ask`).
   - **Per-ticket broker precedence:** `cancelled` (`Esc`) > `retire` (`Park::Always`) > `wait` (`Park::IfQuiet`),
     committed only on `Exit::Code(0)`.
3. **`Esc` protection against `human: false` inbox items:**
   - Add `has_human_inbox: bool` to `State` (set on `Record::User { human: true }`, cleared in `settle`). In
     `Record::Stop`, `go_on = *why == Stop::Interrupted && self.has_human_inbox`, so queued `human: false` peer
     messages never override `Esc`.
4. **Atomic pre-`handle` budget admission (no false kills on reservation contention):**
   - Under the coordinator mutex **before** `core.handle`, estimate conservative `est_cost` (`context_tokens` +
     `max_output_tokens` at `Endpoint.price`), with fail-closed `NaN`/`Inf`/< 0 guards, `team_cost: Option<f64>`
     propagation, and `team_max_turns`:
     - **Fits** (`team_spent + sum(active_reservations) + est_cost <= team_budget_usd`): set
       `peer.limits.cost = peer.state().run_cost + reservable_delta`, call `core.handle`, and record the in-memory
       reservation iff `step.effects` contains `Effect::Ask(ticket)` (reconciled on `Reply`/`Fault`/`Interrupt`).
     - **Transient contention** (`active_reservations > 0 && team_spent < team_budget_usd`): queue/defer the peer's
       `Ask` in the coordinator until an in-flight `Ask` settles instead of emitting `Stop::Limit`.
     - **True exhaustion** (`team_spent >= team_budget_usd`, or `active_reservations == 0` with insufficient budget):
       set `peer.limits.cost = 0.0` (so even `human: true` resetting `run_cost = 0.0` cannot bypass denial) so
       `Core::advance` emits `Stop::Limit` -> recoverable `Idle { Limit }` **before** `Record::Ask`.

## 4. Storage Layout, Permissions, and `kill -9` Recovery

```text
project/.kalita/                      # 0700
  .gitignore                          # *
  config.toml                         # 0600; may only tighten caps / disable recruiting
  home/                               # 0700; A1 $HOME (stays put on 1 -> N)
  memory/                             # 0700; durable project graph (v0.6.0)
  cache/                              # 0700; rebuildable indexes
  sessions/                           # 0700
    2026-12-30_task/                  # 0700; A1 stays anchored here for its whole lifetime
      session.lock                    # 0600; flock (O_CLOEXEC)
      team.ref                        # 0600; atomic 1 -> N promotion commit point
      journal.jsonl                   # 0600
      work/                           # 0700 (work/out/ RO in bwrap)
  teams/                              # 0700
    2026-12-30_01JXYZ/                # 0700
      team.lock                       # 0600; flock (O_CLOEXEC)
      team.jsonl                      # 0600; SINGLE WAL for roster, board, DM, budget, git (v1)
      peers/                          # 0700
        A2/                           # 0700
          journal.jsonl               # 0600
          work/                       # 0700 (work/out/ RO in bwrap)
          home/                       # 0700
      worktrees/                      # 0700; created lazily only in isolated mode
        A1/
        A2/
```

**Runtime sockets outside `project/.kalita/`** (avoiding Linux's 108-byte `AF_UNIX` `sun_path` limit):
`$XDG_RUNTIME_DIR/kalita/<short-run>/<peer>.sock` (`0700` dir, `0600` socket), mounted `--ro-bind` at `/run/kalita/`
inside `bwrap`. When `$XDG_RUNTIME_DIR` is unset (headless SSH/CI), create a private `mkdtemp` `0700` dir verified via
`fstat` ownership and `O_NOFOLLOW` (never a fixed `/tmp/kalita/` path). All host FDs open `O_CLOEXEC`; sockets close
and unlink immediately on peer exit.

### Crash Safety (`kill -9`) and Lazy `1 -> N` Promotion

1. **Anchored `A1` without lock-order inversion:** on first `recruit`, `sessions/<id>/` and `.kalita/home/` never move.
   Because `A1` already holds `session.lock`, the host creates and locks `team.lock` inside a staging directory, writes
   `TeamInit`, atomically renames it into `teams/<run-id>`, and atomically writes `sessions/<id>/team.ref`
   (`O_NOFOLLOW` + temp + `rename`). `team.ref` is the promotion commit point; `kalita clean` and `--resume` use
   strictly non-blocking `LOCK_NB` and deterministically prune pre-`team.ref` directories.
2. **Single WAL (`team.jsonl`) without split-brain:** peer lifecycle, board mutations (including atomic
   `ClaimReleased`), `PeerMessage`, and `OperatorTurn` persist in atomic chained-checksum batches with torn-tail
   truncation.
3. **Side-effect WAL records:**
   - `RecruitBegin -> RecruitReady`: crash recovery marks `peer_id` as `Failed` (counted against `max_total_members`
     so crash loops cannot bypass caps) and prunes partial dirs/worktrees/refs.
   - `IsolatedInit`: atomically commits `base_oid` and `A1`'s transition to `worktrees/A1` after `A1`'s recruiting
     `bash` exits.
   - `MergeBegin -> MergeEnd`: verifies actual `refs/heads/kalita/team-<run>` OID on recovery; `submit` is idempotent
     for an already-committed peer branch.
4. **Recovery and cleanup:** resuming a crashed run executes `Core::recover` per peer (`Stop::Crash`) and moves
   previously `Active` peers to `Paused` in `team.jsonl` (never auto-restarting in the background). `kalita clean
   --teams` (included in `--all`) uses `LOCK_NB`, deletes via `openat` + `O_NOFOLLOW`, and prunes orphaned worktrees
   with the same hardened git invocation as the broker.

## 5. Workspace Modes, `1 -> N` Transition, and Hardened Host Git

**Mutual exclusion of writer modes:** a single team run **never mixes `shared` and `isolated` RW writers**. `ro` peers
are compatible with either mode.

1. **`shared` + `ro` (default zero-ceremony `1 -> N`):**
   - `A1` and `rw` peers mount `project/` RW (`.git` RO) and coordinate via board `claim` notes; each peer keeps
     isolated `home/` and `work/` (`work/out/` RO). Once a `shared` peer is recruited, `--workspace isolated` is
     refused for that run.
2. **`isolated` + `ro` (chosen on the first `recruit --workspace isolated` in a git repo):**
   - **Deferred snapshot avoiding trailing-`bash` races:** on the first `recruit --workspace isolated`, the broker
     validates policy/repo and returns the reserved `peer_id`, while **taking `base_oid` and creating `worktrees/A1`
     and `worktrees/A2` (`IsolatedInit`) only after `A1`'s recruiting `bash` exits cleanly**. On its next `bash` call,
     `A1` mounts `worktrees/A1` at `Session.root` (keeping `--fork` paths and `Record::Open.root` valid) and uses
     `kalita-team sync` / `submit` as an equal peer; `project/` is never mutated.
   - **Secret-safe, `.kalita/`-free base snapshot:** pure git plumbing (never touching user `HEAD`, branch, or index),
     unconditionally excluding `.kalita/` and `.git`, honoring `.gitignore`, capturing tracked files plus bounded,
     secret-scanned untracked files.
   - **Hardened host `git` against RCE and sandbox escape:**
     - Every host `git` subprocess runs in a killable process group with a timeout and isolated config:
       `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `-c core.hooksPath=/dev/null -c core.fsmonitor=false -c
       core.attributesFile=/dev/null -c diff.external= -c core.pager=cat -c submodule.recurse=false -c
       protocol.file.allow=never`.
     - Before enabling `isolated`, the broker inspects **all** local git configs (`commondir/config` and
       `gitdir/config.worktree`, opened with `O_NOFOLLOW`, verified via `git config --local --list --no-includes`) and
       **fails closed** if any executable/include key exists (`extensions.worktreeConfig`, unknown `extensions.*`,
       `filter.*`, `merge.*.driver`, `diff.*`, `core.sshCommand`, `core.gitProxy`, `core.alternateRefsCommand`,
       `core.pager`, `core.editor`, `core.askPass`, `credential.*`, `uploadpack.*`, `include*`, `alias.*`).
     - Worktrees are created via `git worktree add --no-checkout` followed by filter-free plumbing checkout
       (`hash-object --no-filters`, `update-index`, `write-tree`, `commit-tree` via `stdin`, `merge-tree
       --write-tree`).
     - Verify `<worktree>/.kalita` is not a symlink before the RO stub; validate `gitdir`/`commondir` with `O_NOFOLLOW`
       against the verified repository `.git`; mount submodule `.git` RO.
     - `submit` rejects edits touching `.git`, `.kalita/`, `..`, `.gitmodules`, filter/merge rules in
       `.gitattributes`, gitlinks (`160000`), or symlinks (`120000`) escaping project root.
     - Clean `retire` (or `--discard`) / `Failed` prunes the peer's worktree (enforcing `max_isolated_worktrees`).
   - **Clean branch output (no live working-tree patching):**
     - All submitted peer commits integrate cleanly onto branch `kalita/team-<run>` without mutating `project/` behind
       the operator's back. If `worktrees/A1` has uncommitted/unsubmitted edits when `A1` goes `Idle`, the host wakes
       `A1` rather than dropping edits silently.
     - When the run completes, remaining peer worktrees are pruned and the operator receives the finished branch name
       `kalita/team-<run>` plus diff summary to inspect and merge (`git diff` / `git merge`) at will. Follow-up human
       turns in `isolated` mode continue cleanly on `kalita/team-<run>` or start a new session on `project/`.

## 6. Token Economics and KV Cache (Doctrine #7)

1. **Identical team prefix:** `Session.system` and `Session.tool` are **byte-identical** across all peers; `peer_id`
   and `handoff` append at the tail as `User { human: false }`, giving near-free prefix cache hits on `--fork`.
2. **Board edits over history edits:** editing/deleting board notes updates all future readers via append-only `search`
   without invalidating any peer's KV-cache prefix.
3. **`wait` + `plan(cold = true)`:** when a peer's `wait` exceeds `cache_ttl_s`, the host runs
   [`kalita_core::plan`](../crates/kalita-core/src/plan.rs) with `cold = true` strictly while `Phase::Idle` and
   **before** delivering the wake message, honoring `Endpoint.price` and `Endpoint.unload` (`Off` / `Count` / `On`).

## 7. Security and Threat Model (Doctrine #6, #8, #12, #13, #17)

- **Config trust boundary (`~/.config/kalita/` vs `.kalita/config.toml`):** all caps and policies (`max_active_members`
  default `4`, `max_total_members` default `16`, `max_isolated_worktrees`, `team_budget_usd` inheriting `Limits.cost`,
  `team_max_turns`, `team_deadline_s`, allowed workspace modes, `allow`/`ask`/`deny` rules for `recruit`/`submit`,
  board/DM quotas) live in user config. Project `.kalita/config.toml` may **only tighten** them (or set
  `max_total_members = 1`).
- **Unfamiliar `.kalita/teams/` trust (Doctrine #13):** `$XDG_STATE_HOME/kalita/` confirmation covers `.kalita/teams/`;
  foreign team runs from cloned repos never open or auto-resume without explicit operator approval.
- **Broker-enforced policy gate:** `manual` and `allow`/`ask`/`deny` rules for `recruit` and `submit` execute **inside
  the host broker RPC handler** (keyed to the peer's authenticated socket), blocking bypasses via `sh -c`, build/test
  scripts, or direct socket writes. The `bash` timeout pauses while awaiting TUI approval (bounded by a separate
  approval timeout); headless non-TTY runs fail closed (`Denied`).
- **Full monotonic privileges on `recruit`:** peers inherit and cannot weaken sandbox profile, `ro`/`rw` tier, network
  policy (`--unshare-net` / `v0.9.0` allowlist proxy), `manual` mode, or approval rules.
- **`--no-sandbox`:** `kalita-team recruit` is rejected fail closed.
- **DoS caps, secret redaction, and sanitization:** payload caps (`<= 4 KB` note/`handoff`/`send`/`retire`,
  `<= 1 KB` `wait`, `<= 200 B` `submit --title`), per-call/per-peer rate/count quotas on board writes and `send`,
  bounded per-peer `inbox` message/byte cap with factual backpressure, `max_board_notes`/`max_board_bytes`, and team
  `work/out/` disk caps. Secret redaction runs before persisting to `team.jsonl` (board, `PeerMessage`, `handoff`,
  `retire`) and `submit --title`. ANSI/OSC/C0 sanitization cleans every broker string and git conflict filename before
  TUI/CLI display.

## 8. Interface (`kalita-tui` and Headless CLI)

- **TUI (`kalita-tui` over outer `UiEvent`, independent of `kalita-team`):**
  - Identical to `v1.0.0` while `N = 1` (no dashboard chrome).
  - For `N > 1`, the status bar adds a compact priority-truncated block (`team 3/4 · total 5/16 · $1.18/$5.00`) that
    never hides `--no-sandbox` or `auto`/`manual`.
  - Brief lifecycle markers appear in the primary stream (`[team] A1 recruited A2 (fork, shared)`,
    `[team] A2 retired`).
  - Compact peer switcher (all statuses `Active`/`Idle`/`Waiting`/`Paused`/`Retired`/`Failed`, per-peer draft and
    scroll preservation, background render throttling), ANSI/OSC/C0-sanitized board inspector (with edit history
    toggle), and non-intrusive `manual` approval queue (showing `peer_id` and full sanitized command without stealing
    focus when the input box has text).
- **Headless CLI:**
  - When `N > 1`, progress/event lines stream to `stderr` prefixed with `[peer:<id>]`, while `stdout` emits only the
    final completing peer's answer for clean piping.
  - Exit codes: `0` on clean completion (`Idle { Done }` / `Retired`), non-zero on budget/deadline exhaustion, `Denied`,
    or all-`Failed` termination.
  - Any `manual`/`ask` prompt (command, `recruit`, `submit`) without a TTY fails closed (`Denied`).

## 9. Verification and Tests (`v2.0.0`)

1. **`kalita-team` (100% line coverage in `justfile`, pure deterministic property tests):**
   - `TeamState` invariants: duplicate `peer_id`, `RecruitReady` without `RecruitBegin`, `send` on `Retired`/`Failed`,
     double `retire`, FIFO `max_active_members` queue, transient budget contention vs true exhaustion, `NaN`/negative
     caps, `Endpoint.price == None` + `team_max_turns`, deterministic deadlock tie-break and 3-wake zero-progress cap,
     `OperatorTurn`, total `kalita_core::Stop` mapping.
   - Board & DM invariants: tombstone rejection, overlapping `claim` detection, atomic `claim` release on
     `Retired`/`Failed`, `ro` permission matrix (`note` only, own notes only), `send` rate caps, `inbox` backpressure,
     and `PeerMessage` `msg_id` deduplication.
2. **`kalita-core` (100% line coverage, crash property tests):**
   - `Record::Seed` (`accepted_edit == edited`, `next == next_ticket`, non-empty pristine-state and version checks,
     `tail` excluded, `1..=VERSION` replay rejecting newer records in `v1` logs).
   - `Input::Ran { park: Park::None | IfQuiet | Always }` (`inbox` checked before draining `calls` as `NotRun`, zero
     extra `Effect::Ask`), and `Esc` with `human: false` in `inbox` (must stop, never resume).
3. **Host, security, and `kill -9` integration tests (with fake model):**
   - `kill -9` WAL fault injection: `1 -> 2` promotion pre/post `team.ref`, `IsolatedInit`, `RecruitBegin..Ready`,
     `MergeBegin..End`, torn `team.jsonl` tails, undelivered/already-delivered `PeerMessage` dedup, `Paused` recovery,
     and `kalita clean --teams` under `LOCK_NB`.
   - Negative security tests: `sh -c` broker RPC bypass in `manual`/headless -> `Denied`, `ro -> rw` refusal,
     `--no-sandbox` refusal, `.kalita/config.toml` cap raising -> refusal, hostile `.git/config` and
     `extensions.worktreeConfig`/`config.worktree` -> refusal, symlink escape on `submit`, `Seed` `work/out/` path
     smuggling -> refusal, unfamiliar `.kalita/teams/` confirmation, `0700`/`0600` perms, > 120-byte repo path + unset
     `$XDG_RUNTIME_DIR` fallback.
   - Workspace e2e tests: `shared`/`isolated` mutual exclusion, dirty `retire` refusal without `--discard`, dirty `Idle`
     `A1` protection, full `1 -> N -> 1` producing clean branch `kalita/team-<run>` without mutating `project/`.
4. **Automated TUI & headless tests (`PTY`/`vt100`):** multi-peer output floods with background throttling, narrow
   status-bar truncation, ANSI/OSC/C0 injection via board/DM/`submit`, multi-peer `manual` queue preserving focus, and
   headless `stderr`/`stdout` separation.
5. **Repo tooling (`v2.0.0`):** enforce `kalita-team` purity in `scripts/check_repo_rules.py`, add `-p kalita-team` to
   `justfile` (`cover`), add `team` to `SCOPES` (`CONTRIBUTING.md`, `changelog/README.md`,
   `scripts/check_changelog.py`, `scripts/check_commit_msg.py`), and record `breaking = true` in `changelog/` on the
   `VERSION` bump.
