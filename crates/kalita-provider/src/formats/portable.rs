/*!
 * Cross-format `portable()` conversion through a shared semantic model
 * (`User`, `Assistant`, `ToolResult`) that strips provider- and account-specific
 * artifacts (`thinking`, `redacted_thinking`, `signature`, `reasoning`,
 * `reasoning_content`, `cache_control`, provider IDs) and emits clean native wire items.
 */
use kalita_core::Json;
use serde_json::{Map, json};

#[derive(Clone, Debug, PartialEq, Eq)]
struct PortableCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PortableItem {
    User(String),
    Assistant {
        text: String,
        calls: Vec<PortableCall>,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
}

/// Convert any Anthropic, Responses, or Chat context into clean Anthropic wire items.
#[must_use]
pub(crate) fn convert_to_anthropic(context: &[Json]) -> Vec<Json> {
    let semantic = parse_context(context);
    let mut out = Vec::with_capacity(semantic.len());
    for item in semantic {
        match item {
            PortableItem::User(text) => {
                out.push(json!({
                    "role": "user",
                    "content": [{ "type": "text", "text": text }],
                }));
            }
            PortableItem::Assistant { text, calls } => {
                let mut blocks = Vec::new();
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                for call in calls {
                    let input = serde_json::from_str::<Json>(&call.arguments)
                        .ok()
                        .filter(Json::is_object)
                        .unwrap_or_else(|| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input,
                    }));
                }
                if !blocks.is_empty() {
                    out.push(json!({
                        "role": "assistant",
                        "content": blocks,
                    }));
                }
            }
            PortableItem::ToolResult {
                id,
                content,
                is_error,
            } => {
                out.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": id,
                        "content": content,
                        "is_error": is_error,
                    }],
                }));
            }
        }
    }
    out
}

/// Convert any Anthropic, Responses, or Chat context into clean Responses wire items.
#[must_use]
pub(crate) fn convert_to_responses(context: &[Json]) -> Vec<Json> {
    let semantic = parse_context(context);
    let mut out = Vec::with_capacity(semantic.len());
    for item in semantic {
        match item {
            PortableItem::User(text) => {
                out.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": text }],
                }));
            }
            PortableItem::Assistant { text, calls } => {
                if !text.is_empty() {
                    out.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    }));
                }
                for call in calls {
                    out.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments,
                    }));
                }
            }
            PortableItem::ToolResult { id, content, .. } => {
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": id,
                    "output": content,
                }));
            }
        }
    }
    out
}

/// Convert any Anthropic, Responses, or Chat context into clean Chat Completions wire items.
#[must_use]
pub(crate) fn convert_to_chat(context: &[Json]) -> Vec<Json> {
    let semantic = parse_context(context);
    let mut out = Vec::with_capacity(semantic.len());
    for item in semantic {
        match item {
            PortableItem::User(text) => {
                out.push(json!({
                    "role": "user",
                    "content": text,
                }));
            }
            PortableItem::Assistant { text, calls } => {
                let mut msg = Map::new();
                msg.insert("role".to_owned(), Json::String("assistant".to_owned()));
                if text.is_empty() && !calls.is_empty() {
                    msg.insert("content".to_owned(), Json::Null);
                } else {
                    msg.insert("content".to_owned(), Json::String(text));
                }
                if !calls.is_empty() {
                    let wire_calls: Vec<Json> = calls
                        .into_iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": {
                                    "name": c.name,
                                    "arguments": c.arguments,
                                }
                            })
                        })
                        .collect();
                    msg.insert("tool_calls".to_owned(), Json::Array(wire_calls));
                }
                out.push(Json::Object(msg));
            }
            PortableItem::ToolResult { id, content, .. } => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": content,
                }));
            }
        }
    }
    out
}

fn parse_context(context: &[Json]) -> Vec<PortableItem> {
    let mut out = Vec::new();
    for item in context {
        parse_item(item, &mut out);
    }
    out
}

fn parse_item(item: &Json, out: &mut Vec<PortableItem>) {
    let Some(obj) = item.as_object() else {
        return;
    };

    if let Some(item_type) = obj.get("type").and_then(Json::as_str) {
        match item_type {
            "reasoning" => return,
            "function_call" => {
                let id = obj
                    .get("call_id")
                    .and_then(Json::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| obj.get("id").and_then(Json::as_str))
                    .unwrap_or("")
                    .to_owned();
                let name = obj
                    .get("name")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_owned();
                let arguments = stringify_arguments(obj.get("arguments"));
                push_assistant(
                    out,
                    String::new(),
                    vec![PortableCall {
                        id,
                        name,
                        arguments,
                    }],
                );
                return;
            }
            "function_call_output" => {
                let id = obj
                    .get("call_id")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_owned();
                let content = extract_text_value(obj.get("output"));
                out.push(PortableItem::ToolResult {
                    id,
                    content,
                    is_error: false,
                });
                return;
            }
            _ => {}
        }
    }

    match obj.get("role").and_then(Json::as_str) {
        Some("tool") => {
            let id = obj
                .get("tool_call_id")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned();
            let content = extract_text_value(obj.get("content"));
            out.push(PortableItem::ToolResult {
                id,
                content,
                is_error: false,
            });
        }
        Some("user") => parse_user_message(obj, out),
        Some("assistant") => parse_assistant_message(obj, out),
        _ => {}
    }
}

