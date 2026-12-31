/*!
 * Pure safe Rust hybrid search combining file-anchor matching, BM25 + character
 * 3-gram lexical scoring, and 1–2 hop graph neighborhood expansion.
 */
mod format;

pub use format::{FormattedSearch, format_neighbors, format_search_results, neighbors, show_node};

use crate::{
    index::{IndexedDoc, MemoryIndex, char_trigrams, tokenize},
    model::Graph,
    schema::{EdgeKind, NodeKind, normalize_anchor_path},
};
use std::collections::{BTreeMap, BTreeSet};

// Okapi BM25 defaults: k1 controls TF saturation; b controls field-length normalization.
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
// Field weights prioritize curated titles and tags over longer body prose.
const TITLE_WEIGHT: f64 = 3.0;
const TAGS_WEIGHT: f64 = 2.5;
const BODY_WEIGHT: f64 = 1.0;
// Character 3-grams give bounded typo/identifier-substring recall without overriding exact BM25.
const TRIGRAM_WEIGHT: f64 = 1.5;
// Anchored knowledge nodes outrank the file node itself so active files surface actionable facts first.
const FILE_NODE_EXACT_BOOST: f64 = 4.0;
const FILE_NODE_PARTIAL_BOOST: f64 = 1.5;
const ANCHORED_EXACT_BOOST: f64 = 6.0;
const ANCHORED_PARTIAL_BOOST: f64 = 2.0;
// Cap expansion seeds and decay by hop so graph context enriches top hits without flooding noise.
const MAX_EXPANSION_SEEDS: usize = 8;
const HOP1_DECAY: f64 = 0.35;
const HOP2_DECAY: f64 = 0.12;
const MAX_KEY_EDGES: usize = 3;

/// Query parameters for deterministic offline hybrid retrieval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    pub query: String,
    pub files: Vec<String>,
    pub include_history: bool,
    pub exclude_ids: BTreeSet<String>,
    pub max_results: usize,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            query: String::new(),
            files: Vec::new(),
            include_history: false,
            exclude_ids: BTreeSet::new(),
            max_results: 20,
        }
    }
}

/// Ranked search result returned by [`search`].
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub id: String,
    pub kind: NodeKind,
    pub title: String,
    pub score: f64,
    pub stale: bool,
    pub superseded: bool,
    pub hop_distance: u8,
    pub key_edges: Vec<String>,
}

/// Edge direction relative to the traversal origin in [`neighbors`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeighborDirection {
    Outgoing,
    Incoming,
}

/// Single entry returned by [`neighbors`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeighborEntry {
    pub id: String,
    pub kind: NodeKind,
    pub title: String,
    pub hop: usize,
    pub direction: NeighborDirection,
    pub edge_kind: EdgeKind,
    pub via: String,
    pub stale: bool,
    pub superseded: bool,
}

/// Conservative deterministic token estimator (~4 bytes per token).
#[must_use]
pub const fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.len().div_ceil(4)
    }
}

/// Rank graph nodes using file-anchor boost, BM25 + 3-gram lexical overlap, and 1–2 hop expansion.
#[must_use]
pub fn search(
    graph: &Graph,
    index: &MemoryIndex,
    query: &SearchQuery,
    stale: &BTreeSet<String>,
) -> Vec<SearchHit> {
    if graph.nodes().is_empty() || (query.query.trim().is_empty() && query.files.is_empty()) {
        return Vec::new();
    }

    let superseded = graph.superseded_ids();
    let mut direct_scores: BTreeMap<String, f64> = BTreeMap::new();

    // Signal 1: file-anchor match.
    apply_file_anchor_scores(graph, &query.files, &mut direct_scores);

    // Signal 2: lexical BM25 (title > tags > body) + character 3-gram overlap.
    apply_lexical_scores(index, &query.query, &mut direct_scores);

    // Signal 3: 1–2 hop graph expansion from top direct seeds.
    let (final_scores, hops) = expand_graph_neighborhood(
        graph,
        index,
        &direct_scores,
        &superseded,
        query.include_history,
    );

    let mut hits: Vec<SearchHit> = final_scores
        .into_iter()
        .filter_map(|(id, score)| {
            if score <= 0.0 || query.exclude_ids.contains(&id) {
                return None;
            }
            let is_sup = superseded.contains(&id);
            if !query.include_history && is_sup {
                return None;
            }
            let node = graph.node(&id)?;
            Some(SearchHit {
                kind: node.kind,
                title: node.title.clone(),
                score,
                stale: stale.contains(&id),
                superseded: is_sup,
                hop_distance: *hops.get(&id).unwrap_or(&0),
                key_edges: collect_key_edges(graph, &id),
                id,
            })
        })
        .collect();

    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
    if query.max_results > 0 {
        hits.truncate(query.max_results);
    }
    hits
}

