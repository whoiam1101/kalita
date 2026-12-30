/*!
 * `OpenAI` Responses API format adapter (`/responses`): stateless (`store: false`)
 * requests with `"strict": false` tool schema and unencrypted reasoning filtering,
 * verbatim output item preservation, streaming deltas, and usage accounting.
 */
use crate::{
    contract::{Decoder, Endpoint, Failure, Format, Http},
    formats::{
        common::{
            classify_error_payload, classify_http_failure, merge_extra, parse_bash_call,
            parse_optional_index, tool_fields,
        },
        portable::convert_to_responses,
    },
};
use kalita_core::{Call, Fault, Finish, Json, Reply, RunStatus, Usage, Wire, ports::Request};
use serde_json::{Map, json};
use std::collections::BTreeMap;

const PROTECTED_KEYS: &[&str] = &["model", "stream", "store", "instructions", "tools", "input"];

/// `OpenAI` Responses API adapter (`/responses`).
#[derive(Clone, Copy, Debug, Default)]
pub struct ResponsesFormat;

impl Wire for ResponsesFormat {
    fn result(&self, call: &Call, _status: RunStatus, text: &str) -> Json {
        json!({
            "type": "function_call_output",
            "call_id": call.id,
            "output": text,
        })
    }

    fn note(&self, text: &str) -> Json {
        self.user(text)
    }
}

impl Format for ResponsesFormat {
    fn name(&self) -> &'static str {
        "responses"
    }

    fn user(&self, text: &str) -> Json {
        json!({
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": text,
            }]
        })
    }

    fn http(&self, endpoint: &Endpoint, key: Option<&str>, request: &Request<'_>) -> Http {
        let mut headers = Vec::new();
        if let Some(api_key) = key {
            headers.push(("authorization".to_owned(), format!("Bearer {api_key}")));
        }

        let (tool_name, tool_desc, parameters) = tool_fields(&request.session.tool);

        let mut body = Map::new();
        body.insert("model".to_owned(), Json::String(endpoint.model.clone()));
        body.insert("stream".to_owned(), Json::Bool(true));
        body.insert("store".to_owned(), Json::Bool(false));
        body.insert(
            "instructions".to_owned(),
            Json::String(request.session.system.clone()),
        );
        body.insert(
            "tools".to_owned(),
            json!([{
                "type": "function",
                "name": tool_name,
                "description": tool_desc,
                "parameters": parameters,
                "strict": false,
            }]),
        );
        body.insert(
            "input".to_owned(),
            Json::Array(prepare_input(request.context)),
        );
        merge_extra(&mut body, &endpoint.extra, PROTECTED_KEYS);

        Http {
            path: "/responses".to_owned(),
            headers,
            body: Json::Object(body),
        }
    }

    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(ResponsesDecoder::default())
    }

    fn failure(&self, status: u16, body: &str) -> Failure {
        classify_http_failure(status, body)
    }

    fn portable(&self, context: &[Json]) -> Vec<Json> {
        convert_to_responses(context)
    }
}

/// Filter out `reasoning` items that lack non-empty `encrypted_content` when
/// sending stateless (`store: false`) requests, without mutating `context`.
fn prepare_input(context: &[Json]) -> Vec<Json> {
    context
        .iter()
        .filter(|item| !is_unencrypted_reasoning(item))
        .cloned()
        .collect()
}

fn is_unencrypted_reasoning(item: &Json) -> bool {
    item.get("type").and_then(Json::as_str) == Some("reasoning")
        && item
            .get("encrypted_content")
            .and_then(Json::as_str)
            .is_none_or(str::is_empty)
}

#[derive(Default)]
struct ResponsesDecoder {
    added_items: BTreeMap<u64, Json>,
    done_items: BTreeMap<u64, Json>,
    fn_arg_deltas: BTreeMap<u64, String>,
    text_deltas: BTreeMap<u64, String>,
    refusal_deltas: BTreeMap<u64, String>,
    streamed_text: String,
    streamed_refusal: String,
    completed: bool,
    incomplete: bool,
    incomplete_reason: Option<String>,
    usage: Usage,
}

