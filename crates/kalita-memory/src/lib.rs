/*!
 * `kalita-memory`: persistent project graph memory for Kalita.
 *
 * Provides an independently versioned graph schema, deterministic event folding,
 * UTF-8-safe secret redaction, FD-pinned sharded JSONL storage with atomic
 * compaction and rebuildable indexing, pure safe Rust hybrid retrieval, and
 * sanitized terminal visualization and graph exports.
 */
pub mod error;
pub mod index;
pub mod model;
pub mod redact;
pub mod schema;
pub mod search;
pub mod store;
pub mod viz;

pub use error::MemoryError;
pub use index::{INDEX_FORMAT_VERSION, MemoryIndex, char_trigrams, tokenize};
pub use model::Graph;
pub use redact::{REDACTED, redact_node, redact_secrets};
pub use schema::{
    Edge, EdgeKind, EventLine, MAX_ANCHOR_PATH_LEN, MAX_EDGES_PER_OP, MAX_EPISODIC_NODE_BYTES,
    MAX_EVENT_LINE_BYTES, MAX_HASH_LEN, MAX_ID_LEN, MAX_SEMANTIC_NODE_BYTES, MAX_TAG_LEN, MAX_TAGS,
    MAX_TITLE_LEN, MEMORY_SCHEMA_VERSION, MemoryEvent, Node, NodeKind, commit_node_id,
    file_node_id, generate_node_id, normalize_anchor_path, validate_anchor_path, validate_edge,
    validate_node, validate_node_id,
};
pub use search::{
    FormattedSearch, NeighborDirection, NeighborEntry, SearchHit, SearchQuery, estimate_tokens,
    format_neighbors, format_search_results, neighbors, search, show_node,
};
pub use store::{
    AddNodeInput, AnchorInput, CompactStats, EdgeInput, EpisodeInput, MemoryStore,
    validate_shard_name,
};
pub use viz::{
    MAX_RENDER_LINES, export_dot, export_json, export_mermaid, render_overview, render_tree,
};
