/*!
 * Shared pure helpers for all API format adapters: strict `bash` tool argument
 * parsing, SSE index allocation, HTTP and inline SSE failure classification with
 * untruncated overflow detection, safe `endpoint.extra` merging, and canonical
 * tool-schema extraction.
 */
use crate::{
    contract::Failure,
    http_util::summarize_error,
    prompt::{BASH_TOOL_NAME, bash_tool_schema},
};
use kalita_core::{Call, Fault, Json};
use serde_json::{Map, json};
use std::collections::BTreeMap;

fn invalid_call(id: String, reason: String) -> Call {
    Call {
        id,
        command: Err(reason),
        timeout_s: None,
        label: None,
    }
}

/// Parse an optional non-negative SSE `u64` index.
///
/// - Absent or `null`: allocates `max_key + 1` (or `0` when empty), returning
///   `None` on `u64::MAX` saturation.
/// - Non-negative integer: returns `Some(idx)`.
/// - Negative integer or non-integer type: returns `None` so callers ignore it.
#[must_use]
pub(crate) fn parse_optional_index<V>(value: Option<&Json>, map: &BTreeMap<u64, V>) -> Option<u64> {
    match value {
        None | Some(Json::Null) => match map.keys().next_back() {
            None => Some(0),
            Some(&k) => k.checked_add(1),
        },
        Some(v) => v.as_u64(),
    }
}

/// Parse a raw JSON arguments string for a tool invocation into a [`Call`].
///
/// Never panics on malformed JSON, wrong types, unknown tool names, or unknown fields.
#[must_use]
pub(crate) fn parse_bash_call(id: String, name: &str, raw_args: &str) -> Call {
    if name != BASH_TOOL_NAME {
        return invalid_call(
            id,
            format!("unknown tool '{name}'; only '{BASH_TOOL_NAME}' is available"),
        );
    }
    match serde_json::from_str::<Json>(raw_args) {
        Ok(value) => parse_bash_call_value(id, name, &value),
        Err(err) => invalid_call(id, format!("invalid bash arguments JSON: {err}")),
    }
}

/// Validate a parsed JSON value for a `bash` tool invocation into a [`Call`].
#[must_use]
pub(crate) fn parse_bash_call_value(id: String, name: &str, value: &Json) -> Call {
    if name != BASH_TOOL_NAME {
        return invalid_call(
            id,
            format!("unknown tool '{name}'; only '{BASH_TOOL_NAME}' is available"),
        );
    }
    let Some(obj) = value.as_object() else {
        return invalid_call(id, "bash arguments must be a JSON object".to_owned());
    };

    for key in obj.keys() {
        if !matches!(key.as_str(), "command" | "timeout_s" | "label") {
            return invalid_call(id, format!("unknown bash argument '{key}'"));
        }
    }

    let command = match obj.get("command") {
        Some(Json::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(Json::String(_)) => {
            return invalid_call(id, "bash 'command' must be a non-empty string".to_owned());
        }
        Some(_) => {
            return invalid_call(id, "bash 'command' must be a string".to_owned());
        }
        None => {
            return invalid_call(id, "missing required bash argument 'command'".to_owned());
        }
    };

    let timeout_s = match obj.get("timeout_s") {
        None | Some(Json::Null) => None,
        Some(val) => {
            let Some(secs) = val
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n >= 1)
            else {
                return invalid_call(
                    id,
                    "bash 'timeout_s' must be an integer between 1 and 4294967295".to_owned(),
                );
            };
            Some(secs)
        }
    };

    let label = match obj.get("label") {
        None | Some(Json::Null) => None,
        Some(Json::String(s)) if s.is_empty() => None,
        Some(Json::String(s)) => Some(s.clone()),
        Some(_) => {
            return invalid_call(id, "bash 'label' must be a string".to_owned());
        }
    };

    Call {
        id,
        command: Ok(command),
        timeout_s,
        label,
    }
}

/// Extract `(name, description, parameters)` from `Session.tool`, falling back
/// to the canonical `bash` schema fields when a minimal session omits or corrupts them.
#[must_use]
pub(crate) fn tool_fields(tool: &Json) -> (String, String, Json) {
    let fallback = bash_tool_schema();
    let name = tool
        .get("name")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(BASH_TOOL_NAME)
        .to_owned();
    let description = tool
        .get("description")
        .and_then(Json::as_str)
        .or_else(|| fallback.get("description").and_then(Json::as_str))
        .unwrap_or("")
        .to_owned();
    let parameters = tool
        .get("parameters")
        .filter(|v| v.is_object())
        .or_else(|| tool.get("input_schema").filter(|v| v.is_object()))
        .cloned()
        .or_else(|| fallback.get("parameters").cloned())
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    (name, description, parameters)
}

/// Merge top-level keys from `extra` into `body`, skipping `protected` protocol keys.
pub(crate) fn merge_extra(body: &mut Map<String, Json>, extra: &Json, protected: &[&str]) {
    let Some(map) = extra.as_object() else {
        return;
    };
    for (key, value) in map {
        if !protected.contains(&key.as_str()) {
            body.insert(key.clone(), value.clone());
        }
    }
}

