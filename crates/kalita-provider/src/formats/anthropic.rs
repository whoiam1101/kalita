/*!
 * Anthropic Messages API format adapter (`/messages`): prompt caching,
 * consecutive user-message coalescing, `prefix_mismatch_behavior` on edited
 * history, wire formatting, and HTTP error classification.
 */
mod decoder;

use crate::{
    contract::{Decoder, Endpoint, Failure, Format, Http},
    formats::{
        common::{classify_http_failure, merge_extra, tool_fields},
        portable::convert_to_anthropic,
    },
};
use decoder::AnthropicDecoder;
use kalita_core::{Call, Json, RunStatus, Wire, ports::Request};
use serde_json::{Map, json};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u64 = 16_384;
const PROTECTED_KEYS: &[&str] = &[
    "model",
    "stream",
    "system",
    "tools",
    "messages",
    "prefix_mismatch_behavior",
];

/// Anthropic Messages API adapter (`/messages`).
#[derive(Clone, Copy, Debug, Default)]
pub struct AnthropicFormat;

impl Wire for AnthropicFormat {
    fn result(&self, call: &Call, status: RunStatus, text: &str) -> Json {
        json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": call.id,
                "content": text,
                "is_error": !matches!(status, RunStatus::Ok),
            }]
        })
    }

    fn note(&self, text: &str) -> Json {
        self.user(text)
    }
}

impl Format for AnthropicFormat {
    fn name(&self) -> &'static str {
        "anthropic"
    }

    fn user(&self, text: &str) -> Json {
        json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
    }

    fn http(&self, endpoint: &Endpoint, key: Option<&str>, request: &Request<'_>) -> Http {
        let mut headers = vec![("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned())];
        if let Some(api_key) = key {
            headers.push(("x-api-key".to_owned(), api_key.to_owned()));
        }

        let (tool_name, tool_desc, input_schema) = tool_fields(&request.session.tool);
        let mut body = Map::new();
        body.insert("model".to_owned(), Json::String(endpoint.model.clone()));
        body.insert("max_tokens".to_owned(), json!(DEFAULT_MAX_TOKENS));
        body.insert("stream".to_owned(), Json::Bool(true));
        body.insert(
            "system".to_owned(),
            json!([{ "type": "text", "text": request.session.system, "cache_control": { "type": "ephemeral" } }]),
        );
        body.insert(
            "tools".to_owned(),
            json!([{
                "name": tool_name,
                "description": tool_desc,
                "input_schema": input_schema,
                "cache_control": { "type": "ephemeral" },
            }]),
        );
        body.insert(
            "messages".to_owned(),
            Json::Array(prepare_messages(request.context)),
        );
        if request.edited {
            body.insert(
                "prefix_mismatch_behavior".to_owned(),
                Json::String("drop_block".to_owned()),
            );
        }
        merge_extra(&mut body, &endpoint.extra, PROTECTED_KEYS);

        Http {
            path: "/messages".to_owned(),
            headers,
            body: Json::Object(body),
        }
    }

    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(AnthropicDecoder::default())
    }

    fn failure(&self, status: u16, body: &str) -> Failure {
        classify_http_failure(status, body)
    }

    fn portable(&self, context: &[Json]) -> Vec<Json> {
        convert_to_anthropic(context)
    }
}

/// Coalesce consecutive `user` messages without mutating `context` and mark the
/// final cacheable content block of the last message with ephemeral `cache_control`.
fn prepare_messages(context: &[Json]) -> Vec<Json> {
    let mut out = Vec::with_capacity(context.len());
    let mut idx = 0;
    while idx < context.len() {
        let item = &context[idx];
        if is_user_role(item) {
            let mut end = idx + 1;
            while end < context.len() && is_user_role(&context[end]) {
                end += 1;
            }
            if end == idx + 1 {
                out.push(item.clone());
            } else {
                let mut blocks = Vec::new();
                for msg in &context[idx..end] {
                    append_content_blocks(msg, &mut blocks);
                }
                out.push(json!({ "role": "user", "content": blocks }));
            }
            idx = end;
        } else {
            out.push(item.clone());
            idx += 1;
        }
    }
    mark_last_cache_breakpoint(&mut out);
    out
}

fn is_user_role(item: &Json) -> bool {
    item.get("role").and_then(Json::as_str) == Some("user")
}

fn append_content_blocks(msg: &Json, out: &mut Vec<Json>) {
    match msg.get("content") {
        Some(Json::Array(arr)) => out.extend(arr.iter().cloned()),
        Some(Json::String(text)) if !text.is_empty() => {
            out.push(json!({ "type": "text", "text": text }));
        }
        Some(other) if !other.is_null() && !other.is_string() => out.push(other.clone()),
        _ => {}
    }
}

fn mark_last_cache_breakpoint(messages: &mut [Json]) {
    let Some(last_obj) = messages.last_mut().and_then(Json::as_object_mut) else {
        return;
    };
    match last_obj.get_mut("content") {
        Some(Json::String(text)) if !text.is_empty() => {
            let owned = text.clone();
            last_obj.insert(
                "content".to_owned(),
                json!([{
                    "type": "text",
                    "text": owned,
                    "cache_control": { "type": "ephemeral" },
                }]),
            );
        }
        Some(Json::Array(blocks)) => {
            if let Some(obj) = blocks
                .iter_mut()
                .rev()
                .find_map(|b| b.as_object_mut().filter(|obj| is_cacheable_block(obj)))
            {
                obj.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));
            }
        }
        _ => {}
    }
}

fn is_cacheable_block(obj: &Map<String, Json>) -> bool {
    match obj.get("type").and_then(Json::as_str) {
        Some("thinking" | "redacted_thinking") => false,
        Some("text") => obj
            .get("text")
            .and_then(Json::as_str)
            .is_some_and(|t| !t.is_empty()),
        _ => true,
    }
}
