/*!
 * Server-side [`BrokerHandler`] implementation wiring `kalita-host`'s
 * authenticated per-session Unix-socket broker to `kalita-memory` storage,
 * safe FD-pinned file-anchor hashing, secret redaction, and fail-closed
 * read/write method classification.
 */
mod helpers;
#[cfg(test)]
mod tests;

pub(crate) use helpers::{
    compute_graph_stale, now_millis, resolve_anchors, resolve_single_anchor, session_shard_name,
    truncate_utf8,
};

use crate::mem_cli::{DEFAULT_DEPTH, DEFAULT_SEARCH_BUDGET};
use helpers::{
    opt_bool, opt_str, opt_str_vec, opt_usize, parse_edge_inputs, parse_semantic_node_kind, req_str,
};
use kalita_core::sanitize::sanitize_single_line;
use kalita_host::{BrokerHandler, BrokerRequest, BrokerRpcError};
use kalita_memory::{
    AddNodeInput, EdgeInput, EdgeKind, MAX_EDGES_PER_OP, MemoryError, MemoryStore, SearchQuery,
    format_neighbors, format_search_results, neighbors, redact_secrets, search, show_node,
    validate_anchor_path,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    str::FromStr,
    sync::{Arc, Mutex},
};

const DEFAULT_SEARCH_MAX_RESULTS: usize = 20;

/// Authenticated session broker handler backed by `<project_root>/.kalita/memory/`.
pub struct MemoryBrokerHandler {
    project_root: PathBuf,
    shard: String,
    store: MemoryStore,
    extra_secrets: Vec<String>,
    produced_ids: Arc<Mutex<Vec<String>>>,
}

impl MemoryBrokerHandler {
    #[must_use]
    pub fn new(
        project_root: PathBuf,
        shard: String,
        extra_secrets: Vec<String>,
        produced_ids: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        let store = MemoryStore::new(&project_root);
        Self {
            project_root,
            shard,
            store,
            extra_secrets,
            produced_ids,
        }
    }

    fn record_produced(&self, id: &str) {
        let mut guard = self
            .produced_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push(id.to_owned());
    }

    fn handle_search(&self, params: &Value) -> Result<Value, BrokerRpcError> {
        let query = opt_str(params, "query")?.unwrap_or_default();
        let files = opt_str_vec(params, "files")?;
        let budget = opt_usize(params, "budget")?.unwrap_or(DEFAULT_SEARCH_BUDGET);
        let history = opt_bool(params, "history")?.unwrap_or(false);

        if query.trim().is_empty() && files.is_empty() {
            return Err(BrokerRpcError::invalid_request(
                "search requires a query or at least one file filter",
            ));
        }
        if budget == 0 {
            return Err(BrokerRpcError::invalid_request("budget must be at least 1"));
        }
        for path in &files {
            validate_anchor_path(path).map_err(|err| self.map_memory_err(&err))?;
        }

        let (graph, index) = self
            .store
            .load_indexed()
            .map_err(|err| self.map_memory_err(&err))?;
        let stale = compute_graph_stale(&self.project_root, &graph);
        let hits = search(
            &graph,
            &index,
            &SearchQuery {
                query,
                files,
                include_history: history,
                exclude_ids: BTreeSet::new(),
                max_results: DEFAULT_SEARCH_MAX_RESULTS,
            },
            &stale,
        );
        let formatted = format_search_results(&graph, &hits, budget, &self.extra_secrets);
        let included_ids: Vec<String> = formatted
            .included_ids
            .iter()
            .map(|id| redact_secrets(&sanitize_single_line(id), &self.extra_secrets))
            .collect();
        Ok(json!({
            "text": formatted.text,
            "included_ids": included_ids,
        }))
    }

