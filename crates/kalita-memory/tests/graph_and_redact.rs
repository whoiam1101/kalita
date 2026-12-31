/*!
 * Integration tests for `supersedes` chains (including cycle safety),
 * automatic `[stale]` detection against current file hashes, and UTF-8-safe
 * secret redaction (both on persistence and retrieval).
 */
use kalita_memory::{
    AddNodeInput, AnchorInput, Edge, EdgeInput, EdgeKind, Graph, MemoryError, MemoryEvent,
    MemoryStore, Node, NodeKind, REDACTED, SearchQuery, format_search_results, redact_secrets,
    search, show_node,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn make_input(id: &str, title: &str, body: &str, now_ms: u64) -> AddNodeInput {
    AddNodeInput {
        id: Some(id.to_owned()),
        kind: NodeKind::Decision,
        title: title.to_owned(),
        body: body.to_owned(),
        tags: Vec::new(),
        path: None,
        commit_sha: None,
        anchors: Vec::new(),
        edges: Vec::new(),
        now_ms,
    }
}

#[test]
fn supersedes_chain_hides_old_by_default_and_handles_cycles() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    store.add_node(
        "s.jsonl",
        make_input("d1", "timeout-policy", "use 5s timeout", 100),
        &[],
    )?;
    store.supersede_node(
        "s.jsonl",
        "d1",
        make_input("d2", "timeout-policy", "use 15s timeout", 200),
        &[],
    )?;
    store.supersede_node(
        "s.jsonl",
        "d2",
        make_input("d3", "timeout-policy", "use 30s timeout", 300),
        &[],
    )?;

    // Self-supersede and multi-node supersedes cycles are rejected on write.
    let sup = |to: &str| EdgeInput {
        kind: EdgeKind::Supersedes,
        to: to.to_owned(),
        content_hash: None,
    };
    assert!(matches!(
        store.link_nodes("s.jsonl", "d3", sup("d3"), 350, &[]),
        Err(MemoryError::InvalidInput(_))
    ));
    assert!(matches!(
        store.link_nodes("s.jsonl", "d1", sup("d3"), 360, &[]),
        Err(MemoryError::InvalidInput(_))
    ));
    assert!(matches!(
        store.supersede_node(
            "s.jsonl",
            "d3",
            make_input("d1", "timeout-policy", "cyclic upsert", 370),
            &[],
        ),
        Err(MemoryError::InvalidInput(_))
    ));

    let (graph, index) = store.load_indexed()?;
    assert!(graph.is_superseded("d1"));
    assert!(graph.is_superseded("d2"));
    assert!(!graph.is_superseded("d3"));

    let chain_ids: Vec<&str> = graph
        .supersedes_chain("d3")
        .into_iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(chain_ids, vec!["d3", "d2", "d1"]);

    // Default search hides superseded nodes d1 and d2.
    let stale = BTreeSet::new();
    let default_hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: "timeout".to_owned(),
            ..SearchQuery::default()
        },
        &stale,
    );
    let default_ids: Vec<&str> = default_hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(default_ids, vec!["d3"]);

    // With include_history = true, superseded nodes appear with superseded = true.
    let history_hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: "timeout".to_owned(),
            include_history: true,
            ..SearchQuery::default()
        },
        &stale,
    );
    let history_ids: BTreeMap<&str, bool> = history_hits
        .iter()
        .map(|h| (h.id.as_str(), h.superseded))
        .collect();
    assert_eq!(history_ids.get("d1"), Some(&true));
    assert_eq!(history_ids.get("d2"), Some(&true));
    assert_eq!(history_ids.get("d3"), Some(&false));
    Ok(())
}

