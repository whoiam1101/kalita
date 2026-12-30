/*!
 * `OpenAI` Chat Completions API format adapter (`/chat/completions`): streaming
 * text, multi-index `tool_calls`, `reasoning_content`, `stream_options` usage,
 * and finish-reason / refusal classification.
 */
use crate::{
    contract::{Decoder, Endpoint, Failure, Format, Http},
    formats::{
        common::{
            classify_error_payload, classify_http_failure, merge_extra, parse_bash_call,
            tool_fields,
        },
        portable::convert_to_chat,
    },
};
use kalita_core::{Call, Fault, Finish, Json, Reply, RunStatus, Usage, Wire, ports::Request};
use serde_json::{Map, json};
use std::collections::BTreeMap;

const PROTECTED_KEYS: &[&str] = &["model", "stream", "stream_options", "tools", "messages"];

/// `OpenAI` Chat Completions API adapter (`/chat/completions`).
#[derive(Clone, Copy, Debug, Default)]
pub struct ChatFormat;

impl Wire for ChatFormat {
    fn result(&self, call: &Call, _status: RunStatus, text: &str) -> Json {
        json!({
            "role": "tool",
            "tool_call_id": call.id,
            "content": text,
        })
    }

    fn note(&self, text: &str) -> Json {
        self.user(text)
    }
}

impl Format for ChatFormat {
    fn name(&self) -> &'static str {
        "chat"
    }

    fn user(&self, text: &str) -> Json {
        json!({
            "role": "user",
            "content": text,
        })
    }

    fn http(&self, endpoint: &Endpoint, key: Option<&str>, request: &Request<'_>) -> Http {
        let mut headers = Vec::new();
        if let Some(api_key) = key {
            headers.push(("authorization".to_owned(), format!("Bearer {api_key}")));
        }

        let (tool_name, tool_desc, parameters) = tool_fields(&request.session.tool);
        let mut messages = Vec::with_capacity(request.context.len() + 1);
        messages.push(json!({
            "role": "system",
            "content": request.session.system,
        }));
        messages.extend(request.context.iter().cloned());

        let mut body = Map::new();
        body.insert("model".to_owned(), Json::String(endpoint.model.clone()));
        body.insert("stream".to_owned(), Json::Bool(true));
        body.insert(
            "stream_options".to_owned(),
            json!({ "include_usage": true }),
        );
        body.insert(
            "tools".to_owned(),
            json!([{
                "type": "function",
                "function": {
                    "name": tool_name,
                    "description": tool_desc,
                    "parameters": parameters,
                }
            }]),
        );
        body.insert("messages".to_owned(), Json::Array(messages));
        merge_extra(&mut body, &endpoint.extra, PROTECTED_KEYS);

        Http {
            path: "/chat/completions".to_owned(),
            headers,
            body: Json::Object(body),
        }
    }

    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(ChatDecoder::default())
    }

    fn failure(&self, status: u16, body: &str) -> Failure {
        classify_http_failure(status, body)
    }

    fn portable(&self, context: &[Json]) -> Vec<Json> {
        convert_to_chat(context)
    }
}

#[derive(Default)]
struct ChatToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct ChatDecoder {
    content: String,
    refusal: String,
    reasoning_content: String,
    tool_calls: BTreeMap<u64, ChatToolCall>,
    finish_reason: Option<String>,
    usage: Usage,
    saw_done: bool,
}

impl ChatDecoder {
    fn update_usage(&mut self, usage: &Json) {
        let input = usage
            .get("prompt_tokens")
            .and_then(Json::as_u64)
            .unwrap_or(self.usage.input);
        let cached = usage
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Json::as_u64)
            .unwrap_or(self.usage.cached);
        let output = usage
            .get("completion_tokens")
            .and_then(Json::as_u64)
            .unwrap_or(self.usage.output);
        let total = usage
            .get("total_tokens")
            .and_then(Json::as_u64)
            .unwrap_or_else(|| input.saturating_add(output));
        self.usage = Usage {
            context: total,
            input,
            cached,
            cache_write: 0,
            output,
            cost: None,
        };
    }

    fn resolve_tool_call_index(&self, tc_obj: &Map<String, Json>) -> Option<u64> {
        match tc_obj.get("index") {
            Some(val) if !val.is_null() => val.as_u64(),
            _ => {
                let has_id = tc_obj
                    .get("id")
                    .and_then(Json::as_str)
                    .is_some_and(|s| !s.is_empty());
                if has_id {
                    match self.tool_calls.keys().next_back() {
                        None => Some(0),
                        Some(&k) => k.checked_add(1),
                    }
                } else {
                    Some(self.tool_calls.keys().next_back().copied().unwrap_or(0))
                }
            }
        }
    }

    fn merge_tool_call_deltas(&mut self, deltas: &[Json]) {
        for tc in deltas {
            let Some(tc_obj) = tc.as_object() else {
                continue;
            };
            let Some(idx) = self.resolve_tool_call_index(tc_obj) else {
                continue;
            };
            let entry = self.tool_calls.entry(idx).or_default();
            if let Some(id) = tc_obj.get("id").and_then(Json::as_str)
                && !id.is_empty()
                && entry.id.is_empty()
            {
                id.clone_into(&mut entry.id);
            }
            if let Some(func) = tc_obj.get("function").and_then(Json::as_object) {
                if let Some(name) = func.get("name").and_then(Json::as_str)
                    && !name.is_empty()
                {
                    entry.name.push_str(name);
                }
                if let Some(args) = func.get("arguments").and_then(Json::as_str) {
                    entry.arguments.push_str(args);
                }
            }
        }
    }
}