/// Extracted structured provider error metadata preserving the untruncated message
/// for classification alongside a bounded single-line summary for diagnostics.
#[derive(Debug, Default)]
pub(crate) struct ErrorInfo {
    pub(crate) kind: Option<String>,
    pub(crate) code: Option<String>,
    pub(crate) raw_message: String,
    pub(crate) summary: String,
}

/// Parse a provider error JSON body (or fall back to the raw body with a bounded summary).
#[must_use]
pub(crate) fn extract_error_info(body: &str) -> ErrorInfo {
    if let Ok(val) = serde_json::from_str::<Json>(body) {
        let err_obj = val
            .get("error")
            .and_then(Json::as_object)
            .or_else(|| val.as_object());
        if let Some(obj) = err_obj {
            let kind = obj.get("type").and_then(Json::as_str).map(str::to_owned);
            let code = obj.get("code").and_then(Json::as_str).map(str::to_owned);
            let raw_msg = obj
                .get("message")
                .and_then(Json::as_str)
                .or_else(|| obj.get("detail").and_then(Json::as_str))
                .or_else(|| val.get("error").and_then(Json::as_str))
                .or_else(|| val.get("message").and_then(Json::as_str));
            if let Some(msg) = raw_msg {
                return ErrorInfo {
                    kind,
                    code,
                    raw_message: msg.to_owned(),
                    summary: summarize_error(msg),
                };
            }
            if kind.is_some() || code.is_some() {
                return ErrorInfo {
                    kind,
                    code,
                    raw_message: body.to_owned(),
                    summary: summarize_error(body),
                };
            }
        }
    }
    ErrorInfo {
        kind: None,
        code: None,
        raw_message: body.to_owned(),
        summary: summarize_error(body),
    }
}

fn is_overflow_token(text: &str) -> bool {
    let l = text.to_ascii_lowercase();
    l.contains("context_length_exceeded")
        || l.contains("max_tokens_exceeded")
        || l.contains("model_context_window_exceeded")
        || l.contains("context_window_exceeded")
        || l.contains("request_too_large")
        || l.contains("prompt_too_long")
}

fn is_overflow_tag(kind: Option<&str>, code: Option<&str>) -> bool {
    kind.is_some_and(is_overflow_token) || code.is_some_and(is_overflow_token)
}

fn is_overflow_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    is_overflow_token(&lower)
        || lower.contains("prompt is too long")
        || lower.contains("input is too long")
        || lower.contains("too many tokens")
        || lower.contains("maximum context length")
        || lower.contains("tokens exceed")
        || lower.contains("exceeds the context")
        || lower.contains("request too large")
        || (lower.contains("context window")
            && (lower.contains("exceed")
                || lower.contains("limit")
                || lower.contains("full")
                || lower.contains("maximum")
                || lower.contains("too long")))
        || (lower.contains("token limit") && (lower.contains("exceed") || lower.contains("reach")))
}

fn is_retryable_tag(kind: Option<&str>, code: Option<&str>) -> bool {
    [kind, code].into_iter().flatten().any(|tag| {
        matches!(
            tag.to_ascii_lowercase().as_str(),
            "overloaded_error"
                | "rate_limit_error"
                | "rate_limit_exceeded"
                | "api_error"
                | "server_error"
                | "internal_error"
                | "service_unavailable"
                | "timeout"
                | "request_timeout"
        )
    })
}

/// Classify a non-2xx HTTP status and bounded response body into a [`Failure`].
#[must_use]
pub(crate) fn classify_http_failure(status: u16, body: &str) -> Failure {
    if matches!(status, 408 | 429 | 500..=599) {
        return Failure::Retry { after_ms: None };
    }
    if status == 413 {
        return Failure::Fault(Fault::Overflow);
    }

    let info = extract_error_info(body);
    match status {
        400 | 422 => {
            if is_overflow_tag(info.kind.as_deref(), info.code.as_deref())
                || is_overflow_message(&info.raw_message)
                || is_overflow_message(body)
            {
                Failure::Fault(Fault::Overflow)
            } else {
                Failure::Fault(Fault::Rejected(info.summary))
            }
        }
        _ => Failure::Fault(Fault::Fatal(format!("HTTP {status}: {}", info.summary))),
    }
}

/// Classify an inline SSE error payload (Anthropic `error`, Responses `response.failed`, Chat `error`).
///
/// Explicit overflow `kind`/`code` tokens take priority; explicit retryable tags
/// take priority over message-substring heuristics so TPM rate-limit messages
/// containing `"Request too large"` retry instead of turning into `Fault::Overflow`.
#[must_use]
pub(crate) fn classify_error_payload(
    kind: Option<&str>,
    code: Option<&str>,
    message: &str,
) -> Failure {
    if is_overflow_tag(kind, code) {
        return Failure::Fault(Fault::Overflow);
    }
    if is_retryable_tag(kind, code) {
        return Failure::Retry { after_ms: None };
    }
    if is_overflow_message(message) {
        return Failure::Fault(Fault::Overflow);
    }

    let summary = summarize_error(message);
    let is_rejected = [kind, code].into_iter().flatten().any(|tag| {
        matches!(
            tag.to_ascii_lowercase().as_str(),
            "invalid_request_error" | "bad_request" | "invalid_value"
        )
    });
    if is_rejected {
        return Failure::Fault(Fault::Rejected(summary));
    }

    Failure::Fault(Fault::Fatal(summary))
}