#[test]
fn supersedes_chain_and_superseded_by_are_cycle_safe() {
    let make_node = |id: &str| Node {
        id: id.to_owned(),
        kind: NodeKind::Decision,
        title: id.to_owned(),
        body: String::new(),
        tags: Vec::new(),
        path: None,
        commit_sha: None,
        created_at_ms: 1,
        updated_at_ms: 1,
    };
    let cyclic = Graph::from_events([
        MemoryEvent::UpsertNode {
            node: make_node("a"),
        },
        MemoryEvent::UpsertNode {
            node: make_node("b"),
        },
        MemoryEvent::AddEdge {
            edge: Edge {
                from: "a".to_owned(),
                kind: EdgeKind::Supersedes,
                to: "b".to_owned(),
                content_hash: None,
                created_at_ms: 3,
            },
        },
        MemoryEvent::AddEdge {
            edge: Edge {
                from: "b".to_owned(),
                kind: EdgeKind::Supersedes,
                to: "a".to_owned(),
                content_hash: None,
                created_at_ms: 4,
            },
        },
    ]);
    let cycle_chain: Vec<&str> = cyclic
        .supersedes_chain("a")
        .into_iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(cycle_chain, vec!["a", "b"]);

    let rev_chain: Vec<&str> = cyclic
        .superseded_by("a")
        .into_iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(rev_chain, vec!["b"]);
}

#[test]
fn stale_detection_flags_changed_hash_and_deleted_files() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("p-fresh".to_owned()),
            kind: NodeKind::Pitfall,
            title: "fresh-pitfall".to_owned(),
            body: "anchored to unchanged file".to_owned(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: vec![AnchorInput {
                path: "src/fresh.rs".to_owned(),
                content_hash: Some("hash-1".to_owned()),
            }],
            edges: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;
    store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("p-changed".to_owned()),
            kind: NodeKind::Pitfall,
            title: "changed-pitfall".to_owned(),
            body: "anchored to modified file".to_owned(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: vec![AnchorInput {
                path: "src/changed.rs".to_owned(),
                content_hash: Some("hash-old".to_owned()),
            }],
            edges: Vec::new(),
            now_ms: 110,
        },
        &[],
    )?;
    store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("p-deleted".to_owned()),
            kind: NodeKind::Pitfall,
            title: "deleted-pitfall".to_owned(),
            body: "anchored to deleted file".to_owned(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: vec![AnchorInput {
                path: "src/deleted.rs".to_owned(),
                content_hash: Some("hash-gone".to_owned()),
            }],
            edges: Vec::new(),
            now_ms: 120,
        },
        &[],
    )?;

    let graph = store.load()?;
    let paths = graph.anchored_file_paths();
    assert_eq!(
        paths,
        BTreeSet::from([
            "src/changed.rs".to_owned(),
            "src/deleted.rs".to_owned(),
            "src/fresh.rs".to_owned(),
        ])
    );

    let hashes = BTreeMap::from([
        ("src/fresh.rs".to_owned(), Some("hash-1".to_owned())),
        ("src/changed.rs".to_owned(), Some("hash-new".to_owned())),
        ("src/deleted.rs".to_owned(), None),
    ]);
    let stale = graph.compute_stale(&hashes);
    assert!(!stale.contains("p-fresh"));
    assert!(stale.contains("p-changed"));
    assert!(stale.contains("p-deleted"));
    Ok(())
}

