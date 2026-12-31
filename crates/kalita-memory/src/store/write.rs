/*!
 * Write-batch builders, atomic shard appends, snapshot serialization, and
 * cache index I/O helpers for `MemoryStore`.
 */
use super::{
    AddNodeInput, AnchorInput, EpisodeInput, INDEX_FILE,
    fs_ops::{fsync_dir, open_regular_rw_0600, truncate_and_sync, write_atomic_0600},
    jsonl::read_jsonl_events,
};
use crate::{
    error::MemoryError,
    index::{MAX_INDEX_BYTES, MemoryIndex},
    model::Graph,
    redact::{redact_node, redact_secrets},
    schema::{
        Edge, EdgeKind, EventLine, MAX_EVENT_LINE_BYTES, MEMORY_SCHEMA_VERSION, MemoryEvent, Node,
        NodeKind, commit_node_id, encode_hex, file_node_id, generate_node_id, validate_anchor_path,
        validate_edge, validate_node,
    },
};
use rustix::fd::{BorrowedFd, OwnedFd};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};

pub(super) fn check_supersedes_cycle(graph: &Graph, edge: &Edge) -> Result<(), MemoryError> {
    if edge.kind == EdgeKind::Supersedes
        && (edge.from == edge.to
            || graph
                .supersedes_chain(&edge.to)
                .into_iter()
                .any(|node| node.id == edge.from))
    {
        return Err(MemoryError::InvalidInput(format!(
            "supersedes edge from '{}' to '{}' would create a cycle",
            edge.from, edge.to
        )));
    }
    Ok(())
}

pub(super) fn build_node_batch(
    graph: &Graph,
    input: AddNodeInput,
    supersedes_old_id: Option<&str>,
    extra_secrets: &[String],
) -> Result<(Node, Vec<Node>, Vec<Edge>), MemoryError> {
    let validated_path = if let Some(raw_path) = input.path {
        validate_anchor_path(&raw_path)?;
        Some(raw_path)
    } else {
        None
    };

    let mut node = Node {
        id: String::new(),
        kind: input.kind,
        title: input.title,
        body: input.body,
        tags: input.tags,
        path: validated_path,
        commit_sha: input.commit_sha,
        created_at_ms: input.now_ms,
        updated_at_ms: input.now_ms,
    };
    redact_node(&mut node, extra_secrets);
    let id = match input.id {
        Some(explicit) => explicit,
        None => derive_canonical_node_id(
            node.kind,
            &node.title,
            &node.body,
            node.path.as_deref(),
            node.commit_sha.as_deref(),
            input.now_ms,
        ),
    };
    node.id.clone_from(&id);
    validate_node(&node)?;

    let mut nodes = vec![node.clone()];
    let mut batch_ids: BTreeSet<String> = BTreeSet::new();
    batch_ids.insert(id.clone());
    let mut edges = Vec::new();

    if let Some(old_id) = supersedes_old_id {
        let sup_edge = Edge {
            from: id.clone(),
            kind: EdgeKind::Supersedes,
            to: old_id.to_owned(),
            content_hash: None,
            created_at_ms: input.now_ms,
        };
        validate_edge(&sup_edge)?;
        check_supersedes_cycle(graph, &sup_edge)?;
        edges.push(sup_edge);
    }

    for anchor in input.anchors {
        let edge = push_file_anchor(
            graph,
            &id,
            anchor,
            input.now_ms,
            extra_secrets,
            &mut batch_ids,
            &mut nodes,
        )?;
        edges.push(edge);
    }

    for edge_in in input.edges {
        if graph.node(&edge_in.to).is_none() && !batch_ids.contains(&edge_in.to) {
            return Err(MemoryError::NotFound(edge_in.to));
        }
        let edge = Edge {
            from: id.clone(),
            kind: edge_in.kind,
            to: edge_in.to,
            content_hash: edge_in
                .content_hash
                .map(|h| redact_secrets(&h, extra_secrets)),
            created_at_ms: input.now_ms,
        };
        validate_edge(&edge)?;
        check_supersedes_cycle(graph, &edge)?;
        edges.push(edge);
    }

    Ok((node, nodes, edges))
}

pub(super) fn build_file_anchor_batch(
    graph: &Graph,
    from_id: &str,
    anchor: AnchorInput,
    now_ms: u64,
    extra_secrets: &[String],
) -> Result<(Vec<Node>, Edge), MemoryError> {
    let mut nodes = Vec::new();
    let mut batch_ids: BTreeSet<String> = BTreeSet::new();
    let edge = push_file_anchor(
        graph,
        from_id,
        anchor,
        now_ms,
        extra_secrets,
        &mut batch_ids,
        &mut nodes,
    )?;
    Ok((nodes, edge))
}

