/*!
 * Independent project memory schema version, node and edge kinds, event-log
 * envelopes, and strict size/cardinality validation rules.
 */
use crate::error::MemoryError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt, str::FromStr};

/// Independent schema version for `.kalita/memory/` JSONL events and snapshots.
///
/// Decoupled from `kalita_core::VERSION` so project graph memory can evolve
/// without breaking session `journal.jsonl` compatibility.
pub const MEMORY_SCHEMA_VERSION: u32 = 1;

/// Maximum serialized JSON size of a semantic node (`<= 2 KiB`).
pub const MAX_SEMANTIC_NODE_BYTES: usize = 2048;
/// Maximum serialized JSON size of an episodic or anchor node (`<= 4 KiB`).
pub const MAX_EPISODIC_NODE_BYTES: usize = 4096;
/// Maximum number of tags on a single node.
pub const MAX_TAGS: usize = 16;
/// Maximum UTF-8 byte length of a single tag.
pub const MAX_TAG_LEN: usize = 64;
/// Maximum UTF-8 byte length of a non-file node title.
pub const MAX_TITLE_LEN: usize = 256;
/// Maximum UTF-8 byte length of an anchor path (and `File` node title).
pub const MAX_ANCHOR_PATH_LEN: usize = 512;
/// Maximum number of edges created by a single write operation.
pub const MAX_EDGES_PER_OP: usize = 32;
/// Maximum UTF-8 byte length of a node identifier.
pub const MAX_ID_LEN: usize = 128;
/// Maximum byte length of a single JSONL line accepted from disk (1 MiB).
pub const MAX_EVENT_LINE_BYTES: usize = 1024 * 1024;
/// Maximum byte length of a `content_hash` or `commit_sha` string.
pub const MAX_HASH_LEN: usize = 128;

/// Node classification separating curated semantic memory from episodic anchors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Decision,
    Invariant,
    Pitfall,
    Concept,
    Preference,
    Episode,
    File,
    Commit,
}

impl NodeKind {
    /// All node kinds in canonical display order.
    pub const ALL: [Self; 8] = [
        Self::Decision,
        Self::Invariant,
        Self::Pitfall,
        Self::Concept,
        Self::Preference,
        Self::Episode,
        Self::File,
        Self::Commit,
    ];

    /// Returns `true` for curated semantic knowledge nodes capped at 2 KiB.
    #[must_use]
    pub const fn is_semantic(self) -> bool {
        matches!(
            self,
            Self::Decision | Self::Invariant | Self::Pitfall | Self::Concept | Self::Preference
        )
    }

    /// Serialized JSON byte cap for nodes of this kind.
    #[must_use]
    pub const fn max_node_bytes(self) -> usize {
        if self.is_semantic() {
            MAX_SEMANTIC_NODE_BYTES
        } else {
            MAX_EPISODIC_NODE_BYTES
        }
    }

    /// Short deterministic ID prefix for generated IDs.
    #[must_use]
    pub const fn id_prefix(self) -> &'static str {
        match self {
            Self::Decision => "dec",
            Self::Invariant => "inv",
            Self::Pitfall => "pit",
            Self::Concept => "con",
            Self::Preference => "prf",
            Self::Episode => "ep",
            Self::File => "file",
            Self::Commit => "commit",
        }
    }

    /// Canonical `snake_case` string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Invariant => "invariant",
            Self::Pitfall => "pitfall",
            Self::Concept => "concept",
            Self::Preference => "preference",
            Self::Episode => "episode",
            Self::File => "file",
            Self::Commit => "commit",
        }
    }
}

impl fmt::Display for NodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NodeKind {
    type Err = MemoryError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "decision" => Ok(Self::Decision),
            "invariant" => Ok(Self::Invariant),
            "pitfall" => Ok(Self::Pitfall),
            "concept" => Ok(Self::Concept),
            "preference" => Ok(Self::Preference),
            "episode" => Ok(Self::Episode),
            "file" => Ok(Self::File),
            "commit" => Ok(Self::Commit),
            other => Err(MemoryError::InvalidInput(format!(
                "unknown node kind '{other}'"
            ))),
        }
    }
}

/// Directed edge relation connecting two nodes in project memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    DependsOn,
    RelatesTo,
    PartOf,
    Contradicts,
    Supersedes,
    AnchoredTo,
    ProducedIn,
}