#[test]
fn redacts_known_secrets_and_extra_secrets_utf8_safely() -> TestResult {
    // Build synthetic tokens dynamically so static secret scanners do not trigger on fixtures.
    let ant = ["sk-ant-", "api03-SyntheticValue1234567890"].concat();
    let proj = ["sk-proj-", "SyntheticOpenAIKey9876543210"].concat();
    let ghp = ["ghp_", "AbCdEfGhIjKlMnOpQrStUvWxYz123456"].concat();
    let aws = ["AKIA", "IOSFODNN7EXAMPLE"].concat();
    let slack = ["xoxb-", "1234567890-abcdef123456"].concat();
    let google = ["AIza", "SySyntheticGoogleApiKey1234567890123"].concat();
    let pem = [
        "-----BEGIN ",
        "PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcw\n-----END ",
        "PRIVATE KEY-----",
    ]
    .concat();
    let bearer = ["Bearer ", "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"].concat();
    let env_line = ["CUSTOM_API_KEY=", "super-secret-value-42"].concat();
    let custom = ["custom-internal-", "secret-9999"].concat();

    let text = format!(
        "Привет 🚀 {ant} | {proj} | {ghp} | {aws} | {slack} | {google}\n{pem}\n{bearer}\n{env_line}\n{custom} 日本語"
    );
    let out = redact_secrets(&text, std::slice::from_ref(&custom));

    for secret in [&ant, &proj, &ghp, &aws, &slack, &google, &pem, &custom] {
        assert!(!out.contains(secret), "secret leaked: {secret} in {out}");
    }
    assert!(!out.contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"));
    assert!(!out.contains("super-secret-value-42"));
    assert!(out.contains("Привет 🚀"));
    assert!(out.contains("日本語"));
    assert!(out.contains(REDACTED));

    // Verify automatic redaction on write AND on retrieval formatting.
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    let persisted = store.add_node(
        "s.jsonl",
        make_input(
            "d-sec",
            &format!("auth note {ant}"),
            &format!("header {bearer} and {custom}"),
            100,
        ),
        std::slice::from_ref(&custom),
    )?;
    assert!(!persisted.title.contains(&ant));
    assert!(!persisted.body.contains(&custom));

    // Also test redaction at retrieval time for a dynamic extra_secret added later.
    let runtime_secret = ["late-rotated-", "token-7777"].concat();
    store.add_node(
        "s.jsonl",
        make_input(
            "d-late",
            "runtime secret test",
            &format!("val {runtime_secret}"),
            200,
        ),
        &[],
    )?;
    let (graph, index) = store.load_indexed()?;
    let stale = BTreeSet::new();
    let hits = search(
        &graph,
        &index,
        &SearchQuery {
            query: "runtime secret".to_owned(),
            ..SearchQuery::default()
        },
        &stale,
    );
    let formatted =
        format_search_results(&graph, &hits, 500, std::slice::from_ref(&runtime_secret));
    assert!(!formatted.text.contains(&runtime_secret));
    assert!(formatted.text.contains(REDACTED));
    assert!(formatted.included_ids.contains(&"d-late".to_owned()));

    let shown = show_node(
        &graph,
        "d-late",
        false,
        &stale,
        std::slice::from_ref(&runtime_secret),
    )?;
    assert!(!shown.contains(&runtime_secret));
    assert!(shown.contains(REDACTED));
    Ok(())
}

#[test]
fn redacts_additional_token_families_and_roundtrips_kind_strings() -> TestResult {
    let generic_sk = ["sk-", "0123456789abcdef0123456789"].concat();
    let gh_pat = ["github_pat_", "11AABBCCDD0123456789_XYZ"].concat();
    let gho = ["gho_", "0123456789abcdef0123456789"].concat();
    let asia = ["ASIA", "IOSFODNN7EXAMPLE"].concat();
    let xoxp = ["xoxp-", "9876543210-fedcba654321"].concat();
    let basic = ["Basic ", "dXNlcjpwYXNzd29yZA=="].concat();
    let env_sec = ["APP_SECRET=", "\"top-secret-val\""].concat();
    let env_tok = ["AUTH_TOKEN=", "tok_val_12345"].concat();
    let env_pwd = ["DB_PASSWORD=", "hunter2-pass"].concat();

    let joined =
        format!("{generic_sk} {gh_pat} {gho} {asia} {xoxp} {basic} {env_sec} {env_tok} {env_pwd}");
    let redacted = redact_secrets(&joined, &[]);
    for leak in [
        &generic_sk,
        &gh_pat,
        &gho,
        &asia,
        &xoxp,
        "dXNlcjpwYXNzd29yZA==",
        "top-secret-val",
        "tok_val_12345",
        "hunter2-pass",
    ] {
        assert!(!redacted.contains(leak), "leaked {leak} in {redacted}");
    }

    for kind in NodeKind::ALL {
        let parsed: NodeKind = kind.to_string().parse()?;
        assert_eq!(parsed, kind);
    }
    for kind in [
        EdgeKind::DependsOn,
        EdgeKind::RelatesTo,
        EdgeKind::PartOf,
        EdgeKind::Contradicts,
        EdgeKind::Supersedes,
        EdgeKind::AnchoredTo,
        EdgeKind::ProducedIn,
    ] {
        let parsed: EdgeKind = kind.to_string().parse()?;
        assert_eq!(parsed, kind);
    }
    Ok(())
}

#[test]
fn redacts_pem_multiline_env_spacing_smuggling_and_anchor_hashes() -> TestResult {
    let env_key_suffix = ["OPENAI_KEY=", "custom-openai-key-999"].concat();
    let env_spaced = ["API_KEY = ", "\"spaced-secret-888\""].concat();
    let pem_decoy = [
        "-----BEGIN FAKE\n-----BEGIN ",
        "PRIVATE KEY-----\nMIIEvQIBADANBgkqhki\n-----END ",
        "PRIVATE KEY-----",
    ]
    .concat();
    let smuggled = ["sk-ant-\u{200b}", "api03-\x1b[31mSmuggledSecret123456"].concat();

    let combined = format!("{env_key_suffix} {env_spaced}\n{pem_decoy}\n{smuggled}");
    let redacted = redact_secrets(&combined, &[]);
    for leak in [
        "custom-openai-key-999",
        "spaced-secret-888",
        "MIIEvQIBADANBgkqhki",
        "SmuggledSecret123456",
    ] {
        assert!(!redacted.contains(leak), "leaked {leak} in {redacted}");
    }

    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    let leaked_sha = ["sk-ant-", "api03-CommitShaSecret123456"].concat();
    let leaked_hash = ["ghp_", "EdgeHashSecret0123456789ABCDEF"].concat();
    let persisted = store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: Some("c-sec".to_owned()),
            kind: NodeKind::Commit,
            title: "commit-with-secret".to_owned(),
            body: String::new(),
            tags: Vec::new(),
            path: None,
            commit_sha: Some(leaked_sha),
            anchors: vec![AnchorInput {
                path: "src/main.rs".to_owned(),
                content_hash: Some(leaked_hash.clone()),
            }],
            edges: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;
    assert_eq!(persisted.commit_sha.as_deref(), Some(REDACTED));
    let graph = store.load()?;
    assert!(
        graph
            .edges()
            .iter()
            .all(|e| e.content_hash.as_deref() != Some(leaked_hash.as_str()))
    );

    let late_hash = ["late-hash-", "secret-5555"].concat();
    store.link_file_anchor(
        "s.jsonl",
        "c-sec",
        AnchorInput {
            path: "src/other.rs".to_owned(),
            content_hash: Some(late_hash.clone()),
        },
        200,
        &[],
    )?;
    let graph2 = store.load()?;
    let shown = show_node(
        &graph2,
        "c-sec",
        false,
        &BTreeSet::new(),
        std::slice::from_ref(&late_hash),
    )?;
    assert!(!shown.contains(&late_hash));
    assert!(shown.contains(REDACTED));

    // Verify link_nodes redacts custom extra_secrets in edge.content_hash on persistence.
    let link_secret = ["custom-link-", "secret-4242"].concat();
    let linked = store.link_nodes(
        "s.jsonl",
        "c-sec",
        EdgeInput {
            kind: EdgeKind::RelatesTo,
            to: "c-sec".to_owned(),
            content_hash: Some(format!("prefix-{link_secret}")),
        },
        210,
        std::slice::from_ref(&link_secret),
    )?;
    assert_eq!(linked.content_hash.as_deref(), Some("prefix-[REDACTED]"));
    Ok(())
}
