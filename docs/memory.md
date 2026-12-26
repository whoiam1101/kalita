# Project Graph Memory

English | [Русский](memory.ru.md)

Design specification for Kalita's persistent project memory (`kalita-memory`), planned for `v0.6.0` (core graph, CLI,
and terminal views), `v0.8.0` (interactive TUI navigator), and `v1.1.0` (optional semantic embeddings).

## Boundaries

Kalita separates two memory layers (see [DOCTRINE.md](../DOCTRINE.md)):

- **Session working memory** (`work/transcript.json`): active context window of one session, edited by the model.
- **Project graph memory** (`project/.kalita/memory/`): durable project knowledge shared across sessions and, in
  `v2.0.0`, across concurrent agents in the same project.

`kalita-memory` lives as an outer crate outside [`kalita-core`](../crates/kalita-core). It depends only on
`kalita-core`, never on `kalita-host`, `kalita-provider`, or `kalita-tui`; the `kalita` binary wires them together.
Memory runs zero hidden background LLM calls behind the operator's back.

## Storage Layout

```text
project/.kalita/
  .gitignore                  # default: *
  memory/
    events/
      2026-12-28_01JXYZ.jsonl # append-only event shards (one per session or batch)
    snapshot.jsonl            # optional compacted fold (`kalita mem compact`)
  cache/
    memory.idx                # rebuildable index (lexical, adjacency, later vectors)
```

- **Pure fold semantics**: graph state is a deterministic fold over sorted event shards, versioned independently of
  `journal.jsonl`. A crash (`kill -9`) drops only an incomplete trailing line.
- **Agent-optimal and git-ready**: sharded JSONL avoids merge conflicts at a single file tail and needs no C/SQLite
  bindings or `unsafe` Rust. By default `.kalita/.gitignore` ignores everything; developers who want shared repo
  memory can unignore `memory/` while keeping `sessions/`, `home/`, and `cache/` untracked.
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
2. **Active model queries**: `bash` remains the only API tool. Inside the sandbox, a compact `kalita-mem` CLI talks to
   the host over a Unix socket:
   - `kalita-mem search <query> [--file path] [--budget N]` returns dense, token-budgeted entries
     (`id | kind | flags | summary | key edges`).
   - `kalita-mem show <id> [--history]` returns full payload and `supersedes` chain.
   - `kalita-mem neighbors <id> [--depth 2]` walks the local graph neighborhood.

### Writing

1. **Zero-token host layer**: after finished turns or sessions, the host deterministically records `episode` links
   (task prompt, exit status, touched files, commits, session path) and updates `[stale]` flags.
2. **Model and operator writes**: the model calls `kalita-mem add|link|supersede` during normal work. Secret redaction
   runs before persistence.
3. **No hidden distillation**: any LLM-assisted distillation from old sessions (`kalita mem distill`) is an explicit
   operator command with visible cost, never a background call.

## Retrieval and Future Embeddings

- **`v0.6.0` (no embeddings)**: pure safe Rust ranking combining three signals: file-anchor match, lexical BM25 and
  trigrams over title/tags/body, and 1-2 hop graph expansion (filtering superseded nodes).
- **`v1.1.0` (optional embeddings)**: an optional OpenAI-compatible `/v1/embeddings` endpoint configured in user config
  (works with cloud APIs or local servers such as Ollama and `llama.cpp`). Embeddings are stored in `cache/memory.idx`
  tagged with `(model, dims)` and fused with lexical and graph scores via Reciprocal Rank Fusion. Project-sized graphs
  (hundreds to a few thousand nodes) use exact cosine search in pure safe Rust with no HNSW or `unsafe` ML runtimes.

## Terminal Visualization

`kalita mem graph` renders long-term project memory directly in the terminal using the ANSI-16 palette. All rendered
node titles, labels, payloads, and file anchors pass through the ANSI/OSC/C0 sanitizer (stripping cursor moves,
`OSC 52`, and C0 controls) to prevent terminal spoofing or clipboard injection from untrusted memory data:

1. **Focused neighborhood tree** (`kalita mem graph <id|file> --depth 2`): Unicode box-drawing tree showing node kinds,
   edge directions and labels, and `[stale]` / `[superseded]` markers:

   ```text
   [file] crates/kalita-host/src/sandbox.rs
   ├─◀ anchored_to ── [pitfall:p12] sigterm-group-delay [stale]
   │  ├─▶ depends_on ── [invariant:i04] no-orphan-processes
   │  └─◀ produced_in ── [episode:e19] 2026-12-28_bwrap-timeout
   └─◀ anchored_to ── [decision:d07] ro-bind-git-worktree
   ```

2. **Graph overview** (`kalita mem graph`): node counts by kind, `[stale]` ratio, top hubs by degree, connected
   components, and orphan nodes.

3. **External export** (`kalita mem graph --format dot|mermaid|json`): machine-readable export with safe string
   escaping for Graphviz or docs and zero extra dependencies.

4. **Interactive terminal navigator (`v0.8.0`)**: `kalita mem browse` (and a palette view inside `kalita-tui`) provides
   a borderless keyboard navigator showing the focused node, incoming and outgoing edges, payload, and file anchors
   (all ANSI/OSC/C0-sanitized), with type/`stale` filters and `/` search.

## Security and Isolation

- **Sandbox boundary and broker enforcement**: `project/.kalita/memory/` stays hidden behind the read-only `.kalita/`
  stub in `bwrap`. The sandboxed `kalita-mem` CLI talks only to a `0600` per-session authenticated host Unix-socket
  broker, which works under `--unshare-net`, rejects write RPCs (`add`/`link`/`supersede`) whenever the session or
  child agent is read-only (`--ro-bind` or `read-only` swarm checkout), enforces per-node (<= 2 KB) plus
  per-call/per-session write quotas against loop flooding, and serializes concurrent writes for `v2.0.0` swarms.
- **Safe file-anchor resolution**: the host broker resolves every `--file` and `anchored_to` path strictly relative to
  the project root via component-wise `openat` + `O_NOFOLLOW`, rejecting symlinks, `..` traversal, and any path inside
  `.kalita/` so sandboxed commands cannot probe hidden host or session files via `[stale]` or hash checks.
- **Trust and prompt injection**: foreign `.kalita/memory/` from a cloned repo requires the unfamiliar-`.kalita/`
  confirmation before loading. Retrieved nodes enter context as untrusted `human: false` data, never as system
  instructions.
- **Permissions and redaction**: enforce `0700`/`0600` permissions on `.kalita/memory/` and redact known secrets before
  writing nodes or sending retrieved context to a provider.
