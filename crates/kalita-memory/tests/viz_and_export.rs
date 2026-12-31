/*!
 * Integration tests for terminal visualization (`render_tree`, `render_overview`)
 * and machine-readable exports (`export_dot`, `export_mermaid`, `export_json`),
 * including ANSI/OSC 52/C0/BiDi sanitization and escaping checks.
 */
use kalita_memory::{
    AddNodeInput, AnchorInput, Edge, EdgeInput, EdgeKind, Graph, MAX_RENDER_LINES, MemoryError,
    MemoryEvent, MemoryStore, Node, NodeKind, REDACTED, export_dot, export_json, export_mermaid,
    render_overview, render_tree,
};
use std::{collections::BTreeSet, error::Error};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn assert_no_unsafe_terminal_chars(output: &str, allow_ansi_color: bool) {
    for ch in output.chars() {
        if !allow_ansi_color {
            assert_ne!(ch, '\x1b', "raw ESC leaked in {output:?}");
        }
        assert_ne!(ch, '\x07', "BEL leaked in {output:?}");
        assert_ne!(ch, '\x7f', "DEL leaked in {output:?}");
        assert!(
            !('\u{0080}'..='\u{009f}').contains(&ch),
            "C1 control {ch:?} leaked"
        );
        assert!(
            !matches!(
                ch,
                '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
            ),
            "BiDi/invisible scalar {ch:?} leaked in {output:?}"
        );
    }
    assert!(
        !output.contains("]52;"),
        "OSC 52 clipboard payload leaked in {output:?}"
    );
}

#[test]
fn render_tree_and_overview_support_file_resolution_and_stats() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("i04".to_owned()),
            kind: NodeKind::Invariant,
            title: "no-orphan-processes".to_owned(),
            body: "clean process groups".to_owned(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;
    store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("p12".to_owned()),
            kind: NodeKind::Pitfall,
            title: "sigterm-group-delay".to_owned(),
            body: "signals".to_owned(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: vec![AnchorInput {
                path: "crates/kalita-host/src/runner.rs".to_owned(),
                content_hash: Some("hash-1".to_owned()),
            }],
            edges: vec![EdgeInput {
                kind: EdgeKind::DependsOn,
                to: "i04".to_owned(),
                content_hash: None,
            }],
            now_ms: 110,
        },
        &[],
    )?;
    store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("orphan-1".to_owned()),
            kind: NodeKind::Preference,
            title: "short-functions".to_owned(),
            body: "keep files under 500 lines".to_owned(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 120,
        },
        &[],
    )?;

    let graph = store.load()?;
    let stale = BTreeSet::from(["p12".to_owned()]);

    // Resolve tree by file path.
    let tree_plain = render_tree(
        &graph,
        "crates/kalita-host/src/runner.rs",
        2,
        false,
        &stale,
        false,
        &[],
    )?;
    assert_no_unsafe_terminal_chars(&tree_plain, false);
    assert!(tree_plain.contains("[file] crates/kalita-host/src/runner.rs"));
    assert!(tree_plain.contains("anchored_to"));
    assert!(tree_plain.contains("[pitfall:p12] sigterm-group-delay [stale]"));
    assert!(tree_plain.contains("depends_on"));
    assert!(tree_plain.contains("[invariant:i04] no-orphan-processes"));
    assert!(tree_plain.contains('└') || tree_plain.contains('├'));

    // ANSI-16 color mode emits escape codes for styling.
    let tree_color = render_tree(&graph, "p12", 2, false, &stale, true, &[])?;
    assert!(tree_color.contains("\x1b["));

    // Overview includes counts, stale ratio, components, hubs, and orphans.
    let overview = render_overview(&graph, &stale, false, &[]);
    assert_no_unsafe_terminal_chars(&overview, false);
    assert!(overview.contains("nodes: 4 | edges: 2 | components: 2"));
    assert!(overview.contains("[stale]: 1/4 (25.0%)"));
    assert!(overview.contains("top hubs:"));
    assert!(overview.contains("orphans: 1"));
    assert!(overview.contains("orphan-1"));
    Ok(())
}