pub(super) fn build_episode_batch(
    graph: &Graph,
    input: EpisodeInput,
    extra_secrets: &[String],
) -> Result<(Node, Vec<Node>, Vec<Edge>), MemoryError> {
    let mut ep_node = Node {
        id: String::new(),
        kind: NodeKind::Episode,
        title: input.title,
        body: input.body,
        tags: input.tags,
        path: None,
        commit_sha: None,
        created_at_ms: input.now_ms,
        updated_at_ms: input.now_ms,
    };
    redact_node(&mut ep_node, extra_secrets);
    let ep_id = input.id.unwrap_or_else(|| {
        generate_node_id(
            NodeKind::Episode,
            &ep_node.title,
            &ep_node.body,
            input.now_ms,
        )
    });
    ep_node.id.clone_from(&ep_id);
    validate_node(&ep_node)?;

    let mut nodes = vec![ep_node.clone()];
    let mut batch_ids: BTreeSet<String> = BTreeSet::new();
    batch_ids.insert(ep_id.clone());
    let mut edges = Vec::new();

    for anchor in input.files {
        let edge = push_file_anchor(
            graph,
            &ep_id,
            anchor,
            input.now_ms,
            extra_secrets,
            &mut batch_ids,
            &mut nodes,
        )?;
        edges.push(edge);
    }

    for sha in input.commits {
        let trimmed = redact_secrets(sha.trim(), extra_secrets);
        let cid = commit_node_id(&trimmed);
        if graph.node(&cid).is_none() && batch_ids.insert(cid.clone()) {
            let mut commit_node = Node {
                id: cid.clone(),
                kind: NodeKind::Commit,
                title: trimmed.clone(),
                body: String::new(),
                tags: Vec::new(),
                path: None,
                commit_sha: Some(trimmed.clone()),
                created_at_ms: input.now_ms,
                updated_at_ms: input.now_ms,
            };
            redact_node(&mut commit_node, extra_secrets);
            validate_node(&commit_node)?;
            nodes.push(commit_node);
        }
        let edge = Edge {
            from: ep_id.clone(),
            kind: EdgeKind::AnchoredTo,
            to: cid,
            content_hash: Some(trimmed),
            created_at_ms: input.now_ms,
        };
        validate_edge(&edge)?;
        edges.push(edge);
    }

    for prod_id in input.produced_node_ids {
        if graph.node(&prod_id).is_none() {
            return Err(MemoryError::NotFound(prod_id));
        }
        let edge = Edge {
            from: prod_id,
            kind: EdgeKind::ProducedIn,
            to: ep_id.clone(),
            content_hash: None,
            created_at_ms: input.now_ms,
        };
        validate_edge(&edge)?;
        edges.push(edge);
    }

    Ok((ep_node, nodes, edges))
}

fn derive_canonical_node_id(
    kind: NodeKind,
    title: &str,
    body: &str,
    path: Option<&str>,
    commit_sha: Option<&str>,
    now_ms: u64,
) -> String {
    match kind {
        NodeKind::File if path.is_some() => file_node_id(path.unwrap_or_default()),
        NodeKind::Commit if commit_sha.is_some() => commit_node_id(commit_sha.unwrap_or_default()),
        _ => generate_node_id(kind, title, body, now_ms),
    }
}

fn push_file_anchor(
    graph: &Graph,
    from_id: &str,
    anchor: AnchorInput,
    now_ms: u64,
    extra_secrets: &[String],
    batch_ids: &mut BTreeSet<String>,
    nodes: &mut Vec<Node>,
) -> Result<Edge, MemoryError> {
    validate_anchor_path(&anchor.path)?;
    let redacted_path = redact_secrets(&anchor.path, extra_secrets);
    validate_anchor_path(&redacted_path)?;
    let fid = file_node_id(&redacted_path);

    if graph.node(&fid).is_none() && batch_ids.insert(fid.clone()) {
        let mut file_node = make_file_node(&fid, &redacted_path, now_ms);
        redact_node(&mut file_node, extra_secrets);
        validate_node(&file_node)?;
        nodes.push(file_node);
    }

    let edge = Edge {
        from: from_id.to_owned(),
        kind: EdgeKind::AnchoredTo,
        to: fid,
        content_hash: anchor
            .content_hash
            .map(|h| redact_secrets(&h, extra_secrets)),
        created_at_ms: now_ms,
    };
    validate_edge(&edge)?;
    Ok(edge)
}

