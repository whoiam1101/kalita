/*!
 * Machine-readable graph exports (`export_dot`, `export_mermaid`, `export_json`)
 * supporting full-graph or focused subgraph extraction with mandatory terminal
 * sanitization, defense-in-depth secret redaction, and format-safe escaping.
 */
use crate::{
    error::MemoryError,
    model::Graph,
    redact::redact_secrets,
    schema::{Edge, MEMORY_SCHEMA_VERSION, Node},
};
use kalita_core::sanitize::{sanitize_multi_line, sanitize_single_line};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt::Write as _,
};

const MAX_EXPORT_DEPTH: usize = 8;

struct SelectedSubgraph<'a> {
    nodes: Vec<&'a Node>,
    edges: Vec<&'a Edge>,
    superseded: BTreeSet<String>,
}

fn safe_single(input: &str, extra_secrets: &[String]) -> String {
    redact_secrets(&sanitize_single_line(input), extra_secrets)
}

fn safe_multi(input: &str, extra_secrets: &[String]) -> String {
    redact_secrets(&sanitize_multi_line(input), extra_secrets)
}

/// Export the full graph or a focused subgraph around `target` as Graphviz DOT.
pub fn export_dot(
    graph: &Graph,
    target: Option<&str>,
    depth: usize,
    include_history: bool,
    stale: &BTreeSet<String>,
    extra_secrets: &[String],
) -> Result<String, MemoryError> {
    let SelectedSubgraph {
        nodes,
        edges,
        superseded,
    } = select_subgraph(graph, target, depth, include_history)?;
    let mut out = String::from("digraph kalita_memory {\n");

    for node in &nodes {
        let safe_id = escape_dot(&safe_single(&node.id, extra_secrets));
        let mut label = format!(
            "[{}] {}",
            node.kind.as_str(),
            safe_single(&node.title, extra_secrets)
        );
        if stale.contains(&node.id) {
            label.push_str(" [stale]");
        }
        if superseded.contains(&node.id) {
            label.push_str(" [superseded]");
        }
        let escaped_label = escape_dot(&label);
        let _ = writeln!(out, "  \"{safe_id}\" [label=\"{escaped_label}\"];");
    }

    for edge in &edges {
        let from = escape_dot(&safe_single(&edge.from, extra_secrets));
        let to = escape_dot(&safe_single(&edge.to, extra_secrets));
        let kind = escape_dot(edge.kind.as_str());
        let _ = writeln!(out, "  \"{from}\" -> \"{to}\" [label=\"{kind}\"];");
    }

    out.push_str("}\n");
    Ok(out)
}

/// Export the full graph or a focused subgraph around `target` as a Mermaid `graph TD` diagram.
pub fn export_mermaid(
    graph: &Graph,
    target: Option<&str>,
    depth: usize,
    include_history: bool,
    stale: &BTreeSet<String>,
    extra_secrets: &[String],
) -> Result<String, MemoryError> {
    let SelectedSubgraph {
        nodes,
        edges,
        superseded,
    } = select_subgraph(graph, target, depth, include_history)?;
    let mut id_map: BTreeMap<&str, String> = BTreeMap::new();
    let mut out = String::from("graph TD\n");

    for (idx, node) in nodes.iter().enumerate() {
        let alias = format!("n{idx}");
        id_map.insert(node.id.as_str(), alias.clone());

        let mut raw_label = format!(
            "{}: {}",
            node.kind.as_str(),
            safe_single(&node.title, extra_secrets)
        );
        if stale.contains(&node.id) {
            raw_label.push_str(" [stale]");
        }
        if superseded.contains(&node.id) {
            raw_label.push_str(" [superseded]");
        }
        let escaped = escape_mermaid(&raw_label);
        let _ = writeln!(out, "  {alias}[\"{escaped}\"]");
    }

    for edge in &edges {
        if let (Some(from), Some(to)) =
            (id_map.get(edge.from.as_str()), id_map.get(edge.to.as_str()))
        {
            let label = escape_mermaid(edge.kind.as_str());
            let _ = writeln!(out, "  {from} -->|{label}| {to}");
        }
    }

    Ok(out)
}

#[derive(Serialize)]
struct ExportedGraph {
    schema: u32,
    nodes: Vec<ExportedNode>,
    edges: Vec<ExportedEdge>,
}

#[derive(Serialize)]
struct ExportedNode {
    id: String,
    kind: String,
    title: String,
    body: String,
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_sha: Option<String>,
    stale: bool,
    superseded: bool,
}

#[derive(Serialize)]
struct ExportedEdge {
    from: String,
    kind: String,
    to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_hash: Option<String>,
}

