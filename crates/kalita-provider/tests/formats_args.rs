/*!
 * Negative and boundary integration tests for shared `bash` tool argument
 * parsing, `Session.tool` fallback validation, and untruncated vs bounded
 * HTTP/SSE error classification across all API formats.
 */
use kalita_core::{Fault, Json, Session, VERSION, ports::Request};
use kalita_provider::{
    AnthropicFormat, ChatFormat, Endpoint, Failure, Format, ResponsesFormat, bash_tool_schema,
};
use serde_json::json;
use std::sync::Arc;

fn decode_chat_call(arguments_json: &str) -> Result<kalita_core::Call, Failure> {
    let mut dec = ChatFormat.decoder();
    let payload = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_arg_test",
                    "function": { "name": "bash", "arguments": arguments_json }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    dec.event(None, &payload.to_string())?;
    dec.event(None, "[DONE]")?;
    Ok(dec.finish()?.calls.remove(0))
}

#[test]
fn validates_bash_tool_argument_boundaries_and_rejects_malformed_types() {
    // Explicit nulls for optional timeout_s and label, plus empty label -> None.
    let ok_nulls =
        decode_chat_call(r#"{"command":"echo ok","timeout_s":null,"label":null}"#).unwrap();
    assert_eq!(ok_nulls.command, Ok("echo ok".to_owned()));
    assert_eq!(ok_nulls.timeout_s, None);
    assert_eq!(ok_nulls.label, None);

    let ok_empty_label =
        decode_chat_call(r#"{"command":"echo ok","timeout_s":4294967295,"label":""}"#).unwrap();
    assert_eq!(ok_empty_label.command, Ok("echo ok".to_owned()));
    assert_eq!(ok_empty_label.timeout_s, Some(u32::MAX));
    assert_eq!(ok_empty_label.label, None);

    // Negative / invalid cases must all produce Call.command = Err without panicking.
    for (args, expected_substr) in [
        (r#"["ls"]"#, "JSON object"),
        ("{}", "missing required"),
        (r#"{"command":123}"#, "must be a string"),
        (r#"{"command":"   "}"#, "non-empty"),
        (r#"{"command":"ls","timeout_s":0}"#, "timeout_s"),
        (r#"{"command":"ls","timeout_s":-5}"#, "timeout_s"),
        (r#"{"command":"ls","timeout_s":1.5}"#, "timeout_s"),
        (r#"{"command":"ls","timeout_s":4294967296}"#, "timeout_s"),
        (r#"{"command":"ls","timeout_s":"5"}"#, "timeout_s"),
        (r#"{"command":"ls","label":42}"#, "label"),
        (
            r#"{"command":"ls","unknown_key":true}"#,
            "unknown bash argument",
        ),
    ] {
        let call = decode_chat_call(args).unwrap();
        let err = call
            .command
            .expect_err(&format!("expected error for args {args}"));
        assert!(
            err.contains(expected_substr),
            "expected '{expected_substr}' in '{err}' for args {args}"
        );
    }
}

#[test]
fn tool_fields_falls_back_cleanly_on_minimal_or_non_object_schema() {
    let canonical_params = bash_tool_schema()["parameters"].clone();
    for bad_tool in [
        json!({ "name": "bash" }),
        json!({ "name": "", "parameters": "not-an-object", "input_schema": [1, 2] }),
    ] {
        let session = Session {
            version: VERSION,
            format: "responses".to_owned(),
            model: "gpt-5".to_owned(),
            root: "/tmp/proj".to_owned(),
            system: "sys".to_owned(),
            tool: bad_tool,
            parent: None,
        };
        let ep = Endpoint {
            format: Arc::new(ResponsesFormat),
            base_url: "https://api.openai.com/v1".to_owned(),
            model: "gpt-5".to_owned(),
            key_env: None,
            window: 100_000,
            headers: Vec::new(),
            extra: json!({}),
            price: None,
            cache_ttl_s: 300,
        };
        let req = Request {
            session: &session,
            context: &[],
            edited: false,
        };
        let resp_http = ResponsesFormat.http(&ep, None, &req);
        assert_eq!(resp_http.body["tools"][0]["name"], "bash");
        assert_eq!(resp_http.body["tools"][0]["parameters"], canonical_params);
        let ant_http = AnthropicFormat.http(&ep, None, &req);
        assert_eq!(ant_http.body["tools"][0]["input_schema"], canonical_params);
        let chat_http = ChatFormat.http(&ep, None, &req);
        assert_eq!(
            chat_http.body["tools"][0]["function"]["parameters"],
            canonical_params
        );
    }
}

#[test]
fn detects_overflow_past_240_chars_while_bounding_rejected_diagnostics() {
    let prefix = "x".repeat(260);

    // Overflow phrase past char 240 in JSON message and in raw body must still classify as Overflow.
    let long_overflow_json = json!({
        "error": {
            "type": "invalid_request_error",
            "message": format!("{prefix} prompt is too long for this model")
        }
    })
    .to_string();
    assert_eq!(
        AnthropicFormat.failure(400, &long_overflow_json),
        Failure::Fault(Fault::Overflow)
    );
    let long_overflow_raw = format!("{prefix} maximum context length exceeded");
    assert_eq!(
        ChatFormat.failure(422, &long_overflow_raw),
        Failure::Fault(Fault::Overflow)
    );

    // Non-overflow oversized error body is bounded to <= 240 chars in Fault::Rejected.
    let long_rejected = json!({
        "error": {
            "type": "invalid_request_error",
            "message": "z".repeat(400)
        }
    })
    .to_string();
    let Failure::Fault(Fault::Rejected(msg)) = ResponsesFormat.failure(400, &long_rejected) else {
        panic!("expected Fault::Rejected");
    };
    assert!(msg.chars().count() <= 240);
    assert_eq!(msg.chars().count(), 240);

    // Inline rate_limit_exceeded with TPM "Request too large" retries across all formats.
    let mut dec = ResponsesFormat.decoder();
    assert_eq!(
        dec.event(
            None,
            &Json::from(json!({
                "type": "response.failed",
                "response": {
                    "error": {
                        "code": "rate_limit_exceeded",
                        "message": "Request too large for gpt-5 in organization org-1 on tokens per min (TPM)"
                    }
                }
            }))
            .to_string()
        ),
        Err(Failure::Retry { after_ms: None })
    );
}
