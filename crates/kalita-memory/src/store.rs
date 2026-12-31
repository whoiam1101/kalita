/*!
 * Sharded append-only JSONL storage engine, advisory `flock` read/write
 * serialization, atomic `snapshot.jsonl` compaction, and transparent
 * `.kalita/cache/memory.idx` caching.
 */
mod fs_ops;
mod jsonl;
mod lock;
mod write;

pub use fs_ops::validate_shard_name;

use crate::{
    error::MemoryError,
    index::MemoryIndex,
    model::Graph,
    redact::redact_secrets,
    schema::{
        Edge, EdgeKind, MAX_EDGES_PER_OP, MemoryEvent, Node, NodeKind, encode_hex, validate_edge,
    },
};
use fs_ops::{
    ensure_child_dir_0700, fsync_dir, list_shard_names, open_child_dir_ro, open_project_root,
    open_regular_ro, unlink_entry, write_atomic_0600,
};
use jsonl::read_jsonl_events;
use lock::{MAX_LOCK_ATTEMPTS, MemoryLock, is_unlocked_dir_stable};
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::Mode,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};
use write::{
    append_event, build_episode_batch, build_file_anchor_batch, build_node_batch,
    check_supersedes_cycle, compute_manifest_from_snapshot, serialize_snapshot,
    try_read_valid_index, write_index_atomic,
};

pub(super) const KALITA_DIR: &str = ".kalita";
pub(super) const MEMORY_DIR: &str = "memory";
const EVENTS_DIR: &str = "events";
const CACHE_DIR: &str = "cache";
const SNAPSHOT_FILE: &str = "snapshot.jsonl";
pub(super) const INDEX_FILE: &str = "memory.idx";

/// File anchor attached to a node during write or episodic recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchorInput {
    pub path: String,
    pub content_hash: Option<String>,
}

/// Outgoing edge created alongside a newly added or superseding node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeInput {
    pub kind: EdgeKind,
    pub to: String,
    pub content_hash: Option<String>,
}

/// Input payload for [`MemoryStore::add_node`] and [`MemoryStore::supersede_node`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddNodeInput {
    pub id: Option<String>,
    pub kind: NodeKind,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub path: Option<String>,
    pub commit_sha: Option<String>,
    pub anchors: Vec<AnchorInput>,
    pub edges: Vec<EdgeInput>,
    pub now_ms: u64,
}

/// Input payload for zero-token deterministic episodic recording via [`MemoryStore::record_episode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpisodeInput {
    pub id: Option<String>,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub files: Vec<AnchorInput>,
    pub commits: Vec<String>,
    pub produced_node_ids: Vec<String>,
    pub now_ms: u64,
}

/// Summary returned by [`MemoryStore::compact`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactStats {
    pub nodes: usize,
    pub edges: usize,
    pub shards_removed: usize,
}

struct FoldedStore {
    graph: Graph,
    manifest_sha256: String,
    shard_names: Vec<String>,
    shard_vanished: bool,
}

/// Handle to `<project_root>/.kalita/memory/` and `.kalita/cache/memory.idx`.
#[derive(Clone, Debug)]
pub struct MemoryStore {
    project_root: PathBuf,
}

impl MemoryStore {
    /// Create a store handle rooted at `project_root` (does not create directories until write).
    #[must_use]
    pub fn new(project_root: impl AsRef<Path>) -> Self {
        Self {
            project_root: project_root.as_ref().to_path_buf(),
        }
    }

    #[must_use]
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    #[must_use]
    pub fn memory_dir(&self) -> PathBuf {
        self.project_root.join(KALITA_DIR).join(MEMORY_DIR)
    }

    #[must_use]
    pub fn events_dir(&self) -> PathBuf {
        self.memory_dir().join(EVENTS_DIR)
    }

    #[must_use]
    pub fn snapshot_path(&self) -> PathBuf {
        self.memory_dir().join(SNAPSHOT_FILE)
    }

    #[must_use]
    pub fn index_path(&self) -> PathBuf {
        self.project_root
            .join(KALITA_DIR)
            .join(CACHE_DIR)
            .join(INDEX_FILE)
    }

    /// Fold `snapshot.jsonl` (if present) and sorted event shards into a deterministic [`Graph`].
    ///
    /// Acquires a shared `flock` on `.kalita/memory/memory.lock` when present so concurrent
    /// writes and compaction cannot produce torn or regressed views. Drops only an incomplete
    /// trailing line in an event shard (`kill -9` resilience) and refuses symlinks.
    pub fn load(&self) -> Result<Graph, MemoryError> {
        let root_fd = open_project_root(&self.project_root)?;
        let (folded, _shared_lock, _memory_fd) = load_folded_from_root_locked(root_fd.as_fd())?;
        Ok(folded.graph)
    }