fn parse_user_message(obj: &Map<String, Json>, out: &mut Vec<PortableItem>) {
    match obj.get("content") {
        Some(Json::String(text)) => {
            if !text.is_empty() {
                out.push(PortableItem::User(text.clone()));
            }
        }
        Some(Json::Array(blocks)) => {
            let mut text_buf = String::new();
            for block in blocks {
                let Some(block_obj) = block.as_object() else {
                    continue;
                };
                match block_obj.get("type").and_then(Json::as_str) {
                    Some("tool_result") => {
                        if !text_buf.is_empty() {
                            out.push(PortableItem::User(std::mem::take(&mut text_buf)));
                        }
                        let id = block_obj
                            .get("tool_use_id")
                            .and_then(Json::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let content = extract_text_value(block_obj.get("content"));
                        let is_error = block_obj
                            .get("is_error")
                            .and_then(Json::as_bool)
                            .unwrap_or(false);
                        out.push(PortableItem::ToolResult {
                            id,
                            content,
                            is_error,
                        });
                    }
                    Some("text" | "input_text") => {
                        if let Some(t) = block_obj.get("text").and_then(Json::as_str) {
                            append_text_segment(&mut text_buf, t);
                        }
                    }
                    _ => {}
                }
            }
            if !text_buf.is_empty() {
                out.push(PortableItem::User(text_buf));
            }
        }
        _ => {}
    }
}

fn parse_assistant_message(obj: &Map<String, Json>, out: &mut Vec<PortableItem>) {
    let mut text = String::new();
    let mut calls = Vec::new();

    match obj.get("content") {
        Some(Json::String(s)) => text.push_str(s),
        Some(Json::Array(blocks)) => {
            for block in blocks {
                let Some(block_obj) = block.as_object() else {
                    continue;
                };
                match block_obj.get("type").and_then(Json::as_str) {
                    Some("text" | "output_text") => {
                        if let Some(t) = block_obj.get("text").and_then(Json::as_str) {
                            append_text_segment(&mut text, t);
                        }
                    }
                    Some("refusal") => {
                        if let Some(r) = block_obj
                            .get("refusal")
                            .and_then(Json::as_str)
                            .or_else(|| block_obj.get("text").and_then(Json::as_str))
                        {
                            append_text_segment(&mut text, r);
                        }
                    }
                    Some("tool_use") => {
                        let id = block_obj
                            .get("id")
                            .and_then(Json::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let name = block_obj
                            .get("name")
                            .and_then(Json::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let arguments = stringify_arguments(block_obj.get("input"));
                        calls.push(PortableCall {
                            id,
                            name,
                            arguments,
                        });
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if let Some(refusal) = obj.get("refusal").and_then(Json::as_str) {
        append_text_segment(&mut text, refusal);
    }

    if let Some(tool_calls) = obj.get("tool_calls").and_then(Json::as_array) {
        for tc in tool_calls {
            let Some(tc_obj) = tc.as_object() else {
                continue;
            };
            let id = tc_obj
                .get("id")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned();
            let func = tc_obj.get("function").and_then(Json::as_object);
            let name = func
                .and_then(|f| f.get("name"))
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_owned();
            let arguments = stringify_arguments(func.and_then(|f| f.get("arguments")));
            calls.push(PortableCall {
                id,
                name,
                arguments,
            });
        }
    }

    if !text.is_empty() || !calls.is_empty() {
        push_assistant(out, text, calls);
    }
}

fn push_assistant(out: &mut Vec<PortableItem>, text: String, calls: Vec<PortableCall>) {
    if let Some(PortableItem::Assistant {
        text: prev_text,
        calls: prev_calls,
    }) = out.last_mut()
    {
        if !text.is_empty() {
            append_text_segment(prev_text, &text);
        }
        prev_calls.extend(calls);
    } else {
        out.push(PortableItem::Assistant { text, calls });
    }
}

fn append_text_segment(target: &mut String, segment: &str) {
    if segment.is_empty() {
        return;
    }
    if !target.is_empty() {
        target.push('\n');
    }
    target.push_str(segment);
}

fn stringify_arguments(value: Option<&Json>) -> String {
    match value {
        Some(Json::String(s)) => s.clone(),
        Some(other) if !other.is_null() => other.to_string(),
        _ => "{}".to_owned(),
    }
}

fn extract_text_value(value: Option<&Json>) -> String {
    match value {
        Some(Json::String(s)) => s.clone(),
        Some(Json::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(Json::as_str) {
                    append_text_segment(&mut out, text);
                }
            }
            out
        }
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}