    fn handle_show(&self, params: &Value) -> Result<Value, BrokerRpcError> {
        let id = req_str(params, "id")?;
        let history = opt_bool(params, "history")?.unwrap_or(false);
        let graph = self.store.load().map_err(|err| self.map_memory_err(&err))?;
        let stale = compute_graph_stale(&self.project_root, &graph);
        let text = show_node(&graph, &id, history, &stale, &self.extra_secrets)
            .map_err(|err| self.map_memory_err(&err))?;
        Ok(json!({ "text": text }))
    }

    fn handle_neighbors(&self, params: &Value) -> Result<Value, BrokerRpcError> {
        let id = req_str(params, "id")?;
        let depth = opt_usize(params, "depth")?.unwrap_or(DEFAULT_DEPTH);
        let history = opt_bool(params, "history")?.unwrap_or(false);
        if depth == 0 {
            return Err(BrokerRpcError::invalid_request("depth must be at least 1"));
        }

        let graph = self.store.load().map_err(|err| self.map_memory_err(&err))?;
        let stale = compute_graph_stale(&self.project_root, &graph);
        let entries = neighbors(&graph, &id, depth, history, &stale)
            .map_err(|err| self.map_memory_err(&err))?;
        let text = format_neighbors(&entries, &self.extra_secrets);
        Ok(json!({
            "text": text,
            "count": entries.len(),
        }))
    }

    fn handle_add(&self, params: &Value) -> Result<Value, BrokerRpcError> {
        let kind_str = req_str(params, "kind")?;
        let kind = parse_semantic_node_kind(&kind_str)?;
        let title = req_str(params, "title")?;
        let body = opt_str(params, "body")?.unwrap_or_default();
        let tags = opt_str_vec(params, "tags")?;
        let files = opt_str_vec(params, "files")?;
        let raw_edges = opt_str_vec(params, "edges")?;

        let total_edges = files.len().saturating_add(raw_edges.len());
        if total_edges > MAX_EDGES_PER_OP {
            return Err(BrokerRpcError::invalid_request(format!(
                "operation creates {total_edges} edges (max {MAX_EDGES_PER_OP})"
            )));
        }

        let edges = parse_edge_inputs(&raw_edges)?;
        let anchors = resolve_anchors(&self.project_root, &files, &self.extra_secrets)?;

        let node = self
            .store
            .add_node(
                &self.shard,
                AddNodeInput {
                    id: None,
                    kind,
                    title,
                    body,
                    tags,
                    path: None,
                    commit_sha: None,
                    anchors,
                    edges,
                    now_ms: now_millis(),
                },
                &self.extra_secrets,
            )
            .map_err(|err| self.map_memory_err(&err))?;

        self.record_produced(&node.id);
        let safe_id = redact_secrets(&sanitize_single_line(&node.id), &self.extra_secrets);
        let safe_title = redact_secrets(&sanitize_single_line(&node.title), &self.extra_secrets);
        Ok(json!({
            "id": safe_id,
            "kind": node.kind.as_str(),
            "title": safe_title,
            "text": format!("{safe_id}\n"),
        }))
    }

    fn handle_link(&self, params: &Value) -> Result<Value, BrokerRpcError> {
        let from = req_str(params, "from")?;
        let rel_str = req_str(params, "rel")?;
        let rel = EdgeKind::from_str(&rel_str)
            .map_err(|err| BrokerRpcError::invalid_request(err.to_string()))?;
        let to = req_str(params, "to")?;

        let edge = if rel == EdgeKind::AnchoredTo {
            let anchor = resolve_single_anchor(&self.project_root, &to, &self.extra_secrets)?;
            self.store
                .link_file_anchor(
                    &self.shard,
                    &from,
                    anchor,
                    now_millis(),
                    &self.extra_secrets,
                )
                .map_err(|err| self.map_memory_err(&err))?
        } else {
            self.store
                .link_nodes(
                    &self.shard,
                    &from,
                    EdgeInput {
                        kind: rel,
                        to,
                        content_hash: None,
                    },
                    now_millis(),
                    &self.extra_secrets,
                )
                .map_err(|err| self.map_memory_err(&err))?
        };

        let safe_from = redact_secrets(&sanitize_single_line(&edge.from), &self.extra_secrets);
        let safe_to = redact_secrets(&sanitize_single_line(&edge.to), &self.extra_secrets);
        Ok(json!({
            "from": safe_from,
            "rel": edge.kind.as_str(),
            "to": safe_to,
            "text": format!("{safe_from} -> {} -> {safe_to}\n", edge.kind.as_str()),
        }))
    }

