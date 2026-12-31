/*!
 * Integration tests for pure safe Rust hybrid search (file-anchor boost, BM25 +
 * trigrams, 1–2 hop graph expansion, budget cap, `exclude_ids`), `show_node`,
 * `neighbors`, and transparent `.kalita/cache/memory.idx` rebuilds.
 */
use kalita_memory::{
    AddNodeInput, AnchorInput, EdgeInput, EdgeKind, MemoryStore, NodeKind, SearchQuery,
    estimate_tokens, format_neighbors, format_search_results, neighbors, search, show_node,
};
use std::{collections::BTreeSet, error::Error, fs, os::unix::fs::PermissionsExt};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn seed_graph(store: &MemoryStore) -> TestResult {
    store.add_node(
        "s1.jsonl",
        AddNodeInput {
            id: Some("p-sigterm".to_owned()),
            kind: NodeKind::Pitfall,
            title: "sigterm-group-delay".to_owned(),
            body: "child shells ignore SIGTERM unless process group is signaled".to_owned(),
            tags: vec!["runner".to_owned(), "signals".to_owned()],
            path: None,
            commit_sha: None,
            anchors: vec![AnchorInput {
                path: "crates/kalita-host/src/runner.rs".to_owned(),
                content_hash: Some("hash-runner".to_owned()),
            }],
            edges: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;

    store.add_node(
        "s1.jsonl",
        AddNodeInput {
            id: Some("i-orphan".to_owned()),
            kind: NodeKind::Invariant,
            title: "no-orphan-processes".to_owned(),
            body: "every spawned bash tree must exit before tool return".to_owned(),
            tags: vec!["lifecycle".to_owned()],
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 110,
        },
        &[],
    )?;
    store.link_nodes(
        "s1.jsonl",
        "p-sigterm",
        EdgeInput {
            kind: EdgeKind::DependsOn,
            to: "i-orphan".to_owned(),
            content_hash: None,
        },
        115,
        &[],
    )?;

    store.add_node(
        "s1.jsonl",
        AddNodeInput {
            id: Some("c-reap".to_owned()),
            kind: NodeKind::Concept,
            title: "zombie-reaping-contract".to_owned(),
            body: "waitpid reaps background grandchildren cleanly".to_owned(),
            tags: vec!["unix".to_owned()],
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: vec![EdgeInput {
                kind: EdgeKind::RelatesTo,
                to: "i-orphan".to_owned(),
                content_hash: None,
            }],
            now_ms: 120,
        },
        &[],
    )?;

    store.add_node(
        "s1.jsonl",
        AddNodeInput {
            id: Some("d-unrelated".to_owned()),
            kind: NodeKind::Decision,
            title: "toml-config-schema".to_owned(),
            body: "store provider endpoints in user config outside repository".to_owned(),
            tags: vec!["config".to_owned()],
            path: None,
            commit_sha: None,
            anchors: vec![AnchorInput {
                path: "crates/kalita-host/src/config.rs".to_owned(),
                content_hash: Some("hash-config".to_owned()),
            }],
            edges: Vec::new(),
            now_ms: 130,
        },
        &[],
    )?;
    Ok(())
}

#[test]
fn hybrid_search_combines_file_anchor_bm25_trigrams_and_graph_hops() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    seed_graph(&store)?;

    let (graph, index) = store.load_indexed()?;
    let stale = BTreeSet::from(["p-sigterm".to_owned()]);

    // Query with file anchor + lexical term ranks anchored pitfall #1, expands 1-hop to i-orphan,
    // and 2-hop to c-reap even though neither mentions "sigterm".
    let hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: "sigterm".to_owned(),
            files: vec!["crates/kalita-host/src/runner.rs".to_owned()],
            include_history: false,
            exclude_ids: BTreeSet::new(),
            max_results: 10,
        },
        &stale,
    );
    assert!(hits.len() >= 3);
    assert_eq!(hits[0].id, "p-sigterm");
    assert!(hits[0].stale);

    let hit_ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    assert!(
        hit_ids.contains(&"i-orphan"),
        "1-hop neighbor missing: {hit_ids:?}"
    );
    assert!(
        hit_ids.contains(&"c-reap"),
        "2-hop neighbor missing: {hit_ids:?}"
    );
    assert!(!hit_ids.contains(&"d-unrelated"));

    // Trigram fallback finds partial token match ("reaping" via "reap").
    let trigram_hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: "reapng".to_owned(),
            ..SearchQuery::default()
        },
        &stale,
    );
    assert!(trigram_hits.iter().any(|h| h.id == "c-reap"));

    // `exclude_ids` deduplicates already-injected nodes.
    let dedup_hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: "sigterm".to_owned(),
            files: vec!["crates/kalita-host/src/runner.rs".to_owned()],
            exclude_ids: BTreeSet::from(["p-sigterm".to_owned()]),
            ..SearchQuery::default()
        },
        &stale,
    );
    assert!(!dedup_hits.iter().any(|h| h.id == "p-sigterm"));

    // Budget cap strictly bounds formatted output tokens and reports exact included_ids.
    let tight = format_search_results(&graph, &hits, 25, &[]);
    assert_ne!(tight.text, "");
    assert!(
        estimate_tokens(&tight.text) <= 25,
        "output exceeded budget: {} tokens in {:?}",
        estimate_tokens(&tight.text),
        tight.text
    );
    assert!(tight.text.contains("[stale]"));
    assert_eq!(tight.included_ids, vec!["p-sigterm".to_owned()]);

    // Multi-hit cutoff: budget fitting 2 hits excludes later hits and matches included_ids.
    let full = format_search_results(&graph, &hits, 2000, &[]);
    let first_two_lines: String = full.text.lines().take(2).collect::<Vec<_>>().join("\n");
    let two_budget = estimate_tokens(&first_two_lines);
    let partial = format_search_results(&graph, &hits, two_budget, &[]);
    assert_eq!(partial.included_ids.len(), 2);
    assert_eq!(partial.text.lines().count(), 2);
    assert!(partial.included_ids.len() < hits.len());
    Ok(())
}