#[test]
fn neutralizes_ansi_osc52_bidi_and_escapes_dot_mermaid_json() -> TestResult {
    // Construct a raw untrusted graph directly (simulating a foreign shard loaded from disk)
    // so viz/export sanitization and defense-in-depth redaction are tested end-to-end.
    let raw_secret = ["sk-ant-\u{200b}", "api03-ForeignShardSecret12345"].concat();
    let malicious_title = format!(
        "\x1b[31mred\x1b[0m \x1b]52;c;Y2xpcGJvYXJk\x07\u{202e}spoof \"quoted\" [bracket] <tag> & | # ; ` {raw_secret}"
    );
    let malicious_body = "line1\x1b]52;c;ZXZpbA==\x07\u{2066}hidden\nline2\x1b[2Jclear";
    let graph = Graph::from_events([
        MemoryEvent::UpsertNode {
            node: Node {
                id: "n-evil".to_owned(),
                kind: NodeKind::Pitfall,
                title: malicious_title,
                body: malicious_body.to_owned(),
                tags: vec!["tag\x1b[1m\u{200b}clean".to_owned()],
                path: None,
                commit_sha: Some(raw_secret.clone()),
                created_at_ms: 100,
                updated_at_ms: 100,
            },
        },
        MemoryEvent::UpsertNode {
            node: Node {
                id: "file:evil".to_owned(),
                kind: NodeKind::File,
                title: "src/foo\"bar.rs".to_owned(),
                body: String::new(),
                tags: Vec::new(),
                path: Some("src/foo\"bar.rs".to_owned()),
                commit_sha: None,
                created_at_ms: 100,
                updated_at_ms: 100,
            },
        },
        MemoryEvent::AddEdge {
            edge: Edge {
                from: "n-evil".to_owned(),
                kind: EdgeKind::AnchoredTo,
                to: "file:evil".to_owned(),
                content_hash: Some(format!("h1\x1b]52;c;ZXZpbA==\x07{raw_secret}")),
                created_at_ms: 100,
            },
        },
    ]);
    let stale = BTreeSet::from(["n-evil".to_owned()]);

    // 1. Tree (plain & ANSI-16 color) & Overview
    let tree = render_tree(&graph, "n-evil", 2, false, &stale, false, &[])?;
    assert_no_unsafe_terminal_chars(&tree, false);
    assert!(tree.contains("red"));
    assert!(tree.contains("spoof"));
    assert!(tree.contains(REDACTED));
    assert!(!tree.contains("ForeignShardSecret12345"));

    let tree_color = render_tree(&graph, "n-evil", 2, false, &stale, true, &[])?;
    assert_no_unsafe_terminal_chars(&tree_color, true);
    assert!(tree_color.contains("\x1b["));
    assert!(!tree_color.contains("\x1b[31mred"));
    assert!(!tree_color.contains("ForeignShardSecret12345"));

    let overview = render_overview(&graph, &stale, false, &[]);
    assert_no_unsafe_terminal_chars(&overview, false);
    assert!(!overview.contains("ForeignShardSecret12345"));

    // 2. DOT & Mermaid exports: sanitized, escaped, and redacted
    let dot = export_dot(&graph, None, 2, false, &stale, &[])?;
    assert_no_unsafe_terminal_chars(&dot, false);
    assert!(dot.starts_with("digraph kalita_memory {"));
    assert!(dot.contains("\\\"quoted\\\""));
    assert!(!dot.contains("ForeignShardSecret12345"));

    let mermaid = export_mermaid(&graph, Some("n-evil"), 1, false, &stale, &[])?;
    assert_no_unsafe_terminal_chars(&mermaid, false);
    assert!(mermaid.starts_with("graph TD\n"));
    assert!(mermaid.contains("n0[\""));
    assert!(mermaid.contains("#quot;quoted#quot;"));
    assert!(mermaid.contains("&lt;tag&gt;"));
    assert!(mermaid.contains("#124;"));
    assert!(mermaid.contains("-->|anchored_to|"));
    assert!(!mermaid.contains("ForeignShardSecret12345"));

    // 3. JSON export: valid JSON + decoded string fields sanitized & redacted
    let json_text = export_json(&graph, Some("n-evil"), 1, false, &stale, &[])?;
    assert_no_unsafe_terminal_chars(&json_text, false);
    let parsed: serde_json::Value = serde_json::from_str(&json_text)?;
    assert_eq!(parsed["schema"], 1);
    assert_decoded_json_clean(&parsed, "ForeignShardSecret12345")?;
    Ok(())
}

