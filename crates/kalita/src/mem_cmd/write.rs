/*!
 * Mutating `kalita mem` subcommands (`add`, `link`, `supersede`) with
 * pre-write semantic kind, edge, anchor, and payload validation so invalid
 * operations on fresh repositories never create `.kalita/` or record trust.
 */
use super::{CmdErr, FreshInitCtx, OPERATOR_SHARD};
use crate::{
    mem_broker::{now_millis, resolve_anchors, resolve_single_anchor},
    mem_cli::{AddArgs, LinkArgs, SupersedeArgs},
};
use kalita_core::sanitize::sanitize_single_line;
use kalita_memory::{
    AddNodeInput, EdgeInput, EdgeKind, MAX_EDGES_PER_OP, MemoryStore, Node, NodeKind,
    generate_node_id, redact_node, redact_secrets, validate_node,
};

pub(super) fn run_add(
    store: &MemoryStore,
    args: &AddArgs,
    extra_secrets: &[String],
    fresh: &mut FreshInitCtx<'_>,
) -> Result<String, CmdErr> {
    if !args.kind.is_semantic() {
        return Err(CmdErr::Message(format!(
            "node kind '{}' is host-managed",
            args.kind.as_str()
        )));
    }
    for (rel, _) in &args.edges {
        if matches!(rel, EdgeKind::AnchoredTo | EdgeKind::ProducedIn) {
            return Err(CmdErr::Message(format!(
                "edge kind '{}' is not allowed in --edge",
                rel.as_str()
            )));
        }
    }
    let total_edges = args.files.len().saturating_add(args.edges.len());
    if total_edges > MAX_EDGES_PER_OP {
        return Err(CmdErr::Message(format!(
            "operation creates {total_edges} edges (max {MAX_EDGES_PER_OP})"
        )));
    }
    if fresh.is_fresh
        && let Some((_, target)) = args.edges.first()
    {
        return Err(CmdErr::Message(format!(
            "memory target not found: {target}"
        )));
    }

    let anchors = resolve_anchors(store.project_root(), &args.files, extra_secrets)
        .map_err(|err| err.message)?;
    let now_ms = now_millis();
    prevalidate_semantic_node(
        args.kind,
        &args.title,
        &args.body,
        &args.tags,
        now_ms,
        extra_secrets,
    )?;

    fresh.ensure_ready(store.project_root())?;
    let edges = args
        .edges
        .iter()
        .map(|(kind, to)| EdgeInput {
            kind: *kind,
            to: to.clone(),
            content_hash: None,
        })
        .collect();
    let node = store
        .add_node(
            OPERATOR_SHARD,
            AddNodeInput {
                id: None,
                kind: args.kind,
                title: args.title.clone(),
                body: args.body.clone(),
                tags: args.tags.clone(),
                path: None,
                commit_sha: None,
                anchors,
                edges,
                now_ms,
            },
            extra_secrets,
        )
        .map_err(|err| err.to_string())?;
    Ok(format!(
        "{}\n",
        redact_secrets(&sanitize_single_line(&node.id), extra_secrets)
    ))
}

fn prevalidate_semantic_node(
    kind: NodeKind,
    title: &str,
    body: &str,
    tags: &[String],
    now_ms: u64,
    extra_secrets: &[String],
) -> Result<(), CmdErr> {
    let mut probe = Node {
        id: String::new(),
        kind,
        title: title.to_owned(),
        body: body.to_owned(),
        tags: tags.to_vec(),
        path: None,
        commit_sha: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    };
    redact_node(&mut probe, extra_secrets);
    probe.id = generate_node_id(probe.kind, &probe.title, &probe.body, now_ms);
    validate_node(&probe).map_err(|err| CmdErr::Message(err.to_string()))
}

pub(super) fn run_link(
    store: &MemoryStore,
    args: &LinkArgs,
    extra_secrets: &[String],
    fresh: &mut FreshInitCtx<'_>,
) -> Result<String, CmdErr> {
    let anchored = if args.rel == EdgeKind::AnchoredTo {
        Some(
            resolve_single_anchor(store.project_root(), &args.to, extra_secrets)
                .map_err(|err| err.message)?,
        )
    } else {
        None
    };
    if fresh.is_fresh {
        return Err(CmdErr::Message(format!(
            "memory target not found: {}",
            args.from
        )));
    }
    fresh.ensure_ready(store.project_root())?;
    let edge = if let Some(anchor) = anchored {
        store
            .link_file_anchor(
                OPERATOR_SHARD,
                &args.from,
                anchor,
                now_millis(),
                extra_secrets,
            )
            .map_err(|err| err.to_string())?
    } else {
        store
            .link_nodes(
                OPERATOR_SHARD,
                &args.from,
                EdgeInput {
                    kind: args.rel,
                    to: args.to.clone(),
                    content_hash: None,
                },
                now_millis(),
                extra_secrets,
            )
            .map_err(|err| err.to_string())?
    };
    let safe_from = redact_secrets(&sanitize_single_line(&edge.from), extra_secrets);
    let safe_to = redact_secrets(&sanitize_single_line(&edge.to), extra_secrets);
    Ok(format!(
        "{safe_from} -> {} -> {safe_to}\n",
        edge.kind.as_str()
    ))
}

pub(super) fn run_supersede(
    store: &MemoryStore,
    args: &SupersedeArgs,
    extra_secrets: &[String],
    fresh: &mut FreshInitCtx<'_>,
) -> Result<String, CmdErr> {
    if !args.kind.is_semantic() {
        return Err(CmdErr::Message(format!(
            "node kind '{}' is host-managed",
            args.kind.as_str()
        )));
    }
    let total_edges = args.files.len().saturating_add(1);
    if total_edges > MAX_EDGES_PER_OP {
        return Err(CmdErr::Message(format!(
            "operation creates {total_edges} edges (max {MAX_EDGES_PER_OP})"
        )));
    }
    let anchors = resolve_anchors(store.project_root(), &args.files, extra_secrets)
        .map_err(|err| err.message)?;
    if fresh.is_fresh {
        return Err(CmdErr::Message(format!(
            "memory target not found: {}",
            args.old_id
        )));
    }
    let now_ms = now_millis();
    prevalidate_semantic_node(
        args.kind,
        &args.title,
        &args.body,
        &args.tags,
        now_ms,
        extra_secrets,
    )?;
    fresh.ensure_ready(store.project_root())?;
    let node = store
        .supersede_node(
            OPERATOR_SHARD,
            &args.old_id,
            AddNodeInput {
                id: None,
                kind: args.kind,
                title: args.title.clone(),
                body: args.body.clone(),
                tags: args.tags.clone(),
                path: None,
                commit_sha: None,
                anchors,
                edges: Vec::new(),
                now_ms,
            },
            extra_secrets,
        )
        .map_err(|err| err.to_string())?;
    Ok(format!(
        "{}\n",
        redact_secrets(&sanitize_single_line(&node.id), extra_secrets)
    ))
}
