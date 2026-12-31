/*!
 * Compact token-budgeted search formatting, detailed node inspection
 * (`show_node`), and bounded 1..=3 hop neighborhood listing (`neighbors`).
 */
use super::{NeighborDirection, NeighborEntry, SearchHit};
use crate::{error::MemoryError, model::Graph, redact::redact_secrets, schema::Node};
use kalita_core::sanitize::{sanitize_multi_line, sanitize_single_line};
use std::{
    collections::{BTreeSet, VecDeque},
    fmt::Write as _,
};

const MAX_SUMMARY_CHARS: usize = 120;

/// Compact formatted search output alongside the exact hit IDs emitted within budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormattedSearch {
    pub text: String,
    pub included_ids: Vec<String>,
}

/// Sanitize control/invisible characters FIRST, then redact secrets so zero-width or ANSI
/// characters injected inside a token cannot defeat redaction.
fn safe_single_line(input: &str, extra_secrets: &[String]) -> String {
    redact_secrets(&sanitize_single_line(input), extra_secrets)
}

fn safe_multi_line(input: &str, extra_secrets: &[String]) -> String {
    redact_secrets(&sanitize_multi_line(input), extra_secrets)
}

/// Format ranked hits as compact `id | kind | flags | summary | key edges` lines bounded by
/// `budget_tokens`, with single-line terminal sanitization followed by secret redaction.
#[must_use]
pub fn format_search_results(
    graph: &Graph,
    hits: &[SearchHit],
    budget_tokens: usize,
    extra_secrets: &[String],
) -> FormattedSearch {
    if hits.is_empty() || budget_tokens == 0 {
        return FormattedSearch {
            text: String::new(),
            included_ids: Vec::new(),
        };
    }

    let mut text = String::new();
    let mut included_ids = Vec::new();
    for hit in hits {
        let line = format_single_hit(graph, hit, extra_secrets);
        let candidate_len = if text.is_empty() {
            line.len()
        } else {
            text.len() + 1 + line.len()
        };
        if candidate_len.div_ceil(4) <= budget_tokens {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line);
            included_ids.push(hit.id.clone());
        } else {
            if text.is_empty() {
                let max_bytes = budget_tokens.saturating_mul(4);
                let truncated = truncate_utf8_bytes(&line, max_bytes);
                if !truncated.is_empty() {
                    text.push_str(truncated);
                    included_ids.push(hit.id.clone());
                }
            }
            break;
        }
    }
    FormattedSearch { text, included_ids }
}

/// Format full details for a single node (by ID or file path), including sanitized and
/// redacted payload, edges, and `supersedes` history chain.
pub fn show_node(
    graph: &Graph,
    id_or_file: &str,
    include_history: bool,
    stale: &BTreeSet<String>,
    extra_secrets: &[String],
) -> Result<String, MemoryError> {
    let resolved = graph
        .resolve_node_id(id_or_file)
        .ok_or_else(|| MemoryError::NotFound(id_or_file.to_owned()))?;
    let node = graph
        .node(resolved)
        .ok_or_else(|| MemoryError::NotFound(id_or_file.to_owned()))?;

    let is_stale = stale.contains(&node.id);
    let is_sup = graph.is_superseded(&node.id);
    let flags = format_flags(is_stale, is_sup);
    let safe_id = safe_single_line(&node.id, extra_secrets);
    let safe_title = safe_single_line(&node.title, extra_secrets);

    let mut out = String::new();
    let _ = writeln!(out, "id: {safe_id}");
    let _ = writeln!(out, "kind: {}", node.kind.as_str());
    let _ = writeln!(out, "flags: {flags}");
    let _ = writeln!(out, "title: {safe_title}");

    if !node.tags.is_empty() {
        let safe_tags: Vec<String> = node
            .tags
            .iter()
            .map(|t| safe_single_line(t, extra_secrets))
            .collect();
        let _ = writeln!(out, "tags: {}", safe_tags.join(", "));
    }
    if let Some(path) = &node.path {
        let safe_path = safe_single_line(path, extra_secrets);
        let _ = writeln!(out, "path: {safe_path}");
    }
    if let Some(sha) = &node.commit_sha {
        let safe_sha = safe_single_line(sha, extra_secrets);
        let _ = writeln!(out, "commit: {safe_sha}");
    }
    if !node.body.is_empty() {
        let safe_body = safe_multi_line(&node.body, extra_secrets);
        let _ = writeln!(out, "body:\n{safe_body}");
    }

    write_node_edges(graph, &node.id, extra_secrets, &mut out);
    write_node_history(graph, &node.id, include_history, extra_secrets, &mut out);
    Ok(out)
}

