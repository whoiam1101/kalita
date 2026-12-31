/*!
 * Integration tests for sharded JSONL fold determinism, `kill -9` torn trailing
 * line recovery, corrupt middle-line error reporting, future schema rejection,
 * and atomic compaction (`snapshot.jsonl`) with subsequent shard appends.
 */
use kalita_memory::{
    AddNodeInput, AnchorInput, EdgeInput, EdgeKind, EpisodeInput, MEMORY_SCHEMA_VERSION,
    MemoryError, MemoryStore, NodeKind,
};
use std::{
    error::Error,
    fs::{self, OpenOptions},
    io::Write,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn decision_input(id: &str, title: &str, body: &str, now_ms: u64) -> AddNodeInput {
    AddNodeInput {
        id: Some(id.to_owned()),
        kind: NodeKind::Decision,
        title: title.to_owned(),
        body: body.to_owned(),
        tags: vec!["arch".to_owned()],
        path: None,
        commit_sha: None,
        anchors: Vec::new(),
        edges: Vec::new(),
        now_ms,
    }
}

#[test]
fn sharded_fold_is_deterministic_and_deduplicates_edges() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    store.add_node(
        "002_second.jsonl",
        decision_input("d1", "initial-v2", "newer shard overwrites d1", 200),
        &[],
    )?;
    store.add_node(
        "001_first.jsonl",
        decision_input("d1", "initial-v1", "older shard", 100),
        &[],
    )?;
    store.add_node(
        "001_first.jsonl",
        decision_input("d2", "second-node", "body", 150),
        &[],
    )?;
    store.link_nodes(
        "001_first.jsonl",
        "d1",
        EdgeInput {
            kind: EdgeKind::RelatesTo,
            to: "d2".to_owned(),
            content_hash: None,
        },
        160,
        &[],
    )?;
    store.link_nodes(
        "002_second.jsonl",
        "d1",
        EdgeInput {
            kind: EdgeKind::RelatesTo,
            to: "d2".to_owned(),
            content_hash: Some("hash-v2".to_owned()),
        },
        210,
        &[],
    )?;

    let graph1 = store.load()?;
    let graph2 = store.load()?;
    assert_eq!(graph1, graph2);

    let d1 = graph1.node("d1").ok_or("missing d1")?;
    // Lexicographical shard order: 001_first.jsonl then 002_second.jsonl.
    assert_eq!(d1.title, "initial-v2");
    assert_eq!(graph1.edges().len(), 1);
    assert_eq!(graph1.edges()[0].content_hash.as_deref(), Some("hash-v2"));
    Ok(())
}

#[test]
fn kill9_truncated_trailing_line_is_dropped_and_repaired_on_append() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    store.add_node(
        "session_a.jsonl",
        decision_input("d1", "first-decision", "persisted cleanly", 100),
        &[],
    )?;

    // Simulate a `kill -9` torn trailing JSON line with no terminating '\n'.
    let shard_path = store.events_dir().join("session_a.jsonl");
    let mut file = OpenOptions::new().append(true).open(&shard_path)?;
    file.write_all(br#"{"schema":1,"op":"upsert_node","node":{"id":"torn""#)?;
    file.sync_all()?;
    drop(file);

    // Loading drops only the incomplete trailing line.
    let graph = store.load()?;
    assert!(graph.node("d1").is_some());
    assert!(graph.node("torn").is_none());

    // Subsequent append truncates the torn tail first, then appends cleanly.
    store.add_node(
        "session_a.jsonl",
        decision_input("d2", "after-crash", "recovered cleanly", 200),
        &[],
    )?;

    let reloaded = store.load()?;
    assert!(reloaded.node("d1").is_some());
    assert!(reloaded.node("d2").is_some());
    assert!(reloaded.node("torn").is_none());
    Ok(())
}