fn concept_node(
    id: &str,
    title: &str,
    anchor: Option<&str>,
    links: &[&str],
    now_ms: u64,
) -> AddNodeInput {
    AddNodeInput {
        id: Some(id.to_owned()),
        kind: NodeKind::Concept,
        title: title.to_owned(),
        body: String::new(),
        tags: Vec::new(),
        path: None,
        commit_sha: None,
        anchors: anchor
            .map(|p| AnchorInput {
                path: p.to_owned(),
                content_hash: None,
            })
            .into_iter()
            .collect(),
        edges: links
            .iter()
            .map(|&to| EdgeInput {
                kind: EdgeKind::RelatesTo,
                to: to.to_owned(),
                content_hash: None,
            })
            .collect(),
        now_ms,
    }
}

#[test]
fn triangle_min_hop_distance_file_only_signal_and_suffix_boundary() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    // Triangle S -- A -- B -- S so B is reached via S->A->B (hop 2) AND directly S->B (hop 1).
    store.add_node(
        "t.jsonl",
        concept_node(
            "s-seed",
            "unique-seed-token",
            Some("src/my_runner.rs"),
            &[],
            10,
        ),
        &[],
    )?;
    store.add_node(
        "t.jsonl",
        concept_node("a-node", "alpha", None, &["s-seed"], 20),
        &[],
    )?;
    store.add_node(
        "t.jsonl",
        concept_node(
            "b-node",
            "beta",
            Some("crates/kalita-host/src/runner.rs"),
            &["a-node", "s-seed"],
            30,
        ),
        &[],
    )?;

    let (graph, index) = store.load_indexed()?;
    let stale = BTreeSet::new();

    // Lexically query "unique-seed-token": a-node is sorted before b-node, so a-node visits b-node
    // at hop 2 first, then s-seed visits b-node directly at hop 1 -> b-node MUST report hop 1!
    let hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: "unique-seed-token".to_owned(),
            ..SearchQuery::default()
        },
        &stale,
    );
    let b_hit = hits
        .iter()
        .find(|h| h.id == "b-node")
        .ok_or("missing b-node")?;
    assert_eq!(b_hit.hop_distance, 1);

    // File-anchor-only query with suffix "runner.rs" matches "crates/.../runner.rs" (b-node),
    // and does NOT falsely match "src/my_runner.rs" (s-seed) as a direct file match!
    let file_hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: String::new(),
            files: vec!["runner.rs".to_owned()],
            ..SearchQuery::default()
        },
        &stale,
    );
    assert_eq!(file_hits[0].id, "b-node");
    assert_eq!(file_hits[0].hop_distance, 0);
    let s_hit = file_hits.iter().find(|h| h.id == "s-seed");
    assert!(s_hit.is_none_or(|h| h.hop_distance > 0));
    Ok(())
}