fn assert_decoded_json_clean(parsed: &serde_json::Value, secret_fragment: &str) -> TestResult {
    let nodes = parsed["nodes"].as_array().ok_or("nodes must be array")?;
    assert_eq!(nodes.len(), 2);
    for node in nodes {
        for field in ["id", "kind", "title", "body", "path", "commit_sha"] {
            if let Some(val) = node[field].as_str() {
                assert_no_unsafe_terminal_chars(val, false);
                assert!(!val.contains(secret_fragment));
            }
        }
        if let Some(tags) = node["tags"].as_array() {
            for tag in tags {
                if let Some(val) = tag.as_str() {
                    assert_no_unsafe_terminal_chars(val, false);
                }
            }
        }
    }
    let edges = parsed["edges"].as_array().ok_or("edges must be array")?;
    assert_eq!(edges.len(), 1);
    for edge in edges {
        for field in ["from", "kind", "to", "content_hash"] {
            if let Some(val) = edge[field].as_str() {
                assert_no_unsafe_terminal_chars(val, false);
                assert!(!val.contains(secret_fragment));
            }
        }
    }
    Ok(())
}

#[test]
fn render_tree_protects_against_cycles() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("a".to_owned()),
            kind: NodeKind::Concept,
            title: "node-a".to_owned(),
            body: String::new(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;
    store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("b".to_owned()),
            kind: NodeKind::Concept,
            title: "node-b".to_owned(),
            body: String::new(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: vec![EdgeInput {
                kind: EdgeKind::RelatesTo,
                to: "a".to_owned(),
                content_hash: None,
            }],
            now_ms: 110,
        },
        &[],
    )?;
    store.link_nodes(
        "s.jsonl",
        "a",
        EdgeInput {
            kind: EdgeKind::RelatesTo,
            to: "b".to_owned(),
            content_hash: None,
        },
        120,
        &[],
    )?;

    let graph = store.load()?;
    let tree = render_tree(&graph, "a", 4, false, &BTreeSet::new(), false, &[])?;
    assert!(tree.contains("(cycle)"));
    Ok(())
}

#[test]
fn render_tree_caps_output_lines_on_dense_clique() -> TestResult {
    let mut events = Vec::new();
    for i in 0..10 {
        events.push(MemoryEvent::UpsertNode {
            node: Node {
                id: format!("k{i}"),
                kind: NodeKind::Concept,
                title: format!("clique-{i}"),
                body: String::new(),
                tags: Vec::new(),
                path: None,
                commit_sha: None,
                created_at_ms: i,
                updated_at_ms: i,
            },
        });
    }
    for i in 0..10 {
        for j in (i + 1)..10 {
            events.push(MemoryEvent::AddEdge {
                edge: Edge {
                    from: format!("k{i}"),
                    kind: EdgeKind::RelatesTo,
                    to: format!("k{j}"),
                    content_hash: None,
                    created_at_ms: 100,
                },
            });
        }
    }
    let graph = Graph::from_events(events);
    let tree = render_tree(&graph, "k0", 8, false, &BTreeSet::new(), false, &[])?;
    let line_count = tree.lines().count();
    assert!(
        line_count <= MAX_RENDER_LINES + 1,
        "tree exceeded line cap: {line_count} > {}",
        MAX_RENDER_LINES + 1
    );
    assert!(tree.contains("... (truncated)"));
    Ok(())
}

