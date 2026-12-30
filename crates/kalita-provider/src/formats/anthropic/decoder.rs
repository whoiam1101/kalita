/*!
 * Streaming SSE decoder for Anthropic Messages (`/messages`): verbatim
 * `thinking`/`signature`/`redacted_thinking`/unknown block preservation,
 * tool-use argument assembly, empty-text omission, and total-input `Usage`.
 */
use crate::{
    contract::{Decoder, Failure},
    formats::common::{classify_error_payload, parse_bash_call_value, parse_optional_index},
};
use kalita_core::{Call, Fault, Finish, Json, Reply, Usage};
use serde_json::{Map, json};
use std::collections::{BTreeMap, btree_map::Entry};

fn str_field(obj: &Json, key: &str) -> String {
    obj.get(key).and_then(Json::as_str).unwrap_or("").to_owned()
}

enum AnthropicBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        initial_input: Option<Json>,
        input_json: String,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    Raw(Json),
}

#[derive(Default)]
pub(super) struct AnthropicDecoder {
    blocks: BTreeMap<u64, AnthropicBlock>,
    stop_reason: Option<String>,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    output_tokens: u64,
    stopped: bool,
}

impl AnthropicDecoder {
    fn update_usage(&mut self, usage: &Json) {
        if let Some(n) = usage.get("input_tokens").and_then(Json::as_u64) {
            self.input_tokens = n;
        }
        if let Some(n) = usage.get("cache_read_input_tokens").and_then(Json::as_u64) {
            self.cache_read_tokens = n;
        }
        if let Some(n) = usage
            .get("cache_creation_input_tokens")
            .and_then(Json::as_u64)
        {
            self.cache_creation_tokens = n;
        }
        if let Some(n) = usage.get("output_tokens").and_then(Json::as_u64) {
            self.output_tokens = n;
        }
    }

    fn handle_block_start(&mut self, v: &Json) -> Option<String> {
        let index = parse_optional_index(v.get("index"), &self.blocks)?;
        let block = v.get("content_block").filter(|b| b.is_object())?;
        match block.get("type").and_then(Json::as_str) {
            Some("text") => {
                let initial = str_field(block, "text");
                let emitted = (!initial.is_empty()).then(|| initial.clone());
                self.blocks
                    .insert(index, AnthropicBlock::Text { text: initial });
                emitted
            }
            Some("tool_use") => {
                let initial_input = block
                    .get("input")
                    .filter(|val| val.as_object().is_some_and(|m| !m.is_empty()))
                    .cloned();
                self.blocks.insert(
                    index,
                    AnthropicBlock::ToolUse {
                        id: str_field(block, "id"),
                        name: str_field(block, "name"),
                        initial_input,
                        input_json: String::new(),
                    },
                );
                None
            }
            Some("thinking") => {
                self.blocks.insert(
                    index,
                    AnthropicBlock::Thinking {
                        thinking: str_field(block, "thinking"),
                        signature: str_field(block, "signature"),
                    },
                );
                None
            }
            _ => {
                self.blocks
                    .insert(index, AnthropicBlock::Raw(block.clone()));
                None
            }
        }
    }

    fn handle_block_delta(&mut self, v: &Json) -> Option<String> {
        let index = v.get("index").and_then(Json::as_u64)?;
        let delta = v.get("delta")?;
        match delta.get("type").and_then(Json::as_str)? {
            "text_delta" => {
                let chunk = delta.get("text").and_then(Json::as_str)?;
                match self.blocks.entry(index) {
                    Entry::Occupied(mut occ) => {
                        let AnthropicBlock::Text { text } = occ.get_mut() else {
                            return None;
                        };
                        text.push_str(chunk);
                    }
                    Entry::Vacant(vac) => {
                        vac.insert(AnthropicBlock::Text {
                            text: chunk.to_owned(),
                        });
                    }
                }
                (!chunk.is_empty()).then(|| chunk.to_owned())
            }
            "input_json_delta" => {
                let partial = delta.get("partial_json").and_then(Json::as_str)?;
                if let Some(AnthropicBlock::ToolUse { input_json, .. }) =
                    self.blocks.get_mut(&index)
                {
                    input_json.push_str(partial);
                }
                None
            }
            "thinking_delta" => {
                let chunk = delta.get("thinking").and_then(Json::as_str)?;
                if let Some(AnthropicBlock::Thinking { thinking, .. }) = self.blocks.get_mut(&index)
                {
                    thinking.push_str(chunk);
                }
                None
            }
            "signature_delta" => {
                let chunk = delta.get("signature").and_then(Json::as_str)?;
                if let Some(AnthropicBlock::Thinking { signature, .. }) =
                    self.blocks.get_mut(&index)
                {
                    signature.push_str(chunk);
                }
                None
            }
            _ => None,
        }
    }
}

