/*!
 * Integration tests for `ResponsesFormat`: stateless `/responses` request layout
 * (`"strict": false`, unencrypted `reasoning` filtering, protected keys), SSE
 * decoding (`added`/`done` merging, sparse/negative indices, `incomplete`,
 * `refusal`, `failed`, top-level `error`), HTTP failures, and loopback `Transport`.
 */
use kalita_core::{
    Call, Fault, Finish, Json, RunStatus, Session, VERSION, Wire,
    ports::{Cancel, Live, Model, Request},
};
use kalita_provider::{
    DEFAULT_SYSTEM_PROMPT, Endpoint, Failure, Format, ResponsesFormat, Transport, TransportConfig,
    bash_tool_schema, format_by_name,
};
use serde_json::json;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, atomic::AtomicBool},
    thread,
    time::Duration,
};

fn read_http_request(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let (mut raw, mut buf, mut head_end, mut content_len) = (Vec::new(), [0u8; 4096], None, 0usize);
    while let Ok(n) = stream.read(&mut buf) {
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if head_end.is_none()
            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
        {
            head_end = Some(pos + 4);
            for line in String::from_utf8_lossy(&raw[..pos + 4]).lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if head_end.is_some_and(|e| raw.len() >= e + content_len) {
            break;
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

fn responses_session() -> Session {
    Session {
        version: VERSION,
        format: "responses".to_owned(),
        model: "gpt-5".to_owned(),
        root: "/tmp/proj".to_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    }
}

fn responses_endpoint(base_url: String) -> Endpoint {
    Endpoint {
        format: Arc::new(ResponsesFormat),
        base_url,
        model: "gpt-5".to_owned(),
        key_env: None,
        window: 200_000,
        headers: Vec::new(),
        extra: json!({}),
        price: None,
        cache_ttl_s: 300,
    }
}

#[test]
fn builds_request_with_strict_false_protected_keys_and_reasoning_filter() {
    let fmt = ResponsesFormat;
    assert_eq!(fmt.name(), "responses");
    assert_eq!(format_by_name("responses").unwrap().name(), "responses");

    let user_msg = fmt.user("inspect repo");
    assert_eq!(fmt.note("meter"), fmt.user("meter"));
    let call = Call {
        id: "call_42".to_owned(),
        command: Ok("git status".to_owned()),
        timeout_s: None,
        label: None,
    };
    assert_eq!(
        fmt.result(&call, RunStatus::Ok, "clean"),
        json!({ "type": "function_call_output", "call_id": "call_42", "output": "clean" })
    );

    let mut ep = responses_endpoint("https://api.openai.com/v1".to_owned());
    ep.extra = json!({
        "reasoning": { "effort": "high" },
        "max_output_tokens": 4096,
        "model": "hijacked",
        "stream": false,
        "store": true,
        "instructions": "hijacked",
        "tools": [],
        "input": []
    });
    let session = responses_session();
    let ctx = vec![
        user_msg.clone(),
        json!({ "type": "reasoning", "id": "rs_unenc", "summary": [] }),
        json!({ "type": "reasoning", "id": "rs_empty", "encrypted_content": "" }),
        json!({ "type": "reasoning", "id": "rs_enc", "encrypted_content": "enc_keep" }),
    ];
    let http = fmt.http(
        &ep,
        Some("sk-openai-1"),
        &Request {
            session: &session,
            context: &ctx,
            edited: false,
        },
    );

    assert_eq!(http.path, "/responses");
    assert_eq!(
        http.headers,
        vec![("authorization".to_owned(), "Bearer sk-openai-1".to_owned())]
    );
    assert_eq!(http.body["model"], "gpt-5");
    assert_eq!(http.body["stream"], true);
    assert_eq!(http.body["store"], false);
    assert_eq!(http.body["instructions"], DEFAULT_SYSTEM_PROMPT);
    assert_eq!(http.body["tools"][0]["type"], "function");
    assert_eq!(http.body["tools"][0]["name"], "bash");
    assert_eq!(http.body["tools"][0]["strict"], false);
    assert!(session.tool.get("strict").is_none());
    assert_eq!(http.body["reasoning"]["effort"], "high");
    assert_eq!(http.body["max_output_tokens"], 4096);

    let input = http.body["input"].as_array().unwrap();
    assert_eq!(input.len(), 2);
    assert_eq!(input[0], user_msg);
    assert_eq!(input[1]["id"], "rs_enc");
    assert_eq!(ctx.len(), 4);
}

#[test]
fn decodes_reasoning_message_function_call_and_usage_in_order() {
    let mut dec = ResponsesFormat.decoder();
    let events = [
        r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"thinking"}],"encrypted_content":"enc_xyz"}}"#,
        r#"{"type":"response.output_text.delta","output_index":1,"delta":"Running "}"#,
        r#"{"type":"response.output_text.delta","output_index":1,"delta":"tests."}"#,
        r#"{"type":"response.output_item.done","output_index":1,"item":{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"Running tests."}]}}"#,
        r#"{"type":"response.output_item.done","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_bash_1","name":"bash","arguments":"{\"command\":\"cargo test\",\"timeout_s\":30,\"label\":\"tests\"}"}}"#,
        r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1200,"input_tokens_details":{"cached_tokens":900},"output_tokens":80,"total_tokens":1280}}}"#,
    ];

    let mut live = Vec::new();
    for ev in events {
        if let Some(chunk) = dec.event(None, ev).unwrap() {
            live.push(chunk);
        }
    }
    assert_eq!(dec.event(None, "[DONE]").unwrap(), None);
    assert_eq!(live, vec!["Running ", "tests."]);

    let reply = dec.finish().unwrap();
    assert_eq!(reply.text, "Running tests.");
    assert_eq!(reply.finish, Finish::Complete);
    assert_eq!(reply.items.len(), 3);
    assert_eq!(reply.items[0]["encrypted_content"], "enc_xyz");
    assert_eq!(reply.calls[0].id, "call_bash_1");
    assert_eq!(reply.calls[0].command, Ok("cargo test".to_owned()));
    assert_eq!(reply.calls[0].timeout_s, Some(30));
    assert_eq!(reply.calls[0].label.as_deref(), Some("tests"));
    assert_eq!(reply.usage.input, 1200);
    assert_eq!(reply.usage.cached, 900);
    assert_eq!(reply.usage.output, 80);
    assert_eq!(reply.usage.context, 1280);
}

