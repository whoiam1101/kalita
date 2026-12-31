/*!
 * Regression tests for shared-vs-exclusive `flock` concurrency (`load`/`load_indexed`
 * vs `compact`), lexical anchor path validation on write and fold, canonical
 * `File`/`Commit` IDs, non-clobbering implicit anchor upserts, and `link_file_anchor`.
 */
use kalita_memory::{
    AddNodeInput, AnchorInput, EdgeKind, EpisodeInput, MemoryError, MemoryStore, NodeKind,
    commit_node_id, file_node_id, generate_node_id, validate_anchor_path,
};
use rustix::{
    fd::AsFd,
    fs::{FlockOperation, flock},
};
use std::{
    error::Error,
    fs::{self, OpenOptions},
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn make_decision(id: &str, title: &str, now_ms: u64) -> AddNodeInput {
    AddNodeInput {
        id: Some(id.to_owned()),
        kind: NodeKind::Decision,
        title: title.to_owned(),
        body: "body".to_owned(),
        tags: Vec::new(),
        path: None,
        commit_sha: None,
        anchors: Vec::new(),
        edges: Vec::new(),
        now_ms,
    }
}

#[test]
fn concurrent_reads_and_compaction_never_observe_empty_or_regressed_graph() -> TestResult {
    let tmp = tempdir()?;
    let store = Arc::new(MemoryStore::new(tmp.path()));

    // Seed baseline nodes across multiple shards.
    for i in 0..8 {
        store.add_node(
            &format!("seed_{i:02}.jsonl"),
            make_decision(&format!("base-{i}"), &format!("baseline-{i}"), 100 + i),
            &[],
        )?;
    }

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..3 {
        let store_r = Arc::clone(&store);
        let done_r = Arc::clone(&done);
        readers.push(thread::spawn(move || -> Result<(), String> {
            let mut max_seen = 8usize;
            while !done_r.load(Ordering::Relaxed) {
                let g1 = store_r.load().map_err(|e| format!("load failed: {e}"))?;
                if g1.nodes().len() < max_seen {
                    return Err(format!(
                        "load regressed: saw {} nodes < {max_seen}",
                        g1.nodes().len()
                    ));
                }
                max_seen = g1.nodes().len();

                let (g2, idx) = store_r
                    .load_indexed()
                    .map_err(|e| format!("load_indexed failed: {e}"))?;
                if g2.nodes().len() < max_seen || idx.doc_count != g2.nodes().len() {
                    return Err(format!(
                        "load_indexed regressed: graph={} idx={} min={max_seen}",
                        g2.nodes().len(),
                        idx.doc_count
                    ));
                }
                max_seen = g2.nodes().len();
            }
            Ok(())
        }));
    }

    for round in 0..12u64 {
        store.add_node(
            &format!("round_{round:02}.jsonl"),
            make_decision(
                &format!("extra-{round}"),
                &format!("extra-{round}"),
                500 + round,
            ),
            &[],
        )?;
        store.compact()?;
    }
    done.store(true, Ordering::Relaxed);

    for handle in readers {
        let res = handle
            .join()
            .map_err(|_| "reader thread panicked".to_owned())?;
        res.map_err(|e| -> Box<dyn Error> { e.into() })?;
    }

    let final_graph = store.load()?;
    assert_eq!(final_graph.nodes().len(), 20);
    Ok(())
}

#[test]
fn lexical_anchor_path_validation_rejects_unsafe_paths_on_write_and_fold() -> TestResult {
    let invalid_paths = [
        "",
        "/etc/passwd",
        " /etc/passwd",
        " .kalita/config.toml",
        " ../etc/passwd",
        " .",
        "src/lib.rs ",
        "src\\windows.rs",
        "src/\x00nul.rs",
        "src/\nnewline.rs",
        "src//double.rs",
        "src/trailing/",
        ".",
        "..",
        "./src/dot.rs",
        "src/./dot.rs",
        "../escape.rs",
        "src/../escape.rs",
        ".kalita",
        ".kalita/memory/events/a.jsonl",
        ".KALITA/config.toml",
        ".Kalita/memory/events/a.jsonl",
    ];
    for bad in invalid_paths {
        assert!(
            matches!(validate_anchor_path(bad), Err(MemoryError::InvalidInput(_))),
            "expected validate_anchor_path to reject '{bad:?}'"
        );
    }
    assert!(validate_anchor_path("crates/kalita-host/src/runner.rs").is_ok());

    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    store.add_node("s.jsonl", make_decision("d1", "ok", 100), &[])?;

    // Rejected via add_node and link_file_anchor (including whitespace-padded and File with path: None).
    for bad in [
        ".kalita/config.toml",
        ".KALITA/config.toml",
        "../outside.rs",
        " .kalita/config.toml",
        " ../etc/passwd",
    ] {
        assert!(matches!(
            store.link_file_anchor(
                "s.jsonl",
                "d1",
                AnchorInput {
                    path: bad.to_owned(),
                    content_hash: None,
                },
                110,
                &[],
            ),
            Err(MemoryError::InvalidInput(_))
        ));
        let mut with_bad_anchor = make_decision("d-bad", "bad", 112);
        with_bad_anchor.anchors.push(AnchorInput {
            path: bad.to_owned(),
            content_hash: None,
        });
        assert!(matches!(
            store.add_node("s.jsonl", with_bad_anchor, &[]),
            Err(MemoryError::InvalidInput(_))
        ));
        assert!(matches!(
            store.add_node(
                "s.jsonl",
                AddNodeInput {
                    id: Some("f-none-path".to_owned()),
                    kind: NodeKind::File,
                    title: bad.to_owned(),
                    body: String::new(),
                    tags: Vec::new(),
                    path: None,
                    commit_sha: None,
                    anchors: Vec::new(),
                    edges: Vec::new(),
                    now_ms: 115,
                },
                &[],
            ),
            Err(MemoryError::InvalidInput(_))
        ));
    }

    // Also rejected on fold for whitespace-padded paths and File nodes with path: None.
    for raw_line in [
        "{\"schema\":1,\"op\":\"upsert_node\",\"node\":{\"id\":\"f-bad\",\"kind\":\"file\",\"title\":\".kalita/secret\",\"path\":\".kalita/secret\"}}\n",
        "{\"schema\":1,\"op\":\"upsert_node\",\"node\":{\"id\":\"f-ws\",\"kind\":\"file\",\"title\":\"src/a.rs\",\"path\":\" .kalita/config.toml\"}}\n",
        "{\"schema\":1,\"op\":\"upsert_node\",\"node\":{\"id\":\"f-title\",\"kind\":\"file\",\"title\":\"../etc/passwd\"}}\n",
    ] {
        let bad_tmp = tempdir()?;
        let bad_store = MemoryStore::new(bad_tmp.path());
        bad_store.add_node("ok.jsonl", make_decision("d0", "ok", 10), &[])?;
        fs::write(bad_store.events_dir().join("untrusted.jsonl"), raw_line)?;
        assert!(matches!(
            bad_store.load(),
            Err(MemoryError::CorruptShard { line: 1, .. })
        ));
    }
    Ok(())
}

#[test]
fn canonical_file_commit_ids_and_non_clobbering_anchors() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());

    // Canonical File and Commit IDs when id is None.
    let file_node = store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: None,
            kind: NodeKind::File,
            title: "src/lib.rs".to_owned(),
            body: "curated file notes".to_owned(),
            tags: vec!["core".to_owned()],
            path: Some("src/lib.rs".to_owned()),
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 100,
        },
        &[],
    )?;
    assert_eq!(file_node.id, file_node_id("src/lib.rs"));

    let commit_node = store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: None,
            kind: NodeKind::Commit,
            title: "initial commit".to_owned(),
            body: "curated commit body".to_owned(),
            tags: vec!["release".to_owned()],
            path: None,
            commit_sha: Some("abcdef1234567890".to_owned()),
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 110,
        },
        &[],
    )?;
    assert_eq!(commit_node.id, commit_node_id("abcdef1234567890"));

    // Anchoring a node and an episode to the same file & commit must NOT clobber metadata.
    let mut anchored = make_decision("d-anchor", "use-canonical-ids", 200);
    anchored.anchors.push(AnchorInput {
        path: "src/lib.rs".to_owned(),
        content_hash: Some("h1".to_owned()),
    });
    store.add_node("s.jsonl", anchored, &[])?;
    store.record_episode(
        "s.jsonl",
        EpisodeInput {
            id: Some("ep-1".to_owned()),
            title: "ep".to_owned(),
            body: "done".to_owned(),
            tags: Vec::new(),
            files: vec![AnchorInput {
                path: "src/lib.rs".to_owned(),
                content_hash: Some("h1".to_owned()),
            }],
            commits: vec!["abcdef1234567890".to_owned()],
            produced_node_ids: vec!["d-anchor".to_owned()],
            now_ms: 300,
        },
        &[],
    )?;

    let graph = store.load()?;
    let kept_file = graph.node(&file_node.id).ok_or("missing file node")?;
    assert_eq!(kept_file.body, "curated file notes");
    assert_eq!(kept_file.tags, vec!["core".to_owned()]);
    assert_eq!(kept_file.created_at_ms, 100);

    let kept_commit = graph.node(&commit_node.id).ok_or("missing commit node")?;
    assert_eq!(kept_commit.body, "curated commit body");
    assert_eq!(kept_commit.tags, vec!["release".to_owned()]);
    assert_eq!(kept_commit.created_at_ms, 110);

    // Canonical ID is derived AFTER redacting commit_sha so ID matches redacted value.
    let secret_sha = ["sk-ant-", "api03-RedactedCommitId12345"].concat();
    let redacted_commit = store.add_node(
        "s.jsonl",
        AddNodeInput {
            id: None,
            kind: NodeKind::Commit,
            title: "redacted-commit".to_owned(),
            body: String::new(),
            tags: Vec::new(),
            path: None,
            commit_sha: Some(secret_sha),
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 350,
        },
        &[],
    )?;
    assert_eq!(redacted_commit.id, commit_node_id("[REDACTED]"));
    Ok(())
}