fn apply_file_anchor_scores(graph: &Graph, files: &[String], scores: &mut BTreeMap<String, f64>) {
    if files.is_empty() {
        return;
    }
    let query_files: Vec<&str> = files
        .iter()
        .map(|f| normalize_anchor_path(f))
        .filter(|f| !f.is_empty())
        .collect();
    if query_files.is_empty() {
        return;
    }

    for (id, node) in graph.nodes() {
        if node.kind != NodeKind::File {
            continue;
        }
        let node_path = normalize_anchor_path(node.path.as_deref().unwrap_or(node.title.as_str()));
        if node_path.is_empty() {
            continue;
        }
        let mut best_file_boost = 0.0_f64;
        let mut best_anchor_boost = 0.0_f64;

        for &qf in &query_files {
            if node_path == qf {
                best_file_boost = best_file_boost.max(FILE_NODE_EXACT_BOOST);
                best_anchor_boost = best_anchor_boost.max(ANCHORED_EXACT_BOOST);
            } else if is_path_suffix_match(node_path, qf) {
                best_file_boost = best_file_boost.max(FILE_NODE_PARTIAL_BOOST);
                best_anchor_boost = best_anchor_boost.max(ANCHORED_PARTIAL_BOOST);
            }
        }

        if best_file_boost > 0.0 {
            *scores.entry(id.clone()).or_insert(0.0) += best_file_boost;
            for edge in graph.incoming_edges(id) {
                if edge.kind == EdgeKind::AnchoredTo {
                    *scores.entry(edge.from.clone()).or_insert(0.0) += best_anchor_boost;
                }
            }
        }
    }
}

fn is_path_suffix_match(a: &str, b: &str) -> bool {
    (a.len() > b.len() && a.ends_with(b) && a.as_bytes()[a.len() - b.len() - 1] == b'/')
        || (b.len() > a.len() && b.ends_with(a) && b.as_bytes()[b.len() - a.len() - 1] == b'/')
}

fn apply_lexical_scores(index: &MemoryIndex, query: &str, scores: &mut BTreeMap<String, f64>) {
    let q_tokens = tokenize(query);
    let q_trigrams = char_trigrams(query);
    if q_tokens.is_empty() && q_trigrams.is_empty() {
        return;
    }

    let unique_tokens: BTreeSet<&str> = q_tokens.iter().map(String::as_str).collect();
    let n = index.doc_count.max(1) as f64;

    for (id, doc) in &index.docs {
        let mut lex_score = 0.0_f64;

        for &term in &unique_tokens {
            let df = f64::from(*index.df.get(term).unwrap_or(&0));
            if df == 0.0 {
                continue;
            }
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            lex_score +=
                TITLE_WEIGHT * bm25_field(doc, Field::Title, term, idf, index.avg_title_len);
            lex_score += TAGS_WEIGHT * bm25_field(doc, Field::Tags, term, idf, index.avg_tags_len);
            lex_score += BODY_WEIGHT * bm25_field(doc, Field::Body, term, idf, index.avg_body_len);
        }

        if !q_trigrams.is_empty() && !doc.trigrams.is_empty() {
            let overlap = sorted_overlap_count(&q_trigrams, &doc.trigrams);
            if overlap > 0 {
                let dice =
                    (2.0 * (overlap as f64)) / ((q_trigrams.len() + doc.trigrams.len()) as f64);
                lex_score += TRIGRAM_WEIGHT * dice;
            }
        }

        if lex_score > 0.0 {
            *scores.entry(id.clone()).or_insert(0.0) += lex_score;
        }
    }
}