#[test]
fn merges_added_and_done_items_without_sparse_duplicates_or_bad_indices() {
    let fmt = ResponsesFormat;

    // Mixed done + partial added item with incremental function_call_arguments.delta,
    // missing output_index on delta ignored, non-object item ignored, sparse huge & negative indices.
    let mut dec = fmt.decoder();
    for ev in [
        r#"{"type":"response.output_item.added","output_index":-1,"item":{"type":"message","role":"assistant","content":[]}}"#,
        r#"{"type":"response.output_item.added","output_index":0,"item":"not-an-object"}"#,
        r#"{"type":"response.output_item.added","output_index":10,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"draft"}]}}"#,
        r#"{"type":"response.output_item.done","output_index":10,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"final"}]}}"#,
        r#"{"type":"response.output_item.added","output_index":1000000000,"item":{"type":"function_call","call_id":"c_inc","name":"bash","arguments":""}}"#,
        r#"{"type":"response.function_call_arguments.delta","delta":"ignored-no-index"}"#,
        r#"{"type":"response.function_call_arguments.delta","output_index":1000000000,"delta":"{\"command\":"}"#,
        r#"{"type":"response.function_call_arguments.delta","output_index":1000000000,"delta":"\"echo ok\"}"}"#,
        r#"{"type":"response.output_item.done","output_index":18446744073709551615,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"!"}]}}"#,
        // response.output must NOT duplicate items when done_items already has sparse keys.
        r#"{"type":"response.completed","response":{"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"final"}]}]}}"#,
    ] {
        dec.event(None, ev).unwrap();
    }
    let reply = dec.finish().unwrap();
    assert_eq!(reply.items.len(), 3);
    assert_eq!(reply.text, "final!");
    assert_eq!(reply.calls.len(), 1);
    assert_eq!(reply.calls[0].id, "c_inc");
    assert_eq!(reply.calls[0].command, Ok("echo ok".to_owned()));

    // Malformed SSE JSON -> Fatal.
    let mut bad = fmt.decoder();
    assert!(matches!(
        bad.event(None, "{broken"),
        Err(Failure::Fault(Fault::Fatal(_)))
    ));
}