#[test]
fn episode_id_is_derived_after_redaction() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    let ep_secret = "ep-extra-secret-999".to_owned();
    let redacted_ep = store.record_episode(
        "s.jsonl",
        EpisodeInput {
            id: None,
            title: format!("turn {ep_secret}"),
            body: format!("body {ep_secret}"),
            tags: Vec::new(),
            files: Vec::new(),
            commits: Vec::new(),
            produced_node_ids: Vec::new(),
            now_ms: 400,
        },
        &[ep_secret],
    )?;
    assert_eq!(
        redacted_ep.id,
        generate_node_id(NodeKind::Episode, "turn [REDACTED]", "body [REDACTED]", 400)
    );
    Ok(())
}

#[test]
fn link_file_anchor_creates_missing_file_and_rejects_missing_source() -> TestResult {
    let tmp = tempdir()?;
    let store = MemoryStore::new(tmp.path());
    store.add_node("s.jsonl", make_decision("d1", "anchor-src", 100), &[])?;

    assert!(matches!(
        store.link_file_anchor(
            "s.jsonl",
            "missing-node",
            AnchorInput {
                path: "src/new.rs".to_owned(),
                content_hash: Some("h-new".to_owned()),
            },
            110,
            &[],
        ),
        Err(MemoryError::NotFound(_))
    ));

    let edge = store.link_file_anchor(
        "s.jsonl",
        "d1",
        AnchorInput {
            path: "src/new.rs".to_owned(),
            content_hash: Some("h-new".to_owned()),
        },
        120,
        &[],
    )?;
    assert_eq!(edge.kind, EdgeKind::AnchoredTo);
    assert_eq!(edge.to, file_node_id("src/new.rs"));
    let graph = store.load()?;
    assert!(graph.node(&file_node_id("src/new.rs")).is_some());
    Ok(())
}