impl EdgeKind {
    /// Canonical `snake_case` string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DependsOn => "depends_on",
            Self::RelatesTo => "relates_to",
            Self::PartOf => "part_of",
            Self::Contradicts => "contradicts",
            Self::Supersedes => "supersedes",
            Self::AnchoredTo => "anchored_to",
            Self::ProducedIn => "produced_in",
        }
    }
}

impl fmt::Display for EdgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EdgeKind {
    type Err = MemoryError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "depends_on" => Ok(Self::DependsOn),
            "relates_to" => Ok(Self::RelatesTo),
            "part_of" => Ok(Self::PartOf),
            "contradicts" => Ok(Self::Contradicts),
            "supersedes" => Ok(Self::Supersedes),
            "anchored_to" => Ok(Self::AnchoredTo),
            "produced_in" => Ok(Self::ProducedIn),
            other => Err(MemoryError::InvalidInput(format!(
                "unknown edge kind '{other}'"
            ))),
        }
    }
}

/// A single node in the project memory graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub kind: NodeKind,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// A directed edge between two nodes, optionally recording an anchor content hash.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub kind: EdgeKind,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default)]
    pub created_at_ms: u64,
}

/// Versioned envelope written as one JSONL line in shards and `snapshot.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventLine {
    pub schema: u32,
    #[serde(flatten)]
    pub event: MemoryEvent,
}

/// Pure append-only operations folded to build the memory [`crate::Graph`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MemoryEvent {
    UpsertNode {
        node: Node,
    },
    AddEdge {
        edge: Edge,
    },
    Batch {
        #[serde(default)]
        nodes: Vec<Node>,
        #[serde(default)]
        edges: Vec<Edge>,
    },
}

/// Normalize a relative anchor path for deterministic IDs and matching.
#[must_use]
pub fn normalize_anchor_path(path: &str) -> &str {
    let mut trimmed = path.trim();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed
}

/// Compute the deterministic anchor node ID for a repository-relative file path.
#[must_use]
pub fn file_node_id(path: &str) -> String {
    let norm = normalize_anchor_path(path);
    let hex = sha256_hex(norm.as_bytes());
    format!("file:{}", &hex[..16])
}

/// Compute the deterministic anchor node ID for a git commit SHA.
#[must_use]
pub fn commit_node_id(sha: &str) -> String {
    let trimmed = sha.trim();
    let hex = sha256_hex(trimmed.as_bytes());
    format!("commit:{}", &hex[..16])
}