#[test]
fn handles_incomplete_and_refusal_variants() {
    let fmt = ResponsesFormat;

    let mut dec_trunc = fmt.decoder();
    dec_trunc
        .event(
            None,
            &json!({
                "type": "response.incomplete",
                "response": {
                    "incomplete_details": { "reason": "max_output_tokens" },
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "partial" }]
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();
    let r_trunc = dec_trunc.finish().unwrap();
    assert_eq!(r_trunc.finish, Finish::Truncated);
    assert_eq!(r_trunc.text, "partial");

    let mut dec_filter = fmt.decoder();
    dec_filter
        .event(
            None,
            r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#,
        )
        .unwrap();
    assert_eq!(
        dec_filter.finish().unwrap().finish,
        Finish::Refused("content filtered".to_owned())
    );

    // Refusal part inside output_item.done -> Finish::Refused.
    let mut dec_part_ref = fmt.decoder();
    dec_part_ref
        .event(
            None,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"disallowed action"}]}}"#,
        )
        .unwrap();
    dec_part_ref
        .event(None, r#"{"type":"response.completed","response":{}}"#)
        .unwrap();
    assert_eq!(
        dec_part_ref.finish().unwrap().finish,
        Finish::Refused("disallowed action".to_owned())
    );
}

#[test]
fn incomplete_mid_message_materializes_streamed_text_and_refusal_into_items() {
    let fmt = ResponsesFormat;

    // Completed reasoning at index 0 + incomplete message at index 1 (no output_item.done).
    let mut dec = fmt.decoder();
    for ev in [
        r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"rs_0","type":"reasoning","encrypted_content":"enc_0"}}"#,
        r#"{"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}"#,
        r#"{"type":"response.output_text.delta","output_index":1,"delta":"Partial "}"#,
        r#"{"type":"response.output_text.delta","output_index":1,"delta":"answer"}"#,
        r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
    ] {
        dec.event(None, ev).unwrap();
    }
    let reply = dec.finish().unwrap();
    assert_eq!(reply.finish, Finish::Truncated);
    assert_eq!(reply.text, "Partial answer");
    assert_eq!(reply.items.len(), 2);
    assert_eq!(reply.items[0]["type"], "reasoning");
    assert_eq!(reply.items[0]["encrypted_content"], "enc_0");
    assert_eq!(reply.items[1]["type"], "message");
    assert_eq!(
        reply.items[1]["content"],
        json!([{ "type": "output_text", "text": "Partial answer" }])
    );

    // Refusal delta on an unfinished message is materialized into content as a refusal part.
    let mut dec_ref = fmt.decoder();
    for ev in [
        r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"rs_0","type":"reasoning","encrypted_content":"enc_0"}}"#,
        r#"{"type":"response.output_item.added","output_index":1,"item":{"id":"msg_ref","type":"message","role":"assistant","content":[]}}"#,
        r#"{"type":"response.refusal.delta","output_index":1,"delta":"Cannot "}"#,
        r#"{"type":"response.refusal.delta","output_index":1,"delta":"comply"}"#,
        r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#,
    ] {
        dec_ref.event(None, ev).unwrap();
    }
    let ref_reply = dec_ref.finish().unwrap();
    assert_eq!(
        ref_reply.finish,
        Finish::Refused("Cannot comply".to_owned())
    );
    assert_eq!(ref_reply.items.len(), 2);
    assert_eq!(
        ref_reply.items[1]["content"],
        json!([{ "type": "refusal", "refusal": "Cannot comply" }])
    );
}