impl Decoder for AnthropicDecoder {
    fn event(&mut self, event: Option<&str>, data: &str) -> Result<Option<String>, Failure> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let v: Json = serde_json::from_str(trimmed).map_err(|err| {
            Failure::Fault(Fault::Fatal(format!("invalid Anthropic SSE JSON: {err}")))
        })?;
        match v.get("type").and_then(Json::as_str).or(event) {
            Some("message_start") => {
                if let Some(usage) = v.get("message").and_then(|m| m.get("usage")) {
                    self.update_usage(usage);
                }
                Ok(None)
            }
            Some("content_block_start") => Ok(self.handle_block_start(&v)),
            Some("content_block_delta") => Ok(self.handle_block_delta(&v)),
            Some("message_delta") => {
                if let Some(reason) = v
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Json::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(usage) = v.get("usage") {
                    self.update_usage(usage);
                }
                Ok(None)
            }
            Some("message_stop") => {
                self.stopped = true;
                Ok(None)
            }
            Some("error") => {
                let err_obj = v.get("error").unwrap_or(&v);
                let err_type = err_obj.get("type").and_then(Json::as_str);
                let err_code = err_obj.get("code").and_then(Json::as_str);
                let err_msg = err_obj
                    .get("message")
                    .and_then(Json::as_str)
                    .or_else(|| err_obj.as_str())
                    .unwrap_or(trimmed);
                Err(classify_error_payload(err_type, err_code, err_msg))
            }
            _ => Ok(None),
        }
    }

    fn finish(self: Box<Self>) -> Result<Reply, Failure> {
        if !self.stopped {
            return Err(Failure::Retry { after_ms: None });
        }

        let mut content_blocks = Vec::with_capacity(self.blocks.len());
        let mut calls = Vec::new();
        let mut reply_text = String::new();

        for (_, block) in self.blocks {
            match block {
                AnthropicBlock::Text { text } => {
                    if !text.is_empty() {
                        reply_text.push_str(&text);
                        content_blocks.push(json!({ "type": "text", "text": text }));
                    }
                }
                AnthropicBlock::ToolUse {
                    id,
                    name,
                    initial_input,
                    input_json,
                } => {
                    let (input, call) = finalize_tool_use(&id, &name, initial_input, &input_json);
                    calls.push(call);
                    content_blocks.push(
                        json!({ "type": "tool_use", "id": id, "name": name, "input": input }),
                    );
                }
                AnthropicBlock::Thinking {
                    thinking,
                    signature,
                } => {
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Json::String("thinking".to_owned()));
                    obj.insert("thinking".to_owned(), Json::String(thinking));
                    if !signature.is_empty() {
                        obj.insert("signature".to_owned(), Json::String(signature));
                    }
                    content_blocks.push(Json::Object(obj));
                }
                AnthropicBlock::Raw(raw) => content_blocks.push(raw),
            }
        }

        let items = if content_blocks.is_empty() {
            Vec::new()
        } else {
            vec![json!({ "role": "assistant", "content": content_blocks })]
        };
        let finish = match self.stop_reason.as_deref() {
            Some("max_tokens") => Finish::Truncated,
            Some("model_context_window_exceeded") => Finish::ContextFull,
            Some("refusal") => Finish::Refused(if reply_text.trim().is_empty() {
                "model refused request".to_owned()
            } else {
                reply_text.clone()
            }),
            _ => Finish::Complete,
        };
        let total_input = self
            .input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_creation_tokens);
        let usage = Usage {
            context: total_input.saturating_add(self.output_tokens),
            input: total_input,
            cached: self.cache_read_tokens,
            cache_write: self.cache_creation_tokens,
            output: self.output_tokens,
            cost: None,
        };
        Ok(Reply {
            items,
            text: reply_text,
            calls,
            finish,
            usage,
        })
    }
}

fn finalize_tool_use(
    id: &str,
    name: &str,
    initial_input: Option<Json>,
    input_json: &str,
) -> (Json, Call) {
    if !input_json.is_empty() {
        match serde_json::from_str::<Json>(input_json) {
            Ok(parsed) => {
                let call = parse_bash_call_value(id.to_owned(), name, &parsed);
                let wire_input = if parsed.is_object() {
                    parsed
                } else {
                    json!({})
                };
                (wire_input, call)
            }
            Err(err) => (
                json!({}),
                Call {
                    id: id.to_owned(),
                    command: Err(format!("invalid bash arguments JSON: {err}")),
                    timeout_s: None,
                    label: None,
                },
            ),
        }
    } else if let Some(init) = initial_input {
        let call = parse_bash_call_value(id.to_owned(), name, &init);
        (init, call)
    } else {
        let empty = json!({});
        let call = parse_bash_call_value(id.to_owned(), name, &empty);
        (empty, call)
    }
}