    /// Load the folded [`Graph`] alongside its [`MemoryIndex`].
    ///
    /// Holds a shared `flock` on `memory.lock` (when present) across reading `snapshot.jsonl`,
    /// reading event shards, and verifying/rebuilding `.kalita/cache/memory.idx`.
    /// Uses `.kalita/cache/memory.idx` when it is a regular `0600` non-symlink file matching the
    /// manifest fingerprint and index format version; otherwise transparently rebuilds and writes
    /// `.kalita/cache/memory.idx` atomically (`0600`). Refuses symlinks at `.kalita/cache` or
    /// `.kalita/cache/memory.idx`.
    pub fn load_indexed(&self) -> Result<(Graph, MemoryIndex), MemoryError> {
        let root_fd = open_project_root(&self.project_root)?;
        for _ in 0..MAX_LOCK_ATTEMPTS {
            let (folded, shared_lock, memory_fd) = load_folded_from_root_locked(root_fd.as_fd())?;

            if let Some(kalita_fd) = open_child_dir_ro(root_fd.as_fd(), KALITA_DIR, ".kalita")?
                && let Some(cache_fd) =
                    open_child_dir_ro(kalita_fd.as_fd(), CACHE_DIR, ".kalita/cache")?
                && let Some((idx_fd, perms)) =
                    open_regular_ro(cache_fd.as_fd(), INDEX_FILE, ".kalita/cache/memory.idx")?
                && perms == Mode::from_raw_mode(0o600)
                && let Some(cached) = try_read_valid_index(idx_fd, &folded.manifest_sha256)
            {
                return Ok((folded.graph, cached));
            }

            let index = MemoryIndex::build(&folded.graph, folded.manifest_sha256);
            if let Some(mem_fd) = memory_fd {
                if shared_lock.is_none()
                    && !is_unlocked_dir_stable(root_fd.as_fd(), mem_fd.as_fd())?
                {
                    continue;
                }
                let kalita_fd = ensure_child_dir_0700(root_fd.as_fd(), KALITA_DIR, ".kalita")?;
                let cache_fd =
                    ensure_child_dir_0700(kalita_fd.as_fd(), CACHE_DIR, ".kalita/cache")?;
                write_index_atomic(cache_fd.as_fd(), &index)?;
            }
            return Ok((folded.graph, index));
        }
        Err(MemoryError::Io(io::Error::other(
            "failed to stabilize memory index read after retries",
        )))
    }

    /// Compact `snapshot.jsonl` and all event shards into an atomic `snapshot.jsonl`,
    /// remove compacted shards in durable lexicographical order, and rebuild `.kalita/cache/memory.idx`.
    pub fn compact(&self) -> Result<CompactStats, MemoryError> {
        let root_fd = open_project_root(&self.project_root)?;
        let (_lock, memory_fd) = MemoryLock::acquire_from_root(root_fd.as_fd(), true)?;
        let events_fd =
            ensure_child_dir_0700(memory_fd.as_fd(), EVENTS_DIR, ".kalita/memory/events")?;

        let folded = load_folded_from_memory(memory_fd.as_fd(), Some(events_fd.as_fd()))?;
        let snapshot_bytes = serialize_snapshot(&folded.graph)?;
        write_atomic_0600(
            memory_fd.as_fd(),
            SNAPSHOT_FILE,
            "snapshot",
            &snapshot_bytes,
            ".kalita/memory/snapshot.jsonl",
        )?;

        // Persist each unlink in lexicographical order so a crash mid-compaction always
        // leaves a valid suffix of newer shards on top of the durable snapshot.
        for shard_name in &folded.shard_names {
            unlink_entry(events_fd.as_fd(), shard_name)?;
            fsync_dir(events_fd.as_fd())?;
        }

        let new_manifest = compute_manifest_from_snapshot(&snapshot_bytes);
        let index = MemoryIndex::build(&folded.graph, new_manifest);
        let kalita_fd = ensure_child_dir_0700(root_fd.as_fd(), KALITA_DIR, ".kalita")?;
        let cache_fd = ensure_child_dir_0700(kalita_fd.as_fd(), CACHE_DIR, ".kalita/cache")?;
        write_index_atomic(cache_fd.as_fd(), &index)?;

        Ok(CompactStats {
            nodes: folded.graph.nodes().len(),
            edges: folded.graph.edges().len(),
            shards_removed: folded.shard_names.len(),
        })
    }