impl ResponsesDecoder {
    fn update_usage(&mut self, usage: &Json) {
        let input = usage
            .get("input_tokens")
            .and_then(Json::as_u64)
            .unwrap_or(self.usage.input);
        let cached = usage
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Json::as_u64)
            .unwrap_or(self.usage.cached);
        let output = usage
            .get("output_tokens")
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

    fn backfill_output(&mut self, response: &Json) {
        if !self.done_items.is_empty() {
            return;
        }
        let Some(output) = response.get("output").and_then(Json::as_array) else {
            return;
        };
        let objects: Vec<Json> = output.iter().filter(|i| i.is_object()).cloned().collect();
        if objects.is_empty() {
            return;
        }
        // `response.output` is the complete final list when no `output_item.done` arrived.
        self.added_items.clear();
        for (idx, item) in objects.into_iter().enumerate() {
            self.done_items.insert(idx as u64, item);
        }
    }

    fn collect_items(mut self) -> (Vec<Json>, String, String, bool, Option<String>, Usage) {
        let mut merged: BTreeMap<u64, Json> = self
            .added_items
            .into_iter()
            .map(|(idx, mut item)| {
                match item.get("type").and_then(Json::as_str) {
                    Some("function_call") => {
                        if let Some(args) = self.fn_arg_deltas.remove(&idx)
                            && let Some(obj) = item.as_object_mut()
                        {
                            let mut combined = obj
                                .get("arguments")
                                .and_then(Json::as_str)
                                .unwrap_or("")
                                .to_owned();
                            combined.push_str(&args);
                            obj.insert("arguments".to_owned(), Json::String(combined));
                        }
                    }
                    Some("message") => {
                        let text = self.text_deltas.remove(&idx).filter(|s| !s.is_empty());
                        let refusal = self.refusal_deltas.remove(&idx).filter(|s| !s.is_empty());
                        if let Some(obj) = item.as_object_mut()
                            && obj
                                .get("content")
                                .and_then(Json::as_array)
                                .is_none_or(Vec::is_empty)
                        {
                            let mut parts = Vec::new();
                            if let Some(t) = text {
                                parts.push(json!({ "type": "output_text", "text": t }));
                            }
                            if let Some(r) = refusal {
                                parts.push(json!({ "type": "refusal", "refusal": r }));
                            }
                            if !parts.is_empty() {
                                obj.insert("content".to_owned(), Json::Array(parts));
                            }
                        }
                    }
                    _ => {}
                }
                (idx, item)
            })
            .collect();
        merged.extend(self.done_items);
        let items = merged.into_values().collect();
        (
            items,
            self.streamed_text,
            self.streamed_refusal,
            self.incomplete,
            self.incomplete_reason,
            self.usage,
        )
    }
}

