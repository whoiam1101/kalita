/*!
 * Rebuildable `.kalita/cache/memory.idx` lexical, trigram, and adjacency index
 * keyed by a deterministic SHA-256 manifest fingerprint over `snapshot.jsonl`
 * and sorted event shard files.
 */
use crate::model::Graph;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Format version stored in `.kalita/cache/memory.idx`.
pub const INDEX_FORMAT_VERSION: u32 = 1;
/// Maximum byte size accepted when reading `.kalita/cache/memory.idx` (32 MiB).
pub const MAX_INDEX_BYTES: usize = 32 * 1024 * 1024;

/// Precomputed lexical and trigram features for a single graph node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedDoc {
    pub title_len: u32,
    pub tags_len: u32,
    pub body_len: u32,
    pub title_tf: BTreeMap<String, u32>,
    pub tags_tf: BTreeMap<String, u32>,
    pub body_tf: BTreeMap<String, u32>,
    pub trigrams: Vec<String>,
}

/// Rebuildable search and adjacency index cached in `.kalita/cache/memory.idx`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryIndex {
    pub format_version: u32,
    pub manifest_sha256: String,
    pub doc_count: usize,
    pub avg_title_len: f64,
    pub avg_tags_len: f64,
    pub avg_body_len: f64,
    pub df: BTreeMap<String, u32>,
    pub docs: BTreeMap<String, IndexedDoc>,
    pub neighbors: BTreeMap<String, Vec<String>>,
}

impl MemoryIndex {
    /// Build a fresh deterministic [`MemoryIndex`] from a folded [`Graph`] and manifest hash.
    #[must_use]
    pub fn build(graph: &Graph, manifest_sha256: String) -> Self {
        let mut docs: BTreeMap<String, IndexedDoc> = BTreeMap::new();
        let mut df: BTreeMap<String, u32> = BTreeMap::new();
        let mut total_title_len: u64 = 0;
        let mut total_tags_len: u64 = 0;
        let mut total_body_len: u64 = 0;

        for (id, node) in graph.nodes() {
            let title_tokens = tokenize(&node.title);
            let mut tags_tokens = Vec::new();
            for tag in &node.tags {
                tags_tokens.extend(tokenize(tag));
            }
            if let Some(path) = &node.path {
                tags_tokens.extend(tokenize(path));
            }
            let body_tokens = tokenize(&node.body);

            let title_len = title_tokens.len() as u32;
            let tags_len = tags_tokens.len() as u32;
            let body_len = body_tokens.len() as u32;
            total_title_len += u64::from(title_len);
            total_tags_len += u64::from(tags_len);
            total_body_len += u64::from(body_len);

            let title_tf = term_frequencies(&title_tokens);
            let tags_tf = term_frequencies(&tags_tokens);
            let body_tf = term_frequencies(&body_tokens);

            let mut doc_terms: BTreeSet<&str> = BTreeSet::new();
            for term in title_tf.keys().chain(tags_tf.keys()).chain(body_tf.keys()) {
                doc_terms.insert(term.as_str());
            }
            for term in doc_terms {
                *df.entry(term.to_owned()).or_insert(0) += 1;
            }

            let mut combined = String::with_capacity(node.title.len() + node.body.len() + 64);
            combined.push_str(&node.title);
            for tag in &node.tags {
                combined.push(' ');
                combined.push_str(tag);
            }
            if let Some(path) = &node.path {
                combined.push(' ');
                combined.push_str(path);
            }
            if !node.body.is_empty() {
                combined.push(' ');
                combined.push_str(&node.body);
            }
            let trigrams = char_trigrams(&combined);

            docs.insert(
                id.clone(),
                IndexedDoc {
                    title_len,
                    tags_len,
                    body_len,
                    title_tf,
                    tags_tf,
                    body_tf,
                    trigrams,
                },
            );
        }

        let doc_count = docs.len();
        let denom = (doc_count.max(1)) as f64;
        let avg_title_len = (total_title_len as f64) / denom;
        let avg_tags_len = (total_tags_len as f64) / denom;
        let avg_body_len = (total_body_len as f64) / denom;

        let mut neighbors: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for id in graph.nodes().keys() {
            let mut adj: BTreeSet<String> = BTreeSet::new();
            for edge in graph.outgoing_edges(id) {
                if graph.node(&edge.to).is_some() && edge.to != *id {
                    adj.insert(edge.to.clone());
                }
            }
            for edge in graph.incoming_edges(id) {
                if graph.node(&edge.from).is_some() && edge.from != *id {
                    adj.insert(edge.from.clone());
                }
            }
            neighbors.insert(id.clone(), adj.into_iter().collect());
        }

        Self {
            format_version: INDEX_FORMAT_VERSION,
            manifest_sha256,
            doc_count,
            avg_title_len,
            avg_tags_len,
            avg_body_len,
            df,
            docs,
            neighbors,
        }
    }

    /// Check whether this cached index matches the expected format version and manifest hash.
    #[must_use]
    pub fn matches_manifest(&self, manifest_sha256: &str) -> bool {
        self.format_version == INDEX_FORMAT_VERSION && self.manifest_sha256 == manifest_sha256
    }
}

/// Split text into lowercase Unicode alphanumeric tokens for BM25 indexing and search.
#[must_use]
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Extract sorted, deduplicated 3-character UTF-8-safe trigrams from normalized text.
#[must_use]
pub fn char_trigrams(text: &str) -> Vec<String> {
    let mut chars: Vec<char> = Vec::with_capacity(text.len());
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                chars.push(lower);
            }
            prev_space = false;
        } else if !prev_space {
            chars.push(' ');
            prev_space = true;
        }
    }
    while chars.last() == Some(&' ') {
        chars.pop();
    }

    if chars.len() < 3 {
        return Vec::new();
    }

    let mut set: BTreeSet<String> = BTreeSet::new();
    for window in chars.windows(3) {
        let mut gram = String::with_capacity(12);
        for &c in window {
            gram.push(c);
        }
        set.insert(gram);
    }
    set.into_iter().collect()
}

fn term_frequencies(tokens: &[String]) -> BTreeMap<String, u32> {
    let mut tf: BTreeMap<String, u32> = BTreeMap::new();
    for token in tokens {
        *tf.entry(token.clone()).or_insert(0) += 1;
    }
    tf
}
