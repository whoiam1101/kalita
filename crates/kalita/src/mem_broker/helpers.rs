/*!
 * Shared anchor-validation, stale-graph, shard-naming, and RPC parameter
 * parsing helpers for [`super::MemoryBrokerHandler`] and `kalita mem`.
 */
use kalita_host::{
    BrokerRpcError, DEFAULT_MAX_ANCHOR_BYTES, hash_project_anchors, resolve_and_hash_anchor,
};
use kalita_memory::{
    AnchorInput, EdgeInput, EdgeKind, Graph, NodeKind, redact_secrets, validate_anchor_path,
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::Path,
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

/// Hash all anchored files referenced by `graph` and compute the `[stale]` node set.
#[must_use]
pub(crate) fn compute_graph_stale(project_root: &Path, graph: &Graph) -> BTreeSet<String> {
    let hashes = hash_project_anchors(
        project_root,
        graph.anchored_file_paths(),
        DEFAULT_MAX_ANCHOR_BYTES,
    );
    graph.compute_stale(&hashes)
}

/// Truncate `text` to at most `max_bytes` on a valid UTF-8 character boundary.
#[must_use]
pub(crate) fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Validate, FD-pinned hash, and post-redaction validate a single file anchor path.
pub(crate) fn resolve_single_anchor(
    project_root: &Path,
    path: &str,
    extra_secrets: &[String],
) -> Result<AnchorInput, BrokerRpcError> {
    validate_anchor_path(path).map_err(|err| BrokerRpcError::invalid_request(err.to_string()))?;
    let anchored =
        resolve_and_hash_anchor(project_root, path, DEFAULT_MAX_ANCHOR_BYTES).map_err(|err| {
            BrokerRpcError::invalid_request(redact_secrets(&err.to_string(), extra_secrets))
        })?;
    let redacted = redact_secrets(&anchored.path, extra_secrets);
    validate_anchor_path(&redacted)
        .map_err(|err| BrokerRpcError::invalid_request(err.to_string()))?;
    Ok(AnchorInput {
        path: anchored.path,
        content_hash: Some(anchored.sha256),
    })
}

/// Resolve and hash each project-relative file path via [`resolve_single_anchor`].
pub(crate) fn resolve_anchors(
    project_root: &Path,
    files: &[String],
    extra_secrets: &[String],
) -> Result<Vec<AnchorInput>, BrokerRpcError> {
    let mut anchors = Vec::with_capacity(files.len());
    for path in files {
        anchors.push(resolve_single_anchor(project_root, path, extra_secrets)?);
    }
    Ok(anchors)
}

/// Current Unix wall-clock timestamp in milliseconds.
#[must_use]
pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Deterministic shard filename for `session_id`, guaranteed `<= 128` bytes.
#[must_use]
pub(crate) fn session_shard_name(session_id: &str) -> String {
    const MAX_STEM: usize = 122; // 128 - ".jsonl".len()
    if session_id.len() <= MAX_STEM {
        return format!("{session_id}.jsonl");
    }
    // Truncate on a UTF-8 boundary and append a deterministic FNV-1a suffix so long IDs stay bounded.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in session_id.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let prefix = truncate_utf8(session_id, 100);
    format!("{prefix}-{hash:016x}.jsonl")
}

pub(super) fn parse_semantic_node_kind(raw: &str) -> Result<NodeKind, BrokerRpcError> {
    let kind =
        NodeKind::from_str(raw).map_err(|err| BrokerRpcError::invalid_request(err.to_string()))?;
    if !kind.is_semantic() {
        return Err(BrokerRpcError::invalid_request(format!(
            "node kind '{}' is host-managed; expected decision, invariant, pitfall, concept, or preference",
            kind.as_str()
        )));
    }
    Ok(kind)
}

pub(super) fn parse_edge_inputs(specs: &[String]) -> Result<Vec<EdgeInput>, BrokerRpcError> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let (rel_str, to) = spec.split_once(':').ok_or_else(|| {
            BrokerRpcError::invalid_request(format!("invalid edge '{spec}': expected <rel>:<id>"))
        })?;
        let kind = EdgeKind::from_str(rel_str)
            .map_err(|err| BrokerRpcError::invalid_request(err.to_string()))?;
        if matches!(kind, EdgeKind::AnchoredTo | EdgeKind::ProducedIn) {
            return Err(BrokerRpcError::invalid_request(format!(
                "edge kind '{}' is not allowed in edges (use files for file anchors)",
                kind.as_str()
            )));
        }
        if to.is_empty() {
            return Err(BrokerRpcError::invalid_request(
                "edge target must not be empty",
            ));
        }
        out.push(EdgeInput {
            kind,
            to: to.to_owned(),
            content_hash: None,
        });
    }
    Ok(out)
}

pub(super) fn req_str(params: &Value, key: &str) -> Result<String, BrokerRpcError> {
    let val = opt_str(params, key)?.ok_or_else(|| {
        BrokerRpcError::invalid_request(format!("missing required field '{key}'"))
    })?;
    if val.is_empty() {
        return Err(BrokerRpcError::invalid_request(format!(
            "field '{key}' must not be empty"
        )));
    }
    Ok(val)
}

pub(super) fn opt_str(params: &Value, key: &str) -> Result<Option<String>, BrokerRpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(BrokerRpcError::invalid_request(format!(
            "field '{key}' must be a string"
        ))),
    }
}

pub(super) fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, BrokerRpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(BrokerRpcError::invalid_request(format!(
            "field '{key}' must be a boolean"
        ))),
    }
}

pub(super) fn opt_usize(params: &Value, key: &str) -> Result<Option<usize>, BrokerRpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| {
                BrokerRpcError::invalid_request(format!(
                    "field '{key}' must be a non-negative integer"
                ))
            }),
        Some(_) => Err(BrokerRpcError::invalid_request(format!(
            "field '{key}' must be an integer"
        ))),
    }
}

pub(super) fn opt_str_vec(params: &Value, key: &str) -> Result<Vec<String>, BrokerRpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().ok_or_else(|| {
                    BrokerRpcError::invalid_request(format!(
                        "field '{key}' must be an array of strings"
                    ))
                })?;
                out.push(s.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(BrokerRpcError::invalid_request(format!(
            "field '{key}' must be an array"
        ))),
    }
}