/// Return a bounded 1..=3 hop neighborhood listing around `id_or_file`.
pub fn neighbors(
    graph: &Graph,
    id_or_file: &str,
    depth: usize,
    include_history: bool,
    stale: &BTreeSet<String>,
) -> Result<Vec<NeighborEntry>, MemoryError> {
    let resolved = graph
        .resolve_node_id(id_or_file)
        .ok_or_else(|| MemoryError::NotFound(id_or_file.to_owned()))?;
    let max_depth = depth.clamp(1, 3);
    let superseded = graph.superseded_ids();

    let mut visited: BTreeSet<&str> = BTreeSet::new();
    visited.insert(resolved);
    let mut queue: VecDeque<(&str, usize)> = VecDeque::new();
    queue.push_back((resolved, 0));

    let mut entries = Vec::new();
    while let Some((cur, hop)) = queue.pop_front() {
        if hop >= max_depth {
            continue;
        }
        let next_hop = hop + 1;

        for edge in graph.outgoing_edges(cur) {
            if let Some(target) = graph.node(&edge.to)
                && (include_history || !superseded.contains(&target.id))
                && visited.insert(target.id.as_str())
            {
                entries.push(NeighborEntry {
                    id: target.id.clone(),
                    kind: target.kind,
                    title: target.title.clone(),
                    hop: next_hop,
                    direction: NeighborDirection::Outgoing,
                    edge_kind: edge.kind,
                    via: cur.to_owned(),
                    stale: stale.contains(&target.id),
                    superseded: superseded.contains(&target.id),
                });
                queue.push_back((target.id.as_str(), next_hop));
            }
        }

        for edge in graph.incoming_edges(cur) {
            if let Some(source) = graph.node(&edge.from)
                && (include_history || !superseded.contains(&source.id))
                && visited.insert(source.id.as_str())
            {
                entries.push(NeighborEntry {
                    id: source.id.clone(),
                    kind: source.kind,
                    title: source.title.clone(),
                    hop: next_hop,
                    direction: NeighborDirection::Incoming,
                    edge_kind: edge.kind,
                    via: cur.to_owned(),
                    stale: stale.contains(&source.id),
                    superseded: superseded.contains(&source.id),
                });
                queue.push_back((source.id.as_str(), next_hop));
            }
        }
    }

    Ok(entries)
}

/// Format [`NeighborEntry`] items as compact sanitized and redacted single-line records.
#[must_use]
pub fn format_neighbors(entries: &[NeighborEntry], extra_secrets: &[String]) -> String {
    let mut out = String::new();
    for entry in entries {
        let arrow = match entry.direction {
            NeighborDirection::Outgoing => "->",
            NeighborDirection::Incoming => "<-",
        };
        let id = safe_single_line(&entry.id, extra_secrets);
        let via = safe_single_line(&entry.via, extra_secrets);
        let title = safe_single_line(&entry.title, extra_secrets);
        let flags = format_flags(entry.stale, entry.superseded);
        if !out.is_empty() {
            out.push('\n');
        }
        let _ = write!(
            out,
            "hop={} | {via} {arrow} {} {id} | {} | {flags} | {title}",
            entry.hop,
            entry.edge_kind.as_str(),
            entry.kind.as_str()
        );
    }
    out
}

fn write_node_edges(graph: &Graph, id: &str, extra_secrets: &[String], out: &mut String) {
    let outgoing = graph.outgoing_edges(id);
    let incoming = graph.incoming_edges(id);
    if outgoing.is_empty() && incoming.is_empty() {
        return;
    }
    out.push_str("edges:\n");
    for edge in outgoing {
        let to = safe_single_line(&edge.to, extra_secrets);
        if let Some(hash) = &edge.content_hash {
            let h = safe_single_line(hash, extra_secrets);
            let _ = writeln!(out, "  -> {} {to} (hash={h})", edge.kind.as_str());
        } else {
            let _ = writeln!(out, "  -> {} {to}", edge.kind.as_str());
        }
    }
    for edge in incoming {
        let from = safe_single_line(&edge.from, extra_secrets);
        let _ = writeln!(out, "  <- {} {from}", edge.kind.as_str());
    }
}

fn write_node_history(
    graph: &Graph,
    id: &str,
    include_history: bool,
    extra_secrets: &[String],
    out: &mut String,
) {
    let chain = graph.supersedes_chain(id);
    let replacements = graph.superseded_by(id);
    if chain.len() <= 1 && replacements.is_empty() {
        return;
    }
    out.push_str("history:\n");
    for newer in replacements {
        let nid = safe_single_line(&newer.id, extra_secrets);
        let ntitle = safe_single_line(&newer.title, extra_secrets);
        let _ = writeln!(out, "  superseded_by: {nid} | {ntitle}");
    }
    for older in chain.into_iter().skip(1) {
        let oid = safe_single_line(&older.id, extra_secrets);
        let otitle = safe_single_line(&older.title, extra_secrets);
        let _ = writeln!(out, "  supersedes: {oid} | {otitle}");
        if include_history && !older.body.is_empty() {
            let obody = safe_single_line(&older.body, extra_secrets);
            let _ = writeln!(out, "    body: {obody}");
        }
    }
}

fn format_single_hit(graph: &Graph, hit: &SearchHit, extra_secrets: &[String]) -> String {
    let safe_id = safe_single_line(&hit.id, extra_secrets);
    let flags = format_flags(hit.stale, hit.superseded);
    let summary_raw = graph
        .node(&hit.id)
        .map_or_else(|| hit.title.clone(), build_summary_text);
    let summary_redacted = safe_single_line(&summary_raw, extra_secrets);
    let summary = truncate_chars(&summary_redacted, MAX_SUMMARY_CHARS);

    let edges_str = if hit.key_edges.is_empty() {
        "-".to_owned()
    } else {
        hit.key_edges
            .iter()
            .map(|e| safe_single_line(e, extra_secrets))
            .collect::<Vec<_>>()
            .join(", ")
    };

    format!(
        "{safe_id} | {} | {flags} | {summary} | {edges_str}",
        hit.kind.as_str()
    )
}

fn build_summary_text(node: &Node) -> String {
    if node.body.is_empty() {
        node.title.clone()
    } else {
        format!("{}: {}", node.title, node.body)
    }
}

fn format_flags(stale: bool, superseded: bool) -> &'static str {
    match (stale, superseded) {
        (true, true) => "[stale,superseded]",
        (true, false) => "[stale]",
        (false, true) => "[superseded]",
        (false, false) => "-",
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}...")
    } else {
        taken
    }
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
