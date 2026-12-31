/*!
 * Unit tests for [`MemoryBrokerHandler`]: semantic-only kind enforcement,
 * rejection of host-managed edge kinds in `add`, centralized error
 * sanitization/redaction, and UTF-8-safe shard naming.
 */
use super::*;
use kalita_memory::{MAX_ANCHOR_PATH_LEN, MAX_EDGES_PER_OP};
use std::{error::Error, fs, path::Path};
use tempfile::TempDir;

#[test]
fn broker_rejects_non_semantic_kinds_and_host_edge_kinds() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let secret = "broker-secret-val-999".to_owned();
    let handler = MemoryBrokerHandler::new(
        dir.path().to_path_buf(),
        "s1.jsonl".to_owned(),
        vec![secret.clone()],
        Arc::new(Mutex::new(Vec::new())),
    );

    assert!(handler.is_write_method("add"));
    assert!(handler.is_write_method("link"));
    assert!(handler.is_write_method("supersede"));
    assert!(handler.is_write_method("unknown_op"));
    assert!(!handler.is_write_method("search"));
    assert!(!handler.is_write_method("show"));
    assert!(!handler.is_write_method("neighbors"));

    for bad_kind in ["episode", "file", "commit"] {
        let err = handler
            .handle(BrokerRequest {
                method: "add".to_owned(),
                params: json!({ "kind": bad_kind, "title": "x" }),
            })
            .err()
            .ok_or("expected non-semantic kind error")?;
        assert_eq!(err.code, "invalid_request");

        let sup_err = handler
            .handle(BrokerRequest {
                method: "supersede".to_owned(),
                params: json!({ "old_id": "dec-1", "kind": bad_kind, "title": "x" }),
            })
            .err()
            .ok_or("expected non-semantic supersede error")?;
        assert_eq!(sup_err.code, "invalid_request");
    }

    for bad_edge in ["anchored_to:file:1234", "produced_in:ep-1234"] {
        let err = handler
            .handle(BrokerRequest {
                method: "add".to_owned(),
                params: json!({ "kind": "decision", "title": "x", "edges": [bad_edge] }),
            })
            .err()
            .ok_or("expected forbidden edge kind error")?;
        assert_eq!(err.code, "invalid_request");
    }

    // Error messages are centrally redacted and sanitized (no raw ESC or secret).
    let leak_err = handler
        .handle(BrokerRequest {
            method: format!("bad-\x1b[31m-{secret}"),
            params: Value::Null,
        })
        .err()
        .ok_or("expected unknown method error")?;
    assert!(!leak_err.message.contains(&secret));
    assert!(!leak_err.message.contains('\x1b'));
    assert!(leak_err.message.contains("[REDACTED]"));
    Ok(())
}

#[test]
fn session_shard_name_is_utf8_safe_and_bounded() {
    let normal = session_shard_name("sess_01");
    assert_eq!(normal, "sess_01.jsonl");

    let long_utf8 = "é".repeat(80); // 160 bytes > 122 bytes
    let sharded = session_shard_name(&long_utf8);
    assert!(
        Path::new(&sharded)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
    );
    assert!(sharded.len() <= 128, "len={}", sharded.len());
}

#[test]
fn broker_prechecks_max_edges_and_anchor_path_limits_before_hashing() -> Result<(), Box<dyn Error>>
{
    let dir = TempDir::new()?;
    let handler = MemoryBrokerHandler::new(
        dir.path().to_path_buf(),
        "s1.jsonl".to_owned(),
        Vec::new(),
        Arc::new(Mutex::new(Vec::new())),
    );

    // > MAX_EDGES_PER_OP nonexistent files must fail with edge-cap error before hashing.
    let too_many_add: Vec<String> = (0..=MAX_EDGES_PER_OP)
        .map(|i| format!("missing_{i}.rs"))
        .collect();
    let add_err = handler
        .handle(BrokerRequest {
            method: "add".to_owned(),
            params: json!({ "kind": "decision", "title": "x", "files": too_many_add }),
        })
        .err()
        .ok_or("expected edge cap error on add")?;
    assert_eq!(add_err.code, "invalid_request");
    assert!(add_err.message.contains("max 32"), "{}", add_err.message);

    // Supersede creates 1 supersedes edge + files, so MAX_EDGES_PER_OP files exceeds cap.
    let too_many_sup: Vec<String> = (0..MAX_EDGES_PER_OP)
        .map(|i| format!("missing_{i}.rs"))
        .collect();
    let sup_err = handler
        .handle(BrokerRequest {
            method: "supersede".to_owned(),
            params: json!({
                "old_id": "dec-1",
                "kind": "decision",
                "title": "v2",
                "files": too_many_sup,
            }),
        })
        .err()
        .ok_or("expected edge cap error on supersede")?;
    assert_eq!(sup_err.code, "invalid_request");
    assert!(sup_err.message.contains("max 32"), "{}", sup_err.message);

    // Anchor path exceeding MAX_ANCHOR_PATH_LEN (512 bytes) fails fast before disk hashing.
    let overlong = format!("a/{}.rs", "b".repeat(MAX_ANCHOR_PATH_LEN));
    let long_err = resolve_anchors(dir.path(), &[overlong], &[])
        .err()
        .ok_or("expected anchor path length error")?;
    assert_eq!(long_err.code, "invalid_request");
    assert!(long_err.message.contains("512"), "{}", long_err.message);

    // Post-redaction path expansion past 512 bytes also fails fast before writes.
    let pad = "a".repeat(250);
    fs::create_dir_all(dir.path().join(&pad))?;
    let leaf = format!("{}s", "b".repeat(249));
    let rel = format!("{pad}/{leaf}");
    fs::write(dir.path().join(&rel), b"ok")?;
    // Expanding "s" -> "[REDACTED]" (+9 bytes) pushes 501 bytes -> 510; use 505 -> 514 bytes.
    let leaf_over = format!("{}s", "c".repeat(253));
    let rel_over = format!("{pad}/{leaf_over}");
    assert_eq!(rel_over.len(), 505);
    fs::write(dir.path().join(&rel_over), b"ok")?;
    let post_err = resolve_anchors(dir.path(), &[rel_over], &["s".to_owned()])
        .err()
        .ok_or("expected post-redaction path cap error")?;
    assert_eq!(post_err.code, "invalid_request");
    assert!(post_err.message.contains("512"), "{}", post_err.message);
    Ok(())
}

#[test]
fn broker_search_redacts_and_sanitizes_included_ids() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let secret = "custom-id-secret-777".to_owned();
    let store = MemoryStore::new(dir.path());
    store.add_node(
        "seed.jsonl",
        AddNodeInput {
            id: Some(format!("dec-{secret}-1")),
            kind: kalita_memory::NodeKind::Decision,
            title: "searchable-marker".to_owned(),
            body: "body".to_owned(),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;

    let handler = MemoryBrokerHandler::new(
        dir.path().to_path_buf(),
        "s1.jsonl".to_owned(),
        vec![secret.clone()],
        Arc::new(Mutex::new(Vec::new())),
    );
    let res = handler
        .handle(BrokerRequest {
            method: "search".to_owned(),
            params: json!({ "query": "searchable-marker" }),
        })
        .map_err(|err| err.message)?;
    let ids = res["included_ids"]
        .as_array()
        .ok_or("missing included_ids")?;
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0].as_str(), Some("dec-[REDACTED]-1"));
    assert!(!res["text"].as_str().unwrap_or_default().contains(&secret));
    Ok(())
}