    /// Add or upsert a node (with optional file anchors and outgoing edges) atomically into `shard`.
    pub fn add_node(
        &self,
        shard: &str,
        input: AddNodeInput,
        extra_secrets: &[String],
    ) -> Result<Node, MemoryError> {
        validate_shard_name(shard)?;
        let total_edges = input.anchors.len().saturating_add(input.edges.len());
        if total_edges > MAX_EDGES_PER_OP {
            return Err(MemoryError::InvalidInput(format!(
                "operation creates {total_edges} edges (max {MAX_EDGES_PER_OP})"
            )));
        }

        let (_root_fd, memory_fd, events_fd, _lock) = self.open_write_dirs()?;
        let graph = load_folded_from_memory(memory_fd.as_fd(), Some(events_fd.as_fd()))?.graph;

        let (primary, batch_nodes, batch_edges) =
            build_node_batch(&graph, input, None, extra_secrets)?;
        append_event(
            events_fd.as_fd(),
            shard,
            &MemoryEvent::Batch {
                nodes: batch_nodes,
                edges: batch_edges,
            },
        )?;
        Ok(primary)
    }

    /// Add a directed edge between two existing nodes in `shard`.
    pub fn link_nodes(
        &self,
        shard: &str,
        from: &str,
        edge_input: EdgeInput,
        now_ms: u64,
        extra_secrets: &[String],
    ) -> Result<Edge, MemoryError> {
        validate_shard_name(shard)?;
        let (_root_fd, memory_fd, events_fd, _lock) = self.open_write_dirs()?;
        let graph = load_folded_from_memory(memory_fd.as_fd(), Some(events_fd.as_fd()))?.graph;

        if graph.node(from).is_none() {
            return Err(MemoryError::NotFound(from.to_owned()));
        }
        if graph.node(&edge_input.to).is_none() {
            return Err(MemoryError::NotFound(edge_input.to));
        }
        let edge = Edge {
            from: from.to_owned(),
            kind: edge_input.kind,
            to: edge_input.to,
            content_hash: edge_input
                .content_hash
                .map(|h| redact_secrets(&h, extra_secrets)),
            created_at_ms: now_ms,
        };
        validate_edge(&edge)?;
        check_supersedes_cycle(&graph, &edge)?;
        append_event(
            events_fd.as_fd(),
            shard,
            &MemoryEvent::AddEdge { edge: edge.clone() },
        )?;
        Ok(edge)
    }

    /// Atomically anchor an existing node `from_id` to a repository file path, creating the
    /// `File` anchor node only if absent and appending both node and `AnchoredTo` edge in one batch.
    pub fn link_file_anchor(
        &self,
        shard: &str,
        from_id: &str,
        anchor: AnchorInput,
        now_ms: u64,
        extra_secrets: &[String],
    ) -> Result<Edge, MemoryError> {
        validate_shard_name(shard)?;
        let (_root_fd, memory_fd, events_fd, _lock) = self.open_write_dirs()?;
        let graph = load_folded_from_memory(memory_fd.as_fd(), Some(events_fd.as_fd()))?.graph;

        if graph.node(from_id).is_none() {
            return Err(MemoryError::NotFound(from_id.to_owned()));
        }
        let (nodes, edge) =
            build_file_anchor_batch(&graph, from_id, anchor, now_ms, extra_secrets)?;
        append_event(
            events_fd.as_fd(),
            shard,
            &MemoryEvent::Batch {
                nodes,
                edges: vec![edge.clone()],
            },
        )?;
        Ok(edge)
    }

    /// Create a replacement node and a `Supersedes` edge targeting `old_id` atomically in `shard`.
    pub fn supersede_node(
        &self,
        shard: &str,
        old_id: &str,
        input: AddNodeInput,
        extra_secrets: &[String],
    ) -> Result<Node, MemoryError> {
        validate_shard_name(shard)?;
        let total_edges = input
            .anchors
            .len()
            .saturating_add(input.edges.len())
            .saturating_add(1);
        if total_edges > MAX_EDGES_PER_OP {
            return Err(MemoryError::InvalidInput(format!(
                "operation creates {total_edges} edges (max {MAX_EDGES_PER_OP})"
            )));
        }

        let (_root_fd, memory_fd, events_fd, _lock) = self.open_write_dirs()?;
        let graph = load_folded_from_memory(memory_fd.as_fd(), Some(events_fd.as_fd()))?.graph;
        if graph.node(old_id).is_none() {
            return Err(MemoryError::NotFound(old_id.to_owned()));
        }

        let (primary, batch_nodes, batch_edges) =
            build_node_batch(&graph, input, Some(old_id), extra_secrets)?;
        append_event(
            events_fd.as_fd(),
            shard,
            &MemoryEvent::Batch {
                nodes: batch_nodes,
                edges: batch_edges,
            },
        )?;
        Ok(primary)
    }

