# Project Graph Memory

English | [Русский](memory.ru.md)

Design specification for Kalita's persistent project memory (`kalita-memory`), planned for `v0.6.0` (core graph, CLI,
and terminal views).

## Boundaries

Kalita separates three memory layers (see [DOCTRINE.md](../DOCTRINE.md)):

- **Session working memory** (`work/transcript.json`): active context window of one session, edited by the model.
- **Team run board** (`project/.kalita/teams/<run-id>/team.jsonl`, `v2.0.0`, [docs/team.md](team.md)): ephemeral
  mutable coordination notes (claims, interfaces, findings) scoped to one multi-agent run, strictly separate from
  long-term project memory.
- **Project graph memory** (`project/.kalita/memory/`): durable project knowledge shared across sessions and, in
  `v2.0.0`, across concurrent peers in the same project.

`kalita-memory` lives as an outer crate outside [`kalita-core`](../crates/kalita-core). It depends only on
`kalita-core`, never on `kalita-host`, `kalita-provider`, `kalita-team`, or `kalita-tui`; the `kalita` binary wires
them together. Memory runs zero hidden background LLM calls behind the operator's back.

## Storage Layout

```text
project/.kalita/
  .gitignore                  # default: *
  memory/
    events/
      2026-12-28_01JXYZ.jsonl # append-only event shards (one per session or batch)
    snapshot.jsonl            # optional compacted fold (`kalita mem compact`)
  cache/
    memory.idx                # rebuildable index (lexical, adjacency)
```

- **Pure fold semantics**: graph state is a deterministic fold over sorted event shards, versioned independently of
  `journal.jsonl`. A crash (`kill -9`) drops only an incomplete trailing line.
- **Agent-optimal and git-ready**: sharded JSONL avoids merge conflicts at a single file tail and needs no C/SQLite
  bindings or `unsafe` Rust. By default `.kalita/.gitignore` ignores everything; developers who want shared repo
  memory can unignore `memory/` while keeping `sessions/`, `teams/`, and `cache/` untracked.
- **Clean separation**: among memory files, `kalita clean --cache` deletes only the rebuildable `cache/memory.idx`
  (alongside existing command caches, leaving `memory/` event shards intact). Event shards are removed only when
  explicitly requested (`kalita clean --memory` or `--all`).

## Graph Model

The graph combines two node layers so structural traversal works well even without vector embeddings:

| Layer | Node kinds | Writer | Purpose |
|---|---|---|---|
| Semantic | `decision`, `invariant`, `pitfall`, `concept`, `preference` | Model via CLI, operator | Curated durable knowledge, capped at <= 2 KB per node |
| Episodic & anchors | `episode`, `file`, `commit` | Host (0 tokens) | Deterministic links from `journal.jsonl` and git |

### Edges

- Semantic relations: `depends_on`, `relates_to`, `part_of`, `contradicts`, `supersedes`.
- Grounding relations: `anchored_to` (node -> file/commit with content hash) and `produced_in` (node -> episode).

### Lifecycle and Staleness

- **Supersede instead of silent overwrite**: replacing an outdated decision adds a `supersedes` edge. Default queries
  hide superseded nodes; `--history` shows why earlier rules changed.
- **Automatic staleness (`[stale]`)**: every file anchor records the file's hash at write time. When the file changes,
  the host flags anchored nodes as `[stale]` during retrieval so the model verifies them instead of trusting stale
  facts.

## Hybrid Read and Write Flow

### Reading

1. **Host auto-context (optional, cache-safe)**: on the first turn or a new human turn, the host attaches any short,
   visible `human: false` memory note atomically alongside the human turn (recording `Record::User { human: true }`
   followed by `Record::User { human: false }` before `Record::Ask`, deduplicated per session with `[stale]` flags).
   This avoids firing a standalone `Effect::Ask` in `Idle` or triggering `Record::Edit`, keeping `VERSION = 1`,
   `same_start`, `edited = false`, and `Session.system` intact.
2. **Active model queries**: `bash` remains the only API tool. From `bash`, a compact `kalita-mem` CLI talks to the
   host broker over a per-session `0600` Unix socket:
   - `kalita-mem search <query> [--file path] [--budget N]` returns dense, token-budgeted entries
     (`id | kind | flags | summary | key edges`).
   - `kalita-mem show <id> [--history]` returns full payload and `supersedes` chain.
   - `kalita-mem neighbors <id> [--depth 2]` walks the local graph neighborhood.

### Writing

1. **Zero-token host layer**: after finished turns or sessions, the host deterministically records `episode` links
   (task prompt, exit status, touched files, commits, session path) and updates `[stale]` flags. Every host `git` call
   used for commit anchoring scrubs configured `key_env` variables and passes `--no-pager -c core.hooksPath=/dev/null
   -c core.fsmonitor=false -c core.sshCommand=false -c protocol.ext.allow=never -c gc.auto=0`, `GIT_TERMINAL_PROMPT=0`,
   and driver/filter-free plumbing (neutralizing `filter.*`/`diff.*`/`merge.*` drivers) so repository hooks or helpers
   never execute as host children.