#[test]
fn handles_invalid_args_failed_top_level_error_eof_and_http_errors() {
    let fmt = ResponsesFormat;

    let mut dec_bad = fmt.decoder();
    dec_bad
        .event(
            None,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c_bad","name":"bash","arguments":"{\"command\":\"ls\",\"timeout_s\":0}"}}"#,
        )
        .unwrap();
    dec_bad
        .event(None, r#"{"type":"response.completed","response":{}}"#)
        .unwrap();
    assert!(
        dec_bad.finish().unwrap().calls[0]
            .command
            .as_ref()
            .unwrap_err()
            .contains("timeout_s")
    );

    let mut dec_fail = fmt.decoder();
    assert_eq!(
        dec_fail.event(
            None,
            r#"{"type":"response.failed","response":{"error":{"code":"context_length_exceeded","message":"too long"}}}"#
        ),
        Err(Failure::Fault(Fault::Overflow))
    );
    let mut dec_tpm = fmt.decoder();
    assert_eq!(
        dec_tpm.event(
            None,
            r#"{"type":"error","error":{"code":"rate_limit_exceeded","message":"Request too large for gpt-5 on tokens per min (TPM)"}}"#
        ),
        Err(Failure::Retry { after_ms: None })
    );

    let mut dec_eof = fmt.decoder();
    dec_eof
        .event(
            None,
            r#"{"type":"response.output_text.delta","delta":"hi"}"#,
        )
        .unwrap();
    assert_eq!(
        dec_eof.finish().unwrap_err(),
        Failure::Retry { after_ms: None }
    );

    assert_eq!(
        fmt.failure(
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"exceeds"}}"#
        ),
        Failure::Fault(Fault::Overflow)
    );
    assert_eq!(
        fmt.failure(
            400,
            r#"{"error":{"type":"invalid_request_error","message":"bad input"}}"#
        ),
        Failure::Fault(Fault::Rejected("bad input".to_owned()))
    );
    assert_eq!(
        fmt.failure(413, "payload too large"),
        Failure::Fault(Fault::Overflow)
    );
    assert_eq!(
        fmt.failure(429, "slow down"),
        Failure::Retry { after_ms: None }
    );
    assert!(matches!(
        fmt.failure(401, "unauth"),
        Failure::Fault(Fault::Fatal(_))
    ));
}

#[test]
fn end_to_end_transport_streams_responses_sse() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        *captured_srv.lock().unwrap() = read_http_request(&mut stream);
        let sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"All green.\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"All green.\"}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":10,\"total_tokens\":60}}}\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut ep = responses_endpoint(format!("http://{addr}/v1"));
    ep.key_env = Some("OPENAI_KEY".to_owned());
    let cfg = TransportConfig::default().with_key_resolver(Arc::new(|name| {
        (name == "OPENAI_KEY").then(|| "sk-resp-test".to_owned())
    }));
    let transport = Transport::with_config(ep, cfg).unwrap();

    let session = responses_session();
    let ctx = vec![ResponsesFormat.user("status?")];
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);

    let reply = transport
        .ask(
            &Request {
                session: &session,
                context: &ctx,
                edited: false,
            },
            &cancel,
            &move |ev| events_cb.lock().unwrap().push(ev),
        )
        .unwrap();
    srv.join().unwrap();

    assert_eq!(reply.text, "All green.");
    assert_eq!(reply.usage.context, 60);
    assert_eq!(
        *events.lock().unwrap(),
        vec![Live::Text("All green.".to_owned())]
    );

    let raw_req = captured.lock().unwrap();
    assert!(raw_req.starts_with("POST /v1/responses HTTP/1.1\r\n"));
    let lower = raw_req.to_ascii_lowercase();
    assert!(lower.contains("authorization: bearer sk-resp-test\r\n"));
    let parsed_body: Json =
        serde_json::from_str(raw_req.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(parsed_body["tools"][0]["strict"], false);
}