/// Generate a deterministic node ID from kind, title, body, and timestamp.
#[must_use]
pub fn generate_node_id(kind: NodeKind, title: &str, body: &str, now_ms: u64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(kind.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(title.as_bytes());
    hasher.update([0]);
    hasher.update(body.as_bytes());
    hasher.update([0]);
    hasher.update(now_ms.to_le_bytes());
    let hex = encode_hex(&hasher.finalize());
    format!("{}-{}", kind.id_prefix(), &hex[..12])
}

/// Validate a node ID string.
pub fn validate_node_id(id: &str) -> Result<(), MemoryError> {
    if id.is_empty() {
        return Err(MemoryError::InvalidInput(
            "node id must not be empty".to_owned(),
        ));
    }
    if id.len() > MAX_ID_LEN {
        return Err(MemoryError::InvalidInput(format!(
            "node id exceeds {MAX_ID_LEN} bytes"
        )));
    }
    if id.chars().any(char::is_control) {
        return Err(MemoryError::InvalidInput(
            "node id must not contain control characters".to_owned(),
        ));
    }
    Ok(())
}

/// Validate a repository-relative anchor file path string.
///
/// Rejects empty or oversized paths, leading/trailing whitespace, leading `/`,
/// backslashes, control characters, empty segments (`//`), `.` or `..` segments,
/// and `.kalita` as the first segment.
pub fn validate_anchor_path(path: &str) -> Result<(), MemoryError> {
    if path.is_empty() {
        return Err(MemoryError::InvalidInput(
            "anchor path must not be empty".to_owned(),
        ));
    }
    if path.len() > MAX_ANCHOR_PATH_LEN {
        return Err(MemoryError::InvalidInput(format!(
            "anchor path exceeds {MAX_ANCHOR_PATH_LEN} bytes"
        )));
    }
    if path.trim() != path {
        return Err(MemoryError::InvalidInput(
            "anchor path must not have leading or trailing whitespace".to_owned(),
        ));
    }
    if path.starts_with('/') {
        return Err(MemoryError::InvalidInput(
            "anchor path must be relative (no leading '/')".to_owned(),
        ));
    }
    if path.contains('\\') {
        return Err(MemoryError::InvalidInput(
            "anchor path must not contain backslashes".to_owned(),
        ));
    }
    if path.chars().any(char::is_control) {
        return Err(MemoryError::InvalidInput(
            "anchor path must not contain control characters".to_owned(),
        ));
    }
    for (idx, segment) in path.split('/').enumerate() {
        if segment.is_empty() {
            return Err(MemoryError::InvalidInput(
                "anchor path must not contain empty segments or trailing '/'".to_owned(),
            ));
        }
        if segment == "." || segment == ".." {
            return Err(MemoryError::InvalidInput(
                "anchor path must not contain '.' or '..' segments".to_owned(),
            ));
        }
        if idx == 0 && segment.eq_ignore_ascii_case(".kalita") {
            return Err(MemoryError::InvalidInput(
                "anchor path must not target '.kalita/'".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Validate a node against all field limits and serialized byte caps.
pub fn validate_node(node: &Node) -> Result<(), MemoryError> {
    validate_node_id(&node.id)?;

    let max_title = if node.kind == NodeKind::File {
        MAX_ANCHOR_PATH_LEN
    } else {
        MAX_TITLE_LEN
    };
    if node.title.is_empty() {
        return Err(MemoryError::InvalidInput(format!(
            "node '{}' title must not be empty",
            node.id
        )));
    }
    if node.title.len() > max_title {
        return Err(MemoryError::InvalidInput(format!(
            "node '{}' title exceeds {max_title} bytes",
            node.id
        )));
    }

    if node.tags.len() > MAX_TAGS {
        return Err(MemoryError::InvalidInput(format!(
            "node '{}' has {} tags (max {MAX_TAGS})",
            node.id,
            node.tags.len()
        )));
    }
    for tag in &node.tags {
        if tag.is_empty() || tag.len() > MAX_TAG_LEN {
            return Err(MemoryError::InvalidInput(format!(
                "node '{}' has invalid tag length (must be 1..={MAX_TAG_LEN} bytes)",
                node.id
            )));
        }
    }

    if node.kind == NodeKind::File {
        validate_anchor_path(node.path.as_deref().unwrap_or(node.title.as_str()))?;
    } else if let Some(path) = &node.path {
        validate_anchor_path(path)?;
    }
    if let Some(sha) = &node.commit_sha
        && (sha.is_empty() || sha.len() > MAX_HASH_LEN)
    {
        return Err(MemoryError::InvalidInput(format!(
            "node '{}' commit_sha length must be 1..={MAX_HASH_LEN} bytes",
            node.id
        )));
    }

    let serialized = serde_json::to_vec(node).map_err(|err| {
        MemoryError::InvalidInput(format!("failed to serialize node '{}': {err}", node.id))
    })?;
    let max_bytes = node.kind.max_node_bytes();
    if serialized.len() > max_bytes {
        return Err(MemoryError::NodeTooLarge {
            id: node.id.clone(),
            size: serialized.len(),
            max_bytes,
        });
    }

    Ok(())
}

/// Validate an edge's endpoints, hash length, and self-loop constraints.
pub fn validate_edge(edge: &Edge) -> Result<(), MemoryError> {
    validate_node_id(&edge.from)?;
    validate_node_id(&edge.to)?;
    if edge.kind == EdgeKind::Supersedes && edge.from == edge.to {
        return Err(MemoryError::InvalidInput(format!(
            "supersedes edge cannot self-loop on '{}'",
            edge.from
        )));
    }
    if let Some(hash) = &edge.content_hash
        && (hash.is_empty() || hash.len() > MAX_HASH_LEN)
    {
        return Err(MemoryError::InvalidInput(format!(
            "edge content_hash length must be 1..={MAX_HASH_LEN} bytes"
        )));
    }
    Ok(())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex(&digest)
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}
