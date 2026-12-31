/*!
 * Security and cap enforcement tests: `0700`/`0600` permissions, symlink
 * refusal across `.kalita/memory`, event shards, `snapshot.jsonl`, and
 * `.kalita/cache/memory.idx`, shard filename validation, and node/edge caps.
 */
use kalita_memory::{
    AddNodeInput, AnchorInput, EdgeInput, EdgeKind, MAX_ANCHOR_PATH_LEN, MAX_EDGES_PER_OP,
    MAX_EPISODIC_NODE_BYTES, MAX_EVENT_LINE_BYTES, MAX_SEMANTIC_NODE_BYTES, MAX_TAG_LEN, MAX_TAGS,
    MAX_TITLE_LEN, MemoryError, MemoryStore, NodeKind, validate_shard_name,
};
use std::{
    error::Error,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn mode_bits(path: &Path) -> Result<u32, Box<dyn Error>> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o777)
}

fn simple_node(id: &str, kind: NodeKind, body: String) -> AddNodeInput {
    AddNodeInput {
        id: Some(id.to_owned()),
        kind,
        title: "title".to_owned(),
        body,
        tags: Vec::new(),
        path: None,
        commit_sha: None,
        anchors: Vec::new(),
        edges: Vec::new(),
        now_ms: 100,
    }
}

#[test]
fn directories_are_0700_and_files_are_0600() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    store.add_node(
        "s1.jsonl",
        simple_node("d1", NodeKind::Decision, "body".to_owned()),
        &[],
    )?;
    let _ = store.load_indexed()?;

    assert_eq!(mode_bits(&tmp.path().join(".kalita"))?, 0o700);
    assert_eq!(mode_bits(&store.memory_dir())?, 0o700);
    assert_eq!(mode_bits(&store.events_dir())?, 0o700);
    assert_eq!(mode_bits(&tmp.path().join(".kalita/cache"))?, 0o700);

    assert_eq!(mode_bits(&store.events_dir().join("s1.jsonl"))?, 0o600);
    assert_eq!(mode_bits(&store.memory_dir().join("memory.lock"))?, 0o600);
    assert_eq!(mode_bits(&store.index_path())?, 0o600);

    store.compact()?;
    assert_eq!(mode_bits(&store.snapshot_path())?, 0o600);
    assert_eq!(mode_bits(&store.index_path())?, 0o600);
    Ok(())
}

#[test]
fn refuses_symlink_at_memory_dir_shard_and_cache_index() -> TestResult {
    // 1. `.kalita/memory` symlink.
    let tmp1 = tempdir()?;
    let decoy_dir = tempdir()?;
    fs::create_dir_all(tmp1.path().join(".kalita"))?;
    symlink(decoy_dir.path(), tmp1.path().join(".kalita/memory"))?;
    let store1 = MemoryStore::new(tmp1.path());
    assert!(matches!(
        store1.load(),
        Err(MemoryError::SecurityViolation(_))
    ));
    assert!(matches!(
        store1.add_node(
            "s.jsonl",
            simple_node("d1", NodeKind::Decision, "x".to_owned()),
            &[],
        ),
        Err(MemoryError::SecurityViolation(_))
    ));

    // 2. Event shard symlink.
    let tmp2 = tempdir()?;
    let decoy_file = tmp2.path().join("outside.jsonl");
    fs::write(&decoy_file, "")?;
    let store2 = MemoryStore::new(tmp2.path());
    store2.add_node(
        "real.jsonl",
        simple_node("d1", NodeKind::Decision, "x".to_owned()),
        &[],
    )?;
    symlink(&decoy_file, store2.events_dir().join("evil.jsonl"))?;
    assert!(matches!(
        store2.load(),
        Err(MemoryError::SecurityViolation(_))
    ));

    // 3. `.kalita/cache/memory.idx` symlink.
    let tmp3 = tempdir()?;
    let decoy_idx = tmp3.path().join("outside.idx");
    fs::write(&decoy_idx, "{}")?;
    let store3 = MemoryStore::new(tmp3.path());
    store3.add_node(
        "s.jsonl",
        simple_node("d1", NodeKind::Decision, "x".to_owned()),
        &[],
    )?;
    fs::create_dir_all(tmp3.path().join(".kalita/cache"))?;
    symlink(&decoy_idx, store3.index_path())?;
    assert!(matches!(
        store3.load_indexed(),
        Err(MemoryError::SecurityViolation(_))
    ));

    // 4. `.kalita/memory/snapshot.jsonl` symlink.
    let tmp4 = tempdir()?;
    let decoy_snap = tmp4.path().join("outside_snap.jsonl");
    fs::write(&decoy_snap, "")?;
    let store4 = MemoryStore::new(tmp4.path());
    store4.add_node(
        "s.jsonl",
        simple_node("d1", NodeKind::Decision, "x".to_owned()),
        &[],
    )?;
    symlink(&decoy_snap, store4.snapshot_path())?;
    assert!(matches!(
        store4.load(),
        Err(MemoryError::SecurityViolation(_))
    ));
    assert!(matches!(
        store4.compact(),
        Err(MemoryError::SecurityViolation(_))
    ));
    Ok(())
}