    /// Deterministically record a zero-token `Episode` node with `File`/`Commit` anchors and
    /// `ProducedIn` links atomically in `shard`.
    pub fn record_episode(
        &self,
        shard: &str,
        input: EpisodeInput,
        extra_secrets: &[String],
    ) -> Result<Node, MemoryError> {
        validate_shard_name(shard)?;
        let total_edges = input
            .files
            .len()
            .saturating_add(input.commits.len())
            .saturating_add(input.produced_node_ids.len());
        if total_edges > MAX_EDGES_PER_OP {
            return Err(MemoryError::InvalidInput(format!(
                "episode creates {total_edges} edges (max {MAX_EDGES_PER_OP})"
            )));
        }

        let (_root_fd, memory_fd, events_fd, _lock) = self.open_write_dirs()?;
        let graph = load_folded_from_memory(memory_fd.as_fd(), Some(events_fd.as_fd()))?.graph;

        let (ep_node, nodes, edges) = build_episode_batch(&graph, input, extra_secrets)?;
        append_event(
            events_fd.as_fd(),
            shard,
            &MemoryEvent::Batch { nodes, edges },
        )?;
        Ok(ep_node)
    }

    fn open_write_dirs(&self) -> Result<(OwnedFd, OwnedFd, OwnedFd, MemoryLock), MemoryError> {
        let root_fd = open_project_root(&self.project_root)?;
        let (lock, memory_fd) = MemoryLock::acquire_from_root(root_fd.as_fd(), true)?;
        let events_fd =
            ensure_child_dir_0700(memory_fd.as_fd(), EVENTS_DIR, ".kalita/memory/events")?;
        Ok((root_fd, memory_fd, events_fd, lock))
    }
}

fn load_folded_from_root_locked(
    root_fd: BorrowedFd<'_>,
) -> Result<(FoldedStore, Option<MemoryLock>, Option<OwnedFd>), MemoryError> {
    for _ in 0..MAX_LOCK_ATTEMPTS {
        let Some((shared_lock, memory_fd)) = MemoryLock::acquire_shared_verified(root_fd)? else {
            return Ok((empty_folded(), None, None));
        };
        let events_fd = open_child_dir_ro(memory_fd.as_fd(), EVENTS_DIR, ".kalita/memory/events")?;
        let folded =
            load_folded_from_memory(memory_fd.as_fd(), events_fd.as_ref().map(AsFd::as_fd))?;
        if shared_lock.is_some()
            || (!folded.shard_vanished && is_unlocked_dir_stable(root_fd, memory_fd.as_fd())?)
        {
            return Ok((folded, shared_lock, Some(memory_fd)));
        }
    }
    Err(MemoryError::Io(io::Error::other(
        "failed to obtain consistent memory snapshot after retries",
    )))
}

fn empty_folded() -> FoldedStore {
    let mut hasher = Sha256::new();
    hasher.update(b"kalita-memory-manifest-v1\0");
    FoldedStore {
        graph: Graph::new(),
        manifest_sha256: encode_hex(&hasher.finalize()),
        shard_names: Vec::new(),
        shard_vanished: false,
    }
}

fn load_folded_from_memory(
    memory_fd: BorrowedFd<'_>,
    events_fd: Option<BorrowedFd<'_>>,
) -> Result<FoldedStore, MemoryError> {
    let mut events = Vec::new();
    let mut manifest = Sha256::new();
    manifest.update(b"kalita-memory-manifest-v1\0");

    if let Some((snap_fd, _)) =
        open_regular_ro(memory_fd, SNAPSHOT_FILE, ".kalita/memory/snapshot.jsonl")?
    {
        let file = File::from(snap_fd);
        let parsed = read_jsonl_events(&file, ".kalita/memory/snapshot.jsonl", false)?;
        manifest.update(b"snapshot\0");
        manifest.update(parsed.content_sha256);
        events.extend(parsed.events);
    }

    let mut shard_names = Vec::new();
    let mut shard_vanished = false;
    if let Some(efd) = events_fd {
        shard_names = list_shard_names(efd)?;
        for name in &shard_names {
            let label = format!(".kalita/memory/events/{name}");
            let Some((shard_fd, _)) = open_regular_ro(efd, name, &label)? else {
                shard_vanished = true;
                continue;
            };
            let file = File::from(shard_fd);
            let parsed = read_jsonl_events(&file, &label, true)?;
            manifest.update(b"shard\0");
            manifest.update((name.len() as u64).to_le_bytes());
            manifest.update(name.as_bytes());
            manifest.update(parsed.content_sha256);
            events.extend(parsed.events);
        }
    }

    Ok(FoldedStore {
        graph: Graph::from_events(events),
        manifest_sha256: encode_hex(&manifest.finalize()),
        shard_names,
        shard_vanished,
    })
}