/// Export the full graph or a focused subgraph around `target` as sanitized pretty-printed JSON.
pub fn export_json(
    graph: &Graph,
    target: Option<&str>,
    depth: usize,
    include_history: bool,
    stale: &BTreeSet<String>,
    extra_secrets: &[String],
) -> Result<String, MemoryError> {
    let SelectedSubgraph {
        nodes,
        edges,
        superseded,
    } = select_subgraph(graph, target, depth, include_history)?;

    let exported = ExportedGraph {
        schema: MEMORY_SCHEMA_VERSION,
        nodes: nodes
            .into_iter()
            .map(|node| ExportedNode {
                id: safe_single(&node.id, extra_secrets),
                kind: node.kind.as_str().to_owned(),
                title: safe_single(&node.title, extra_secrets),
                body: safe_multi(&node.body, extra_secrets),
                tags: node
                    .tags
                    .iter()
                    .map(|t| safe_single(t, extra_secrets))
                    .collect(),
                path: node.path.as_deref().map(|p| safe_single(p, extra_secrets)),
                commit_sha: node
                    .commit_sha
                    .as_deref()
                    .map(|s| safe_single(s, extra_secrets)),
                stale: stale.contains(&node.id),
                superseded: superseded.contains(&node.id),
            })
            .collect(),
        edges: edges
            .into_iter()
            .map(|edge| ExportedEdge {
                from: safe_single(&edge.from, extra_secrets),
                kind: edge.kind.as_str().to_owned(),
                to: safe_single(&edge.to, extra_secrets),
                content_hash: edge
                    .content_hash
                    .as_deref()
                    .map(|h| safe_single(h, extra_secrets)),
            })
            .collect(),
    };

    serde_json::to_string_pretty(&exported).map_err(|err| {
        MemoryError::InvalidInput(format!("failed to serialize exported JSON graph: {err}"))
    })
}

fn select_subgraph<'a>(
    graph: &'a Graph,
    target: Option<&str>,
    depth: usize,
    include_history: bool,
) -> Result<SelectedSubgraph<'a>, MemoryError> {
    let superseded = graph.superseded_ids();
    let included_ids: BTreeSet<&'a str> = if let Some(raw_target) = target {
        let resolved = graph
            .resolve_node_id(raw_target)
            .ok_or_else(|| MemoryError::NotFound(raw_target.to_owned()))?;
        let max_depth = depth.min(MAX_EXPORT_DEPTH);
        let mut visited: BTreeSet<&'a str> = BTreeSet::new();
        visited.insert(resolved);
        let mut queue: VecDeque<(&'a str, usize)> = VecDeque::new();
        queue.push_back((resolved, 0));

        while let Some((cur, hop)) = queue.pop_front() {
            if hop >= max_depth {
                continue;
            }
            for edge in graph.outgoing_edges(cur) {
                if let Some(next) = graph.node(&edge.to)
                    && (include_history || !superseded.contains(&next.id))
                    && visited.insert(next.id.as_str())
                {
                    queue.push_back((next.id.as_str(), hop + 1));
                }
            }
            for edge in graph.incoming_edges(cur) {
                if let Some(next) = graph.node(&edge.from)
                    && (include_history || !superseded.contains(&next.id))
                    && visited.insert(next.id.as_str())
                {
                    queue.push_back((next.id.as_str(), hop + 1));
                }
            }
        }
        visited
    } else {
        graph
            .nodes()
            .keys()
            .filter(|id| include_history || !superseded.contains(id.as_str()))
            .map(String::as_str)
            .collect()
    };

    let nodes: Vec<&'a Node> = included_ids
        .iter()
        .filter_map(|id| graph.node(id))
        .collect();
    let edges: Vec<&'a Edge> = graph
        .edges()
        .iter()
        .filter(|edge| {
            included_ids.contains(edge.from.as_str()) && included_ids.contains(edge.to.as_str())
        })
        .collect();

    Ok(SelectedSubgraph {
        nodes,
        edges,
        superseded,
    })
}

fn escape_dot(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_mermaid(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("#quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '|' => out.push_str("#124;"),
            '[' => out.push_str("#91;"),
            ']' => out.push_str("#93;"),
            '(' => out.push_str("#40;"),
            ')' => out.push_str("#41;"),
            '{' => out.push_str("#123;"),
            '}' => out.push_str("#125;"),
            '#' => out.push_str("#35;"),
            ';' => out.push_str("#59;"),
            '`' => out.push_str("#96;"),
            _ => out.push(ch),
        }
    }
    out
}