#[test]
fn semantic_2kib_and_episodic_4kib_size_caps_are_enforced() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    // Semantic node exceeding 2 KiB is rejected with NodeTooLarge.
    let oversized_semantic = "a".repeat(MAX_SEMANTIC_NODE_BYTES);
    let err = store.add_node(
        "s.jsonl",
        simple_node("big-sem", NodeKind::Decision, oversized_semantic),
        &[],
    );
    match err {
        Err(MemoryError::NodeTooLarge {
            id,
            size,
            max_bytes,
        }) => {
            assert_eq!(id, "big-sem");
            assert!(size > MAX_SEMANTIC_NODE_BYTES);
            assert_eq!(max_bytes, MAX_SEMANTIC_NODE_BYTES);
        }
        other => return Err(format!("expected NodeTooLarge, got {other:?}").into()),
    }

    // Semantic node cleanly under 2 KiB succeeds.
    store.add_node(
        "s.jsonl",
        simple_node("ok-sem", NodeKind::Invariant, "b".repeat(1500)),
        &[],
    )?;

    // Episodic node at 3000 bytes succeeds, while > 4 KiB is rejected.
    store.add_node(
        "s.jsonl",
        simple_node("ok-ep", NodeKind::Episode, "c".repeat(3000)),
        &[],
    )?;
    let err_ep = store.add_node(
        "s.jsonl",
        simple_node(
            "big-ep",
            NodeKind::Episode,
            "d".repeat(MAX_EPISODIC_NODE_BYTES),
        ),
        &[],
    );
    assert!(matches!(
        err_ep,
        Err(MemoryError::NodeTooLarge {
            max_bytes: MAX_EPISODIC_NODE_BYTES,
            ..
        })
    ));
    Ok(())
}