#[test]
fn corrupt_middle_line_reports_file_and_line_number() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    store.add_node(
        "bad.jsonl",
        decision_input("d1", "good-line-1", "ok", 100),
        &[],
    )?;

    let shard_path = store.events_dir().join("bad.jsonl");
    let mut file = OpenOptions::new().append(true).open(&shard_path)?;
    file.write_all(b"not-valid-json-line\n")?;
    file.write_all(b"{\"schema\":1,\"op\":\"add_edge\"}\n")?;
    drop(file);

    let Err(err) = store.load() else {
        return Err("expected CorruptShard error".into());
    };
    match err {
        MemoryError::CorruptShard { file, line, .. } => {
            assert!(file.ends_with("bad.jsonl"), "unexpected file: {file}");
            assert_eq!(line, 2);
        }
        other => return Err(format!("expected CorruptShard, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn future_schema_version_is_rejected_with_typed_error() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    store.add_node(
        "future.jsonl",
        decision_input("d1", "valid-v1", "ok", 100),
        &[],
    )?;

    let shard_path = store.events_dir().join("future.jsonl");
    let mut file = OpenOptions::new().append(true).open(&shard_path)?;
    let future_ver = MEMORY_SCHEMA_VERSION + 1;
    writeln!(
        file,
        "{{\"schema\":{future_ver},\"op\":\"future_op\",\"payload\":true}}"
    )?;
    drop(file);

    let Err(err) = store.load() else {
        return Err("expected UnsupportedSchema error".into());
    };
    match err {
        MemoryError::UnsupportedSchema {
            file,
            line,
            found,
            max,
        } => {
            assert!(file.ends_with("future.jsonl"));
            assert_eq!(line, 2);
            assert_eq!(found, future_ver);
            assert_eq!(max, MEMORY_SCHEMA_VERSION);
        }
        other => return Err(format!("expected UnsupportedSchema, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn compaction_preserves_graph_removes_shards_and_supports_subsequent_appends() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    store.add_node(
        "shard_1.jsonl",
        AddNodeInput {
            id: Some("inv-1".to_owned()),
            kind: NodeKind::Invariant,
            title: "no-orphan-processes".to_owned(),
            body: "kill process group on timeout".to_owned(),
            tags: vec!["runner".to_owned()],
            path: None,
            commit_sha: None,
            anchors: vec![AnchorInput {
                path: "crates/kalita-host/src/runner.rs".to_owned(),
                content_hash: Some("sha-aaa".to_owned()),
            }],
            edges: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;

    store.add_node(
        "shard_2.jsonl",
        AddNodeInput {
            id: Some("pit-1".to_owned()),
            kind: NodeKind::Pitfall,
            title: "sigterm-delay".to_owned(),
            body: "child ignores sigterm".to_owned(),
            tags: vec!["signals".to_owned()],
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: vec![EdgeInput {
                kind: EdgeKind::DependsOn,
                to: "inv-1".to_owned(),
                content_hash: None,
            }],
            now_ms: 200,
        },
        &[],
    )?;

    store.record_episode(
        "shard_3.jsonl",
        EpisodeInput {
            id: Some("ep-1".to_owned()),
            title: "2026-12-31_runner-fix".to_owned(),
            body: "fixed process group cleanup".to_owned(),
            tags: vec!["session".to_owned()],
            files: vec![AnchorInput {
                path: "crates/kalita-host/src/runner.rs".to_owned(),
                content_hash: Some("sha-aaa".to_owned()),
            }],
            commits: vec!["deadbeef12345678".to_owned()],
            produced_node_ids: vec!["pit-1".to_owned()],
            now_ms: 300,
        },
        &[],
    )?;

    let before = store.load()?;
    let stats = store.compact()?;
    assert_eq!(stats.shards_removed, 3);
    assert_eq!(stats.nodes, before.nodes().len());
    assert_eq!(stats.edges, before.edges().len());
    assert!(store.snapshot_path().is_file());
    assert!(store.index_path().is_file());

    // All compacted shards were removed from events/.
    let remaining: Vec<_> = fs::read_dir(store.events_dir())?.collect::<Result<Vec<_>, _>>()?;
    assert!(remaining.is_empty());

    let after_compact = store.load()?;
    assert_eq!(before, after_compact);

    // Subsequent shard appends fold cleanly on top of snapshot.jsonl.
    store.add_node(
        "shard_4.jsonl",
        decision_input("dec-post", "post-compaction", "works seamlessly", 400),
        &[],
    )?;
    let after_append = store.load()?;
    assert_eq!(after_append.nodes().len(), before.nodes().len() + 1);
    assert!(after_append.node("dec-post").is_some());
    assert!(after_append.node("inv-1").is_some());
    assert!(after_append.node("ep-1").is_some());
    Ok(())
}

#[test]
fn rejects_torn_snapshot_tail_and_schema_zero() -> TestResult {
    // 1. Snapshot with an unterminated trailing line is rejected (snapshots are atomic).
    let tmp1 = tempdir()?;
    let store1 = MemoryStore::new(tmp1.path());
    store1.add_node("s.jsonl", decision_input("d1", "ok", "body", 100), &[])?;
    store1.compact()?;
    let mut snap = OpenOptions::new()
        .append(true)
        .open(store1.snapshot_path())?;
    snap.write_all(br#"{"schema":1,"op":"upsert_node""#)?;
    drop(snap);
    assert!(matches!(
        store1.load(),
        Err(MemoryError::CorruptShard { .. })
    ));

    // 2. schema: 0 is rejected as UnsupportedSchema.
    let tmp2 = tempdir()?;
    let store2 = MemoryStore::new(tmp2.path());
    store2.add_node("zero.jsonl", decision_input("d1", "ok", "body", 100), &[])?;
    let mut shard = OpenOptions::new()
        .append(true)
        .open(store2.events_dir().join("zero.jsonl"))?;
    writeln!(shard, "{{\"schema\":0,\"op\":\"add_edge\"}}")?;
    drop(shard);
    assert!(matches!(
        store2.load(),
        Err(MemoryError::UnsupportedSchema {
            line: 2,
            found: 0,
            ..
        })
    ));
    Ok(())
}