fn classify_chat_error(err_val: &Json, fallback: &str) -> Failure {
    let err_type = err_val.get("type").and_then(Json::as_str);
    let err_code = err_val.get("code").and_then(Json::as_str);
    let err_msg = err_val
        .get("message")
        .and_then(Json::as_str)
        .or_else(|| err_val.as_str())
        .unwrap_or(fallback);
    classify_error_payload(err_type, err_code, err_msg)
}

impl Decoder for ChatDecoder {
    fn event(&mut self, event: Option<&str>, data: &str) -> Result<Option<String>, Failure> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed == "[DONE]" {
            self.saw_done = true;
            return Ok(None);
        }
        let v: Json = serde_json::from_str(trimmed)
            .map_err(|err| Failure::Fault(Fault::Fatal(format!("invalid Chat SSE JSON: {err}"))))?;

        if event == Some("error") {
            let err_val = v.get("error").unwrap_or(&v);
            return Err(classify_chat_error(err_val, trimmed));
        }
        if let Some(err_val) = v.get("error")
            && !err_val.is_null()
        {
            return Err(classify_chat_error(err_val, trimmed));
        }

        if let Some(usage) = v.get("usage")
            && usage.is_object()
        {
            self.update_usage(usage);
        }

        let Some(choice) = v
            .get("choices")
            .and_then(Json::as_array)
            .and_then(|arr| arr.first())
        else {
            return Ok(None);
        };

        if let Some(reason) = choice
            .get("finish_reason")
            .and_then(Json::as_str)
            .filter(|s| !s.is_empty())
        {
            self.finish_reason = Some(reason.to_owned());
        }

        let Some(delta) = choice.get("delta").and_then(Json::as_object) else {
            return Ok(None);
        };

        let mut emitted = None;
        if let Some(chunk) = delta.get("content").and_then(Json::as_str)
            && !chunk.is_empty()
        {
            self.content.push_str(chunk);
            emitted = Some(chunk.to_owned());
        }
        if let Some(chunk) = delta.get("refusal").and_then(Json::as_str)
            && !chunk.is_empty()
        {
            self.refusal.push_str(chunk);
        }
        if let Some(chunk) = delta.get("reasoning_content").and_then(Json::as_str)
            && !chunk.is_empty()
        {
            self.reasoning_content.push_str(chunk);
        }
        if let Some(deltas) = delta.get("tool_calls").and_then(Json::as_array) {
            self.merge_tool_call_deltas(deltas);
        }

        Ok(emitted)
    }

    fn finish(self: Box<Self>) -> Result<Reply, Failure> {
        if !self.saw_done && self.finish_reason.is_none() {
            return Err(Failure::Retry { after_ms: None });
        }

        let mut calls = Vec::with_capacity(self.tool_calls.len());
        let mut wire_tool_calls = Vec::with_capacity(self.tool_calls.len());

        for (_, tc) in self.tool_calls {
            calls.push(parse_bash_call(tc.id.clone(), &tc.name, &tc.arguments));
            wire_tool_calls.push(json!({
                "id": tc.id,
                "type": "function",
                "function": {
                    "name": tc.name,
                    "arguments": tc.arguments,
                }
            }));
        }

        let has_assistant_payload = !self.content.is_empty()
            || !wire_tool_calls.is_empty()
            || !self.refusal.is_empty()
            || !self.reasoning_content.is_empty();

        let items = if has_assistant_payload {
            let mut msg = Map::new();
            msg.insert("role".to_owned(), Json::String("assistant".to_owned()));
            if self.content.is_empty() && !wire_tool_calls.is_empty() {
                msg.insert("content".to_owned(), Json::Null);
            } else {
                msg.insert("content".to_owned(), Json::String(self.content.clone()));
            }
            if !self.refusal.is_empty() {
                msg.insert("refusal".to_owned(), Json::String(self.refusal.clone()));
            }
            if !self.reasoning_content.is_empty() {
                msg.insert(
                    "reasoning_content".to_owned(),
                    Json::String(self.reasoning_content.clone()),
                );
            }
            if !wire_tool_calls.is_empty() {
                msg.insert("tool_calls".to_owned(), Json::Array(wire_tool_calls));
            }
            vec![Json::Object(msg)]
        } else {
            Vec::new()
        };

        let finish = match self.finish_reason.as_deref() {
            Some("length") => Finish::Truncated,
            Some("content_filter") => Finish::Refused(if self.refusal.is_empty() {
                "content filtered".to_owned()
            } else {
                self.refusal
            }),
            _ if !self.refusal.is_empty() => Finish::Refused(self.refusal),
            _ => Finish::Complete,
        };

        Ok(Reply {
            items,
            text: self.content,
            calls,
            finish,
            usage: self.usage,
        })
    }
}