#[test]
fn validates_tags_title_anchor_path_edges_and_shard_names() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    // Too many tags.
    let mut bad_tags = simple_node("t1", NodeKind::Concept, "body".to_owned());
    bad_tags.tags = (0..=MAX_TAGS).map(|i| format!("tag{i}")).collect();
    assert!(matches!(
        store.add_node("s.jsonl", bad_tags, &[]),
        Err(MemoryError::InvalidInput(_))
    ));

    // Tag too long.
    let mut long_tag = simple_node("t2", NodeKind::Concept, "body".to_owned());
    long_tag.tags = vec!["x".repeat(MAX_TAG_LEN + 1)];
    assert!(matches!(
        store.add_node("s.jsonl", long_tag, &[]),
        Err(MemoryError::InvalidInput(_))
    ));

    // Title too long.
    let mut long_title = simple_node("t3", NodeKind::Preference, "body".to_owned());
    long_title.title = "y".repeat(MAX_TITLE_LEN + 1);
    assert!(matches!(
        store.add_node("s.jsonl", long_title, &[]),
        Err(MemoryError::InvalidInput(_))
    ));

    // Anchor path too long.
    let mut long_anchor = simple_node("t4", NodeKind::Pitfall, "body".to_owned());
    long_anchor.anchors = vec![AnchorInput {
        path: "p".repeat(MAX_ANCHOR_PATH_LEN + 1),
        content_hash: None,
    }];
    assert!(matches!(
        store.add_node("s.jsonl", long_anchor, &[]),
        Err(MemoryError::InvalidInput(_))
    ));

    // Too many edges in one op.
    let mut too_many_edges = simple_node("t5", NodeKind::Decision, "body".to_owned());
    too_many_edges.edges = (0..=MAX_EDGES_PER_OP)
        .map(|i| EdgeInput {
            kind: EdgeKind::RelatesTo,
            to: format!("n{i}"),
            content_hash: None,
        })
        .collect();
    assert!(matches!(
        store.add_node("s.jsonl", too_many_edges, &[]),
        Err(MemoryError::InvalidInput(_))
    ));

    // Shard name validation.
    assert!(validate_shard_name("2026-12-31_01JXYZ.jsonl").is_ok());
    for bad in [
        "",
        ".",
        "..",
        ".hidden.jsonl",
        ".jsonl",
        "no_ext.txt",
        "sub/dir.jsonl",
        "space name.jsonl",
        "bad$char.jsonl",
    ] {
        assert!(
            matches!(
                validate_shard_name(bad),
                Err(MemoryError::SecurityViolation(_))
            ),
            "expected rejection for shard '{bad}'"
        );
    }
    Ok(())
}

#[test]
fn oversized_event_line_is_rejected_without_oom() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    store.add_node(
        "oversized.jsonl",
        simple_node("d1", NodeKind::Decision, "ok".to_owned()),
        &[],
    )?;

    let shard_path = store.events_dir().join("oversized.jsonl");
    let mut big_line = vec![b'x'; MAX_EVENT_LINE_BYTES + 16];
    big_line.push(b'\n');
    fs::write(&shard_path, big_line)?;

    let Err(err) = store.load() else {
        return Err("expected CorruptShard for oversized line".into());
    };
    assert!(matches!(err, MemoryError::CorruptShard { line: 1, .. }));
    Ok(())
}

#[test]
fn refuses_symlink_shard_on_write_symlink_cache_dir_and_non_regular_atomic_target() -> TestResult {
    // 1. Symlinked shard refused on write (add_node).
    let tmp1 = tempdir()?;
    let decoy = tmp1.path().join("outside.jsonl");
    fs::write(&decoy, "")?;
    let store1 = MemoryStore::new(tmp1.path());
    store1.add_node(
        "seed.jsonl",
        simple_node("d1", NodeKind::Decision, "x".to_owned()),
        &[],
    )?;
    symlink(&decoy, store1.events_dir().join("link_shard.jsonl"))?;
    assert!(matches!(
        store1.add_node(
            "link_shard.jsonl",
            simple_node("d2", NodeKind::Decision, "y".to_owned()),
            &[],
        ),
        Err(MemoryError::SecurityViolation(_))
    ));

    // 2. Symlinked `.kalita/cache` directory refused on load_indexed and compact.
    let tmp2 = tempdir()?;
    let decoy_cache = tempdir()?;
    let store2 = MemoryStore::new(tmp2.path());
    store2.add_node(
        "s.jsonl",
        simple_node("d1", NodeKind::Decision, "x".to_owned()),
        &[],
    )?;
    symlink(decoy_cache.path(), tmp2.path().join(".kalita/cache"))?;
    assert!(matches!(
        store2.load_indexed(),
        Err(MemoryError::SecurityViolation(_))
    ));
    assert!(matches!(
        store2.compact(),
        Err(MemoryError::SecurityViolation(_))
    ));

    // 3. Non-regular directory standing at `snapshot.jsonl` refused on compact.
    let tmp3 = tempdir()?;
    let store3 = MemoryStore::new(tmp3.path());
    store3.add_node(
        "s.jsonl",
        simple_node("d1", NodeKind::Decision, "x".to_owned()),
        &[],
    )?;
    fs::create_dir(store3.snapshot_path())?;
    assert!(matches!(
        store3.compact(),
        Err(MemoryError::SecurityViolation(_))
    ));
    Ok(())
}