#[derive(Clone, Copy)]
enum Field {
    Title,
    Tags,
    Body,
}

fn bm25_field(doc: &IndexedDoc, field: Field, term: &str, idf: f64, avg_len: f64) -> f64 {
    let (tf_map, doc_len) = match field {
        Field::Title => (&doc.title_tf, doc.title_len),
        Field::Tags => (&doc.tags_tf, doc.tags_len),
        Field::Body => (&doc.body_tf, doc.body_len),
    };
    let Some(&tf_raw) = tf_map.get(term) else {
        return 0.0;
    };
    let tf = f64::from(tf_raw);
    let dl = f64::from(doc_len);
    let avg = avg_len.max(1.0);
    let denom = tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avg));
    idf * ((tf * (BM25_K1 + 1.0)) / denom)
}

fn sorted_overlap_count(a: &[String], b: &[String]) -> usize {
    let (mut i, mut j, mut count) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                count += 1;
                i += 1;
                j += 1;
            }
        }
    }
    count
}

fn expand_graph_neighborhood(
    graph: &Graph,
    index: &MemoryIndex,
    direct_scores: &BTreeMap<String, f64>,
    superseded: &BTreeSet<String>,
    include_history: bool,
) -> (BTreeMap<String, f64>, BTreeMap<String, u8>) {
    let mut final_scores = direct_scores.clone();
    let mut hops: BTreeMap<String, u8> = direct_scores.keys().map(|id| (id.clone(), 0u8)).collect();

    let mut seeds: Vec<(&String, f64)> = direct_scores
        .iter()
        .filter(|(id, score)| {
            **score > 0.0 && (include_history || !superseded.contains(id.as_str()))
        })
        .map(|(id, &score)| (id, score))
        .collect();
    seeds.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    seeds.truncate(MAX_EXPANSION_SEEDS);

    for (seed_id, seed_score) in seeds {
        let Some(hop1_list) = index.neighbors.get(seed_id) else {
            continue;
        };
        for hop1 in hop1_list {
            if graph.node(hop1).is_none() || (!include_history && superseded.contains(hop1)) {
                continue;
            }
            let boost1 = seed_score * HOP1_DECAY;
            *final_scores.entry(hop1.clone()).or_insert(0.0) += boost1;
            hops.entry(hop1.clone())
                .and_modify(|h| *h = (*h).min(1))
                .or_insert(1);

            if let Some(hop2_list) = index.neighbors.get(hop1) {
                for hop2 in hop2_list {
                    if hop2 == seed_id
                        || graph.node(hop2).is_none()
                        || (!include_history && superseded.contains(hop2))
                    {
                        continue;
                    }
                    let boost2 = seed_score * HOP2_DECAY;
                    *final_scores.entry(hop2.clone()).or_insert(0.0) += boost2;
                    hops.entry(hop2.clone())
                        .and_modify(|h| *h = (*h).min(2))
                        .or_insert(2);
                }
            }
        }
    }

    (final_scores, hops)
}

fn collect_key_edges(graph: &Graph, id: &str) -> Vec<String> {
    let mut edges = Vec::new();
    for edge in graph.outgoing_edges(id) {
        if edges.len() >= MAX_KEY_EDGES {
            break;
        }
        edges.push(format!("-> {}:{}", edge.kind.as_str(), edge.to));
    }
    for edge in graph.incoming_edges(id) {
        if edges.len() >= MAX_KEY_EDGES {
            break;
        }
        edges.push(format!("<- {}:{}", edge.kind.as_str(), edge.from));
    }
    edges
}