#[test]
fn unlocked_reader_without_lock_file_survives_concurrent_compaction() -> TestResult {
    for round in 0..8 {
        let tmp = tempdir()?;
        let store = Arc::new(MemoryStore::new(tmp.path()));
        let events_dir = store.events_dir();
        fs::create_dir_all(&events_dir)?;
        // Seed tracked shards directly with NO `memory.lock` (freshly cloned repo).
        for i in 0..6 {
            let line = format!(
                "{{\"schema\":1,\"op\":\"upsert_node\",\"node\":{{\"id\":\"seed-{i}\",\"kind\":\"decision\",\"title\":\"seed-{i}\",\"body\":\"r{round}\"}}}}\n"
            );
            fs::write(events_dir.join(format!("shard_{i:02}.jsonl")), line)?;
        }
        assert!(!store.memory_dir().join("memory.lock").exists());

        let barrier = Arc::new(Barrier::new(3));
        let mut readers = Vec::new();
        for use_indexed in [false, true] {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            readers.push(thread::spawn(move || -> Result<(), String> {
                b.wait();
                for _ in 0..10 {
                    let count = if use_indexed {
                        let (g, idx) = s.load_indexed().map_err(|e| e.to_string())?;
                        if idx.doc_count != g.nodes().len() {
                            return Err(format!(
                                "idx mismatch: {} != {}",
                                idx.doc_count,
                                g.nodes().len()
                            ));
                        }
                        g.nodes().len()
                    } else {
                        s.load().map_err(|e| e.to_string())?.nodes().len()
                    };
                    if count != 6 {
                        return Err(format!("observed regressed count {count} != 6"));
                    }
                }
                Ok(())
            }));
        }

        barrier.wait();
        let stats = store.compact()?;
        assert_eq!(stats.nodes, 6);

        for handle in readers {
            handle
                .join()
                .map_err(|_| "reader panicked")?
                .map_err(|e| -> Box<dyn Error> { e.into() })?;
        }
    }
    Ok(())
}

