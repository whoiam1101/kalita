/*!
 * Terminal visualization (`render_tree`, `render_overview`) with ANSI-16 color
 * styling, mandatory ECMA-48/OSC/C0/BiDi sanitization plus defense-in-depth
 * secret redaction, and machine-readable exports (`export_dot`, `export_mermaid`,
 * `export_json`).
 */
mod export;

pub use export::{export_dot, export_json, export_mermaid};

use crate::{
    error::MemoryError,
    model::Graph,
    redact::redact_secrets,
    schema::{Node, NodeKind},
};
use kalita_core::sanitize::sanitize_single_line;
use std::{collections::BTreeSet, fmt::Write as _};

const MAX_RENDER_DEPTH: usize = 8;
/// Hard total line cap for [`render_tree`] to prevent exponential blowup on dense cliques.
pub const MAX_RENDER_LINES: usize = 500;
const ANSI_RESET: &str = "\x1b[0m";
const ANSI_DIM: &str = "\x1b[90m";
const ANSI_YELLOW: &str = "\x1b[33m";

#[derive(Clone, Copy)]
enum Direction {
    Outgoing,
    Incoming,
}

struct ChildEdge<'a> {
    direction: Direction,
    edge_kind: &'static str,
    target: &'a Node,
}

struct TreeRenderCtx<'a> {
    graph: &'a Graph,
    max_depth: usize,
    include_history: bool,
    stale: &'a BTreeSet<String>,
    superseded: &'a BTreeSet<String>,
    ansi_color: bool,
    extra_secrets: &'a [String],
}

struct TreeRenderState<'a> {
    ancestors: BTreeSet<&'a str>,
    lines_emitted: usize,
    truncated: bool,
    out: String,
}

fn sanitize_and_redact_single(input: &str, extra_secrets: &[String]) -> String {
    redact_secrets(&sanitize_single_line(input), extra_secrets)
}

/// Render a focused Unicode box-drawing neighborhood tree around `target_id_or_file`.
///
/// Resolves `target_id_or_file` by exact node ID or matching `File` anchor path,
/// protects against graph cycles and exponential clique expansion (capped at
/// [`MAX_RENDER_LINES`]), and sanitizes + redacts every rendered string.
pub fn render_tree(
    graph: &Graph,
    target_id_or_file: &str,
    depth: usize,
    include_history: bool,
    stale: &BTreeSet<String>,
    ansi_color: bool,
    extra_secrets: &[String],
) -> Result<String, MemoryError> {
    let resolved = graph
        .resolve_node_id(target_id_or_file)
        .ok_or_else(|| MemoryError::NotFound(target_id_or_file.to_owned()))?;
    let root = graph
        .node(resolved)
        .ok_or_else(|| MemoryError::NotFound(target_id_or_file.to_owned()))?;

    let max_depth = depth.min(MAX_RENDER_DEPTH);
    let superseded = graph.superseded_ids();
    let mut acc = TreeRenderState {
        ancestors: BTreeSet::new(),
        lines_emitted: 1,
        truncated: false,
        out: String::new(),
    };
    let _ = writeln!(
        acc.out,
        "{}",
        format_node_label(root, stale, &superseded, ansi_color, extra_secrets)
    );

    acc.ancestors.insert(root.id.as_str());
    let ctx = TreeRenderCtx {
        graph,
        max_depth,
        include_history,
        stale,
        superseded: &superseded,
        ansi_color,
        extra_secrets,
    };
    render_children(&ctx, root, 0, "", &mut acc);

    if acc.truncated {
        let marker = paint("... (truncated)", ANSI_DIM, ansi_color);
        let _ = writeln!(acc.out, "{marker}");
    }

    Ok(acc.out)
}

/// Render a summary overview of the memory graph: node counts by kind, total edges,
/// `[stale]` ratio, connected components, top hubs by degree, and orphan nodes.
#[must_use]
pub fn render_overview(
    graph: &Graph,
    stale: &BTreeSet<String>,
    ansi_color: bool,
    extra_secrets: &[String],
) -> String {
    let total_nodes = graph.nodes().len();
    let total_edges = graph.edges().len();
    let superseded = graph.superseded_ids();
    let stale_count = graph
        .nodes()
        .keys()
        .filter(|id| stale.contains(id.as_str()))
        .count();
    let stale_pct = if total_nodes == 0 {
        0.0
    } else {
        (stale_count as f64) * 100.0 / (total_nodes as f64)
    };
    let components = graph.connected_components();
    let hubs = graph.top_hubs(5);
    let orphans = graph.orphan_nodes();

    let mut out = String::new();
    let header = paint("Project Memory Overview", "\x1b[1;36m", ansi_color);
    let _ = writeln!(out, "{header}");
    let _ = writeln!(
        out,
        "nodes: {total_nodes} | edges: {total_edges} | components: {components}"
    );
    let stale_badge = paint("[stale]", ANSI_YELLOW, ansi_color);
    let _ = writeln!(
        out,
        "{stale_badge}: {stale_count}/{total_nodes} ({stale_pct:.1}%) | superseded: {}",
        superseded.len()
    );

    out.push_str("by kind:\n");
    for kind in NodeKind::ALL {
        let count = graph.nodes().values().filter(|n| n.kind == kind).count();
        if count > 0 {
            let k = paint(kind.as_str(), kind_ansi_color(kind), ansi_color);
            let _ = writeln!(out, "  {k}: {count}");
        }
    }

    if !hubs.is_empty() {
        out.push_str("top hubs:\n");
        for (node, deg) in hubs {
            let label = format_node_label(node, stale, &superseded, ansi_color, extra_secrets);
            let _ = writeln!(out, "  {label} (degree {deg})");
        }
    }

    if orphans.is_empty() {
        out.push_str("orphans: 0\n");
    } else {
        let _ = writeln!(out, "orphans: {}", orphans.len());
        for node in orphans.into_iter().take(10) {
            let label = format_node_label(node, stale, &superseded, ansi_color, extra_secrets);
            let _ = writeln!(out, "  {label}");
        }
    }

    out
}