#[test]
fn viz_exports_redact_extra_secrets_in_custom_node_ids_and_error_display_is_sanitized() -> TestResult
{
    let secret = "sec\"[custom]id".to_owned();
    let custom_id = format!("dec-{secret}-1");
    let graph = Graph::from_events([
        MemoryEvent::UpsertNode {
            node: Node {
                id: custom_id.clone(),
                kind: NodeKind::Decision,
                title: format!("title-{secret}"),
                body: format!("body-{secret}"),
                tags: vec![format!("tag-{secret}")],
                path: None,
                commit_sha: None,
                created_at_ms: 10,
                updated_at_ms: 10,
            },
        },
        MemoryEvent::UpsertNode {
            node: Node {
                id: "dec-peer".to_owned(),
                kind: NodeKind::Decision,
                title: "peer".to_owned(),
                body: String::new(),
                tags: Vec::new(),
                path: None,
                commit_sha: None,
                created_at_ms: 11,
                updated_at_ms: 11,
            },
        },
        MemoryEvent::AddEdge {
            edge: Edge {
                from: custom_id.clone(),
                kind: EdgeKind::RelatesTo,
                to: "dec-peer".to_owned(),
                content_hash: Some(secret.clone()),
                created_at_ms: 12,
            },
        },
    ]);
    let extra = [secret.clone()];
    let empty = BTreeSet::new();

    let tree = render_tree(&graph, &custom_id, 2, false, &empty, false, &extra)?;
    let overview = render_overview(&graph, &empty, false, &extra);
    let dot = export_dot(&graph, None, 2, false, &empty, &extra)?;
    let mermaid = export_mermaid(&graph, None, 2, false, &empty, &extra)?;
    let json_text = export_json(&graph, None, 2, false, &empty, &extra)?;

    for rendered in [&tree, &overview, &dot, &mermaid, &json_text] {
        assert!(!rendered.contains(&secret), "secret leaked: {rendered}");
    }
    assert!(tree.contains("dec-[REDACTED]-1"));
    assert!(overview.contains("dec-[REDACTED]-1"));
    assert!(dot.contains("dec-[REDACTED]-1"));
    assert!(mermaid.contains("title-#91;REDACTED#93;"));
    let parsed: serde_json::Value = serde_json::from_str(&json_text)?;
    assert!(
        parsed["nodes"]
            .as_array()
            .is_some_and(|ns| ns.iter().any(|n| n["id"] == "dec-[REDACTED]-1"))
    );
    assert!(
        parsed["edges"]
            .as_array()
            .is_some_and(|es| es.iter().any(|e| e["from"] == "dec-[REDACTED]-1"))
    );

    // MemoryError::Display sanitizes interpolated untrusted strings.
    let errs = [
        MemoryError::NodeTooLarge {
            id: "id\x1b[31m\u{202e}x".to_owned(),
            size: 3000,
            max_bytes: 2048,
        },
        MemoryError::InvalidInput("bad\x1b]52;c;QUFB\x07".to_owned()),
        MemoryError::NotFound("miss\x1b[2J\nline".to_owned()),
        MemoryError::UnsupportedSchema {
            file: "f\x1b[1m.jsonl".to_owned(),
            line: 1,
            found: 9,
            max: 1,
        },
        MemoryError::CorruptShard {
            file: "s\u{202e}.jsonl".to_owned(),
            line: 2,
            reason: "r\x1b[31m\x07".to_owned(),
        },
        MemoryError::SecurityViolation("sec\x1b[0m\u{200b}".to_owned()),
    ];
    for err in errs {
        let rendered = err.to_string();
        assert_no_unsafe_terminal_chars(&rendered, false);
        assert!(!rendered.contains('\n'), "newline leaked in {rendered:?}");
    }
    Ok(())
}