impl Decoder for ResponsesDecoder {
    fn event(&mut self, event: Option<&str>, data: &str) -> Result<Option<String>, Failure> {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(None);
        }
        let v: Json = serde_json::from_str(trimmed).map_err(|err| {
            Failure::Fault(Fault::Fatal(format!("invalid Responses SSE JSON: {err}")))
        })?;
        let kind = v.get("type").and_then(Json::as_str).or(event);
        match kind {
            Some("response.output_item.added") => {
                if let Some(item) = v.get("item").filter(|val| val.is_object())
                    && let Some(idx) =
                        parse_optional_index(v.get("output_index"), &self.added_items)
                {
                    self.added_items.insert(idx, item.clone());
                }
                Ok(None)
            }
            Some("response.output_text.delta") => {
                let Some(delta) = v.get("delta").and_then(Json::as_str) else {
                    return Ok(None);
                };
                if let Some(idx) = v.get("output_index").and_then(Json::as_u64) {
                    self.text_deltas.entry(idx).or_default().push_str(delta);
                }
                self.streamed_text.push_str(delta);
                Ok((!delta.is_empty()).then(|| delta.to_owned()))
            }
            Some("response.function_call_arguments.delta") => {
                if let Some(delta) = v.get("delta").and_then(Json::as_str)
                    && let Some(idx) = v.get("output_index").and_then(Json::as_u64)
                {
                    self.fn_arg_deltas.entry(idx).or_default().push_str(delta);
                }
                Ok(None)
            }
            Some("response.refusal.delta") => {
                if let Some(delta) = v.get("delta").and_then(Json::as_str) {
                    if let Some(idx) = v.get("output_index").and_then(Json::as_u64) {
                        self.refusal_deltas.entry(idx).or_default().push_str(delta);
                    }
                    self.streamed_refusal.push_str(delta);
                }
                Ok(None)
            }
            Some("response.output_item.done") => {
                if let Some(item) = v.get("item").filter(|val| val.is_object())
                    && let Some(idx) = parse_optional_index(v.get("output_index"), &self.done_items)
                {
                    self.done_items.insert(idx, item.clone());
                }
                Ok(None)
            }
            Some("response.completed") => {
                self.completed = true;
                if let Some(resp) = v.get("response") {
                    if let Some(usage) = resp.get("usage") {
                        self.update_usage(usage);
                    }
                    self.backfill_output(resp);
                }
                Ok(None)
            }
            Some("response.incomplete") => {
                self.incomplete = true;
                if let Some(resp) = v.get("response") {
                    if let Some(usage) = resp.get("usage") {
                        self.update_usage(usage);
                    }
                    self.backfill_output(resp);
                    self.incomplete_reason = resp
                        .get("incomplete_details")
                        .and_then(|d| d.get("reason"))
                        .and_then(Json::as_str)
                        .map(str::to_owned);
                }
                Ok(None)
            }
            Some("response.failed") => {
                let err_obj = v
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| v.get("error"))
                    .unwrap_or(&v);
                Err(classify_responses_error(err_obj, trimmed))
            }
            Some("error") => {
                let err_obj = v.get("error").unwrap_or(&v);
                Err(classify_responses_error(err_obj, trimmed))
            }
            _ => Ok(None),
        }
    }

    fn finish(self: Box<Self>) -> Result<Reply, Failure> {
        if !self.completed && !self.incomplete {
            return Err(Failure::Retry { after_ms: None });
        }

        let (items, streamed_text, streamed_refusal, incomplete, incomplete_reason, usage) =
            self.collect_items();
        let mut calls = Vec::new();
        let mut item_text = String::new();
        let mut item_refusal = String::new();

        for item in &items {
            match item.get("type").and_then(Json::as_str) {
                Some("function_call") => {
                    let call_id = item
                        .get("call_id")
                        .and_then(Json::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| item.get("id").and_then(Json::as_str))
                        .unwrap_or("")
                        .to_owned();
                    let name = item.get("name").and_then(Json::as_str).unwrap_or("");
                    let args = item.get("arguments").and_then(Json::as_str).unwrap_or("");
                    calls.push(parse_bash_call(call_id, name, args));
                }
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(Json::as_array) {
                        for part in parts {
                            match part.get("type").and_then(Json::as_str) {
                                Some("output_text") => {
                                    if let Some(t) = part.get("text").and_then(Json::as_str) {
                                        item_text.push_str(t);
                                    }
                                }
                                Some("refusal") => {
                                    if let Some(r) = part
                                        .get("refusal")
                                        .and_then(Json::as_str)
                                        .or_else(|| part.get("text").and_then(Json::as_str))
                                    {
                                        item_refusal.push_str(r);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let text = if item_text.is_empty() {
            streamed_text
        } else {
            item_text
        };
        let refusal = if item_refusal.is_empty() {
            streamed_refusal
        } else {
            item_refusal
        };

        let finish = if incomplete {
            match incomplete_reason.as_deref() {
                Some("content_filter") => Finish::Refused(if refusal.is_empty() {
                    "content filtered".to_owned()
                } else {
                    refusal
                }),
                _ => Finish::Truncated,
            }
        } else if !refusal.is_empty() && calls.is_empty() {
            Finish::Refused(refusal)
        } else {
            Finish::Complete
        };

        Ok(Reply {
            items,
            text,
            calls,
            finish,
            usage,
        })
    }
}

fn classify_responses_error(err_obj: &Json, fallback: &str) -> Failure {
    let err_type = err_obj.get("type").and_then(Json::as_str);
    let err_code = err_obj.get("code").and_then(Json::as_str);
    let err_msg = err_obj
        .get("message")
        .and_then(Json::as_str)
        .or_else(|| err_obj.as_str())
        .unwrap_or(fallback);
    classify_error_payload(err_type, err_code, err_msg)
}