#[test]
fn cache_index_rebuilds_transparently_on_missing_corrupt_or_stale_cache() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    seed_graph(&store)?;

    let (graph1, idx1) = store.load_indexed()?;
    assert!(store.index_path().is_file());
    let query = SearchQuery {
        query: "sigterm orphan".to_owned(),
        files: vec!["crates/kalita-host/src/runner.rs".to_owned()],
        ..SearchQuery::default()
    };
    let stale = BTreeSet::new();
    let baseline = search(&graph1, &idx1, &query, &stale);

    // 1. Delete `cache/memory.idx` -> zero data loss, identical results, cache rebuilt.
    fs::remove_file(store.index_path())?;
    let (graph2, idx2) = store.load_indexed()?;
    assert!(store.index_path().is_file());
    assert_eq!(search(&graph2, &idx2, &query, &stale), baseline);

    // 2. Corrupt `cache/memory.idx` -> transparently rebuilt.
    fs::write(store.index_path(), b"{not valid json")?;
    let (graph3, idx3) = store.load_indexed()?;
    assert_eq!(search(&graph3, &idx3, &query, &stale), baseline);
    assert_eq!(idx3.manifest_sha256, idx1.manifest_sha256);

    // 3. Wrong permissions (`0644`) -> rebuilt and tightened back to `0600`.
    fs::set_permissions(store.index_path(), fs::Permissions::from_mode(0o644))?;
    let (_graph4, idx4) = store.load_indexed()?;
    assert_eq!(idx4.manifest_sha256, idx1.manifest_sha256);
    let perms = fs::symlink_metadata(store.index_path())?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(perms, 0o600);

    // 4. Append new event -> stale manifest triggers rebuild and picks up new node.
    store.add_node(
        "s2.jsonl",
        AddNodeInput {
            id: Some("d-new".to_owned()),
            kind: NodeKind::Decision,
            title: "sigterm-grace-window".to_owned(),
            body: "wait 200ms before SIGKILL".to_owned(),
            tags: vec!["signals".to_owned()],
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 200,
        },
        &[],
    )?;
    let (graph5, idx5) = store.load_indexed()?;
    assert_ne!(idx5.manifest_sha256, idx1.manifest_sha256);
    let updated = search(&graph5, &idx5, &query, &stale);
    assert!(updated.iter().any(|h| h.id == "d-new"));
    Ok(())
}

#[test]
fn show_node_and_neighbors_respect_bounds_and_history() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    seed_graph(&store)?;

    let graph = store.load()?;
    let stale = BTreeSet::from(["p-sigterm".to_owned()]);

    let shown = show_node(&graph, "p-sigterm", true, &stale, &[])?;
    assert!(shown.contains("id: p-sigterm"));
    assert!(shown.contains("flags: [stale]"));
    assert!(shown.contains("-> depends_on i-orphan"));

    // Depth 0 clamps to 1; depth 10 clamps to 3; edge_kind is typed EdgeKind.
    let hop0 = neighbors(&graph, "p-sigterm", 0, false, &stale)?;
    assert!(hop0.iter().all(|n| n.hop == 1));
    assert!(
        hop0.iter()
            .any(|n| n.id == "i-orphan" && n.edge_kind == EdgeKind::DependsOn)
    );

    // Add a 4-hop chain beyond c-reap plus a superseded neighbor to test clamping & history.
    store.add_node(
        "s1.jsonl",
        AddNodeInput {
            id: Some("hop3".to_owned()),
            kind: NodeKind::Concept,
            title: "hop3".to_owned(),
            body: String::new(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: vec![EdgeInput {
                kind: EdgeKind::RelatesTo,
                to: "c-reap".to_owned(),
                content_hash: None,
            }],
            now_ms: 140,
        },
        &[],
    )?;
    store.add_node(
        "s1.jsonl",
        AddNodeInput {
            id: Some("hop4".to_owned()),
            kind: NodeKind::Concept,
            title: "hop4".to_owned(),
            body: String::new(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: vec![EdgeInput {
                kind: EdgeKind::RelatesTo,
                to: "hop3".to_owned(),
                content_hash: None,
            }],
            now_ms: 150,
        },
        &[],
    )?;
    store.supersede_node(
        "s1.jsonl",
        "c-reap",
        AddNodeInput {
            id: Some("c-reap-v2".to_owned()),
            kind: NodeKind::Concept,
            title: "reap-v2".to_owned(),
            body: String::new(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 160,
        },
        &[],
    )?;

    let graph2 = store.load()?;
    // Without history, superseded c-reap is filtered out.
    let no_hist = neighbors(&graph2, "p-sigterm", 10, false, &stale)?;
    assert!(!no_hist.iter().any(|n| n.id == "c-reap"));

    // With history and depth 10 (clamped to 3), hop3 is included but hop4 is excluded.
    let clamped = neighbors(&graph2, "p-sigterm", 10, true, &stale)?;
    let clamped_ids: BTreeSet<&str> = clamped.iter().map(|n| n.id.as_str()).collect();
    assert!(clamped_ids.contains("c-reap"));
    assert!(clamped_ids.contains("hop3"));
    assert!(!clamped_ids.contains("hop4"));

    let rendered = format_neighbors(&clamped, &[]);
    assert!(rendered.contains("hop=1"));
    assert!(rendered.contains("hop=3"));
    Ok(())
}