fn render_children<'a>(
    ctx: &TreeRenderCtx<'a>,
    current: &'a Node,
    level: usize,
    prefix: &str,
    state: &mut TreeRenderState<'a>,
) {
    if level >= ctx.max_depth || state.truncated {
        return;
    }

    let children = collect_child_edges(ctx.graph, &current.id, ctx.include_history, ctx.superseded);
    let count = children.len();
    for (idx, child) in children.into_iter().enumerate() {
        if state.lines_emitted >= MAX_RENDER_LINES {
            state.truncated = true;
            return;
        }
        let is_last = idx + 1 == count;
        let branch = match (is_last, child.direction) {
            (false, Direction::Outgoing) => "├─▶",
            (false, Direction::Incoming) => "├─◀",
            (true, Direction::Outgoing) => "└─▶",
            (true, Direction::Incoming) => "└─◀",
        };
        let styled_branch = paint(branch, ANSI_DIM, ctx.ansi_color);
        let styled_edge = paint(child.edge_kind, ANSI_DIM, ctx.ansi_color);
        let label = format_node_label(
            child.target,
            ctx.stale,
            ctx.superseded,
            ctx.ansi_color,
            ctx.extra_secrets,
        );

        state.lines_emitted += 1;
        if state.ancestors.contains(child.target.id.as_str()) {
            let cycle = paint("(cycle)", ANSI_DIM, ctx.ansi_color);
            let _ = writeln!(
                state.out,
                "{prefix}{styled_branch} {styled_edge} ── {label} {cycle}"
            );
            continue;
        }

        let _ = writeln!(
            state.out,
            "{prefix}{styled_branch} {styled_edge} ── {label}"
        );

        if level + 1 < ctx.max_depth {
            let next_prefix = if is_last {
                format!("{prefix}   ")
            } else {
                format!("{prefix}│  ")
            };
            state.ancestors.insert(child.target.id.as_str());
            render_children(ctx, child.target, level + 1, &next_prefix, state);
            state.ancestors.remove(child.target.id.as_str());
            if state.truncated {
                return;
            }
        }
    }
}

fn collect_child_edges<'a>(
    graph: &'a Graph,
    id: &str,
    include_history: bool,
    superseded: &BTreeSet<String>,
) -> Vec<ChildEdge<'a>> {
    let mut children = Vec::new();
    for edge in graph.outgoing_edges(id) {
        if let Some(target) = graph.node(&edge.to)
            && (include_history || !superseded.contains(&target.id))
        {
            children.push(ChildEdge {
                direction: Direction::Outgoing,
                edge_kind: edge.kind.as_str(),
                target,
            });
        }
    }
    for edge in graph.incoming_edges(id) {
        if let Some(source) = graph.node(&edge.from)
            && (include_history || !superseded.contains(&source.id))
        {
            children.push(ChildEdge {
                direction: Direction::Incoming,
                edge_kind: edge.kind.as_str(),
                target: source,
            });
        }
    }
    children
}

fn format_node_label(
    node: &Node,
    stale: &BTreeSet<String>,
    superseded: &BTreeSet<String>,
    ansi_color: bool,
    extra_secrets: &[String],
) -> String {
    let safe_id = sanitize_and_redact_single(&node.id, extra_secrets);
    let safe_title = sanitize_and_redact_single(&node.title, extra_secrets);
    let badge = if node.kind == NodeKind::File {
        paint("[file]", kind_ansi_color(node.kind), ansi_color)
    } else {
        paint(
            &format!("[{}:{safe_id}]", node.kind.as_str()),
            kind_ansi_color(node.kind),
            ansi_color,
        )
    };

    let display_title = if node.kind == NodeKind::File {
        node.path
            .as_deref()
            .map_or(safe_title, |p| sanitize_and_redact_single(p, extra_secrets))
    } else {
        safe_title
    };

    let mut label = format!("{badge} {display_title}");
    if stale.contains(&node.id) {
        label.push(' ');
        label.push_str(&paint("[stale]", ANSI_YELLOW, ansi_color));
    }
    if superseded.contains(&node.id) {
        label.push(' ');
        label.push_str(&paint("[superseded]", ANSI_DIM, ansi_color));
    }
    label
}

const fn kind_ansi_color(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Decision => "\x1b[36m",
        NodeKind::Invariant => "\x1b[32m",
        NodeKind::Pitfall => "\x1b[31m",
        NodeKind::Concept => "\x1b[34m",
        NodeKind::Preference => "\x1b[35m",
        NodeKind::Episode => "\x1b[90m",
        NodeKind::File => "\x1b[33m",
        NodeKind::Commit => "\x1b[94m",
    }
}

fn paint(text: &str, code: &str, ansi_color: bool) -> String {
    if ansi_color {
        format!("{code}{text}{ANSI_RESET}")
    } else {
        text.to_owned()
    }
}