    fn handle_supersede(&self, params: &Value) -> Result<Value, BrokerRpcError> {
        let old_id = req_str(params, "old_id")?;
        let kind_str = req_str(params, "kind")?;
        let kind = parse_semantic_node_kind(&kind_str)?;
        let title = req_str(params, "title")?;
        let body = opt_str(params, "body")?.unwrap_or_default();
        let tags = opt_str_vec(params, "tags")?;
        let files = opt_str_vec(params, "files")?;

        let total_edges = files.len().saturating_add(1);
        if total_edges > MAX_EDGES_PER_OP {
            return Err(BrokerRpcError::invalid_request(format!(
                "operation creates {total_edges} edges (max {MAX_EDGES_PER_OP})"
            )));
        }

        let anchors = resolve_anchors(&self.project_root, &files, &self.extra_secrets)?;

        let node = self
            .store
            .supersede_node(
                &self.shard,
                &old_id,
                AddNodeInput {
                    id: None,
                    kind,
                    title,
                    body,
                    tags,
                    path: None,
                    commit_sha: None,
                    anchors,
                    edges: Vec::new(),
                    now_ms: now_millis(),
                },
                &self.extra_secrets,
            )
            .map_err(|err| self.map_memory_err(&err))?;

        self.record_produced(&node.id);
        let safe_id = redact_secrets(&sanitize_single_line(&node.id), &self.extra_secrets);
        let safe_title = redact_secrets(&sanitize_single_line(&node.title), &self.extra_secrets);
        Ok(json!({
            "id": safe_id,
            "supersedes": redact_secrets(&sanitize_single_line(&old_id), &self.extra_secrets),
            "kind": node.kind.as_str(),
            "title": safe_title,
            "text": format!("{safe_id}\n"),
        }))
    }

    fn map_memory_err(&self, err: &MemoryError) -> BrokerRpcError {
        let msg = redact_secrets(&err.to_string(), &self.extra_secrets);
        match err {
            MemoryError::NotFound(_) => BrokerRpcError::not_found(msg),
            MemoryError::NodeTooLarge { .. } => BrokerRpcError::limit_exceeded(msg),
            MemoryError::InvalidInput(_) | MemoryError::SecurityViolation(_) => {
                BrokerRpcError::invalid_request(msg)
            }
            MemoryError::UnsupportedSchema { .. }
            | MemoryError::CorruptShard { .. }
            | MemoryError::Io(_) => BrokerRpcError::internal(msg),
        }
    }
}

impl BrokerHandler for MemoryBrokerHandler {
    fn is_write_method(&self, method: &str) -> bool {
        // Fail closed: any unknown method is treated as mutating so read-only
        // sessions reject it before reaching `handle`.
        !matches!(method, "search" | "show" | "neighbors")
    }

    fn handle(&self, req: BrokerRequest) -> Result<Value, BrokerRpcError> {
        let res = match req.method.as_str() {
            "search" => self.handle_search(&req.params),
            "show" => self.handle_show(&req.params),
            "neighbors" => self.handle_neighbors(&req.params),
            "add" => self.handle_add(&req.params),
            "link" => self.handle_link(&req.params),
            "supersede" => self.handle_supersede(&req.params),
            other => Err(BrokerRpcError::invalid_request(format!(
                "unknown broker method '{other}'"
            ))),
        };
        res.map_err(|mut err| {
            err.message = sanitize_single_line(&redact_secrets(&err.message, &self.extra_secrets));
            err
        })
    }
}