#[test]
fn writer_re_verifies_lock_inode_when_memory_lock_is_unlinked_and_replaced() -> TestResult {
    let tmp = tempdir()?;
    let store = Arc::new(MemoryStore::new(tmp.path()));
    store.add_node("s.jsonl", make_decision("d0", "init", 100), &[])?;

    let lock_path = store.memory_dir().join("memory.lock");
    let old_lock = OpenOptions::new().read(true).write(true).open(&lock_path)?;
    flock(old_lock.as_fd(), FlockOperation::LockExclusive)?;

    let writer_done = Arc::new(AtomicBool::new(false));
    let s_w = Arc::clone(&store);
    let done_w = Arc::clone(&writer_done);
    let writer = thread::spawn(move || -> Result<(), String> {
        s_w.add_node("s.jsonl", make_decision("d1", "after-replace", 200), &[])
            .map_err(|e| e.to_string())?;
        done_w.store(true, Ordering::Release);
        Ok(())
    });

    // Give the writer time to open the old `memory.lock` and block in `flock`.
    thread::sleep(Duration::from_millis(40));
    assert!(!writer_done.load(Ordering::Acquire));

    // Unlink old `memory.lock`, create a new inode, lock the NEW inode, then drop the old lock.
    fs::remove_file(&lock_path)?;
    let new_lock = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    flock(new_lock.as_fd(), FlockOperation::LockExclusive)?;
    flock(old_lock.as_fd(), FlockOperation::Unlock)?;
    drop(old_lock);

    // Writer must detect the inode mismatch and block on the new live `memory.lock`.
    thread::sleep(Duration::from_millis(60));
    assert!(
        !writer_done.load(Ordering::Acquire),
        "writer bypassed replaced live memory.lock"
    );

    flock(new_lock.as_fd(), FlockOperation::Unlock)?;
    drop(new_lock);
    writer
        .join()
        .map_err(|_| "writer panicked")?
        .map_err(|e| -> Box<dyn Error> { e.into() })?;
    assert!(writer_done.load(Ordering::Acquire));
    assert!(store.load()?.node("d1").is_some());
    Ok(())
}