2. **Model and operator writes**: the model calls `kalita-mem add|link|supersede` during normal work. Secret redaction
   runs before persistence.
3. **No hidden distillation**: any LLM-assisted distillation from old sessions (`kalita mem distill`) is an explicit
   operator command with visible cost, never a background call.

## Retrieval

Pure safe Rust ranking combining three offline, deterministic signals: file-anchor match, lexical BM25 and trigrams
over title/tags/body, and 1-2 hop graph expansion (filtering superseded nodes). No external embedding APIs, HNSW
indexes, or `unsafe` ML runtimes are required.

## Terminal Visualization

`kalita mem graph` renders long-term project memory directly in the terminal using the ANSI-16 palette. All rendered
node titles, labels, payloads, and file anchors pass through the ANSI/OSC/C0 sanitizer (stripping cursor moves,
`OSC 52`, and C0 controls) to prevent terminal spoofing or clipboard injection from untrusted memory data:

1. **Focused neighborhood tree** (`kalita mem graph <id|file> --depth 2`): Unicode box-drawing tree showing node kinds,
   edge directions and labels, and `[stale]` / `[superseded]` markers:

   ```text
   [file] crates/kalita-host/src/runner.rs
   ├─◀ anchored_to ── [pitfall:p12] sigterm-group-delay [stale]
   │  ├─▶ depends_on ── [invariant:i04] no-orphan-processes
   │  └─◀ produced_in ── [episode:e19] 2026-12-28_bash-timeout
   └─◀ anchored_to ── [decision:d07] per-session-home-dir
   ```

2. **Graph overview** (`kalita mem graph`): node counts by kind, `[stale]` ratio, top hubs by degree, connected
   components, and orphan nodes.

3. **External export** (`kalita mem graph --format dot|mermaid|json`): machine-readable export with safe string
   escaping for Graphviz or docs and zero extra dependencies.

## Safety and Broker Policy

- **Why `kalita-mem` uses a host broker (and its honest boundary)**: Kalita relies on external machine isolation
  (dedicated PC, VM, or container) rather than an embedded OS sandbox. Under same-UID external isolation, per-session
  and per-peer broker sockets and `ro` policies are coordination and WAL guardrails rather than adversarial OS
  isolation. `kalita-mem` talks to a `0600` per-session authenticated host Unix-socket broker because it provides clean
  CLI access from `bash`, serializes concurrent writes across `v2.0.0` team peers, rejects write RPCs
  (`add`/`link`/`supersede`) for `ro` sessions and `ro` peers ([docs/team.md](team.md)), enforces per-node (`<= 2 KB`)
  and per-call/per-session write quotas against loop flooding, runs secret redaction before persistence, and keeps
  `kalita-host` independent of `kalita-memory` (via a minimal handler trait wired in `kalita`).
- **Portable socket authentication and runtime directory**: each session binds `<runtime>/<session-nonce>/broker.sock`
  (`0600`) inside an unguessable `0700` per-session nonce directory, enforcing a portable `sun_path <= 103` usable-byte
  cap (`< 104` bytes across macOS's 104-byte and Linux's 108-byte `AF_UNIX` limits). Validate `$XDG_RUNTIME_DIR` when
  set (`openat` + `O_NOFOLLOW`, `uid == host_euid`, mode `0700`); on unset, unsafe, or overlong paths, fall back to a
  private `mkdtemp` `0700` directory (`kalita-*`), scoping `O_NOFOLLOW` to that created private leaf directory and its
  descendants (not OS-level symlinks such as macOS `/tmp -> /private/tmp`). On every `accept()`, verify both peer UID
  (`SO_PEERCRED` on Linux; `getpeereid`/`LOCAL_PEERCRED` + `LOCAL_PEERPID` on macOS) and active `bash` process group
  (`getpgid(peer_pid) == peer_active_pgid`).
- **Safe file-anchor resolution**: the host broker resolves and hashes every `--file` and `anchored_to` path strictly
  relative to the project root using FD-pinned traversal (`openat(O_NOFOLLOW | O_NONBLOCK)`), `fstat(S_ISREG)`, and a
  bounded file-size cap — rejecting `..` traversal, symlinks escaping the project root, any path inside `.kalita/`, and
  FIFOs, devices, or oversized files so host hashing cannot hang or read outside the root.
- **Trust and prompt injection**: foreign `.kalita/memory/` from a cloned repo requires the unfamiliar-`.kalita/`
  confirmation before loading and fails closed in non-TTY headless/CI runs. Retrieved nodes enter context as untrusted
  `human: false` data, never as system instructions.
- **Permissions and redaction**: enforce `0700`/`0600` permissions on `.kalita/memory/` and redact known secrets before
  writing nodes or sending retrieved context to a provider.