fn make_file_node(id: &str, path: &str, now_ms: u64) -> Node {
    Node {
        id: id.to_owned(),
        kind: NodeKind::File,
        title: path.to_owned(),
        body: String::new(),
        tags: Vec::new(),
        path: Some(path.to_owned()),
        commit_sha: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    }
}

pub(super) fn append_event(
    events_fd: BorrowedFd<'_>,
    shard: &str,
    event: &MemoryEvent,
) -> Result<(), MemoryError> {
    // Serialize and enforce the line cap before touching the filesystem so oversized
    // events never create an empty shard file.
    let envelope = EventLine {
        schema: MEMORY_SCHEMA_VERSION,
        event: event.clone(),
    };
    let mut buf = serde_json::to_vec(&envelope).map_err(|err| {
        MemoryError::InvalidInput(format!("failed to serialize memory event: {err}"))
    })?;
    buf.push(b'\n');

    if buf.len() > MAX_EVENT_LINE_BYTES {
        return Err(MemoryError::InvalidInput(format!(
            "serialized memory event of {} bytes exceeds {MAX_EVENT_LINE_BYTES} byte cap",
            buf.len()
        )));
    }

    let label = format!(".kalita/memory/events/{shard}");
    let (fd, created) = open_regular_rw_0600(events_fd, shard, &label)?;
    if created {
        fsync_dir(events_fd)?;
    }

    let mut file = File::from(fd);
    let parsed = read_jsonl_events(&file, &label, true)?;
    if parsed.truncated_tail {
        truncate_and_sync(&file, parsed.valid_end)?;
    }

    file.seek(SeekFrom::Start(parsed.valid_end))?;
    if let Err(err) = file.write_all(&buf).and_then(|()| file.sync_data()) {
        let _ = truncate_and_sync(&file, parsed.valid_end);
        return Err(err.into());
    }
    Ok(())
}

pub(super) fn serialize_snapshot(graph: &Graph) -> Result<Vec<u8>, MemoryError> {
    let mut out = Vec::new();
    for node in graph.nodes().values() {
        let line = EventLine {
            schema: MEMORY_SCHEMA_VERSION,
            event: MemoryEvent::UpsertNode { node: node.clone() },
        };
        serde_json::to_writer(&mut out, &line).map_err(|err| {
            MemoryError::InvalidInput(format!("failed to serialize snapshot node: {err}"))
        })?;
        out.push(b'\n');
    }
    for edge in graph.edges() {
        let line = EventLine {
            schema: MEMORY_SCHEMA_VERSION,
            event: MemoryEvent::AddEdge { edge: edge.clone() },
        };
        serde_json::to_writer(&mut out, &line).map_err(|err| {
            MemoryError::InvalidInput(format!("failed to serialize snapshot edge: {err}"))
        })?;
        out.push(b'\n');
    }
    Ok(out)
}

pub(super) fn compute_manifest_from_snapshot(snapshot_bytes: &[u8]) -> String {
    let snap_hash = Sha256::digest(snapshot_bytes);
    let mut manifest = Sha256::new();
    manifest.update(b"kalita-memory-manifest-v1\0");
    manifest.update(b"snapshot\0");
    manifest.update(snap_hash);
    encode_hex(&manifest.finalize())
}

pub(super) fn try_read_valid_index(fd: OwnedFd, expected_manifest: &str) -> Option<MemoryIndex> {
    let file = File::from(fd);
    let mut buf = Vec::new();
    let cap = (MAX_INDEX_BYTES as u64).saturating_add(1);
    file.take(cap).read_to_end(&mut buf).ok()?;
    if buf.len() > MAX_INDEX_BYTES {
        return None;
    }
    let idx: MemoryIndex = serde_json::from_slice(&buf).ok()?;
    idx.matches_manifest(expected_manifest).then_some(idx)
}

pub(super) fn write_index_atomic(
    cache_fd: BorrowedFd<'_>,
    index: &MemoryIndex,
) -> Result<(), MemoryError> {
    let bytes = serde_json::to_vec(index).map_err(|err| {
        MemoryError::InvalidInput(format!("failed to serialize memory index: {err}"))
    })?;
    write_atomic_0600(
        cache_fd,
        INDEX_FILE,
        "memory.idx",
        &bytes,
        ".kalita/cache/memory.idx",
    )
}
