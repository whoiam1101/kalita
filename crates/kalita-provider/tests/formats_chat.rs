/*!
 * Integration tests for `ChatFormat`: `/chat/completions` request layout and
 * protected keys, streamed text, multi-index and missing-index `tool_calls`,
 * sparse/negative indices, `reasoning_content`, `usage`, `event: error`,
 * finish-reason/refusal mapping, HTTP failures, and loopback `Transport`.
 */
use kalita_core::{
    Call, Fault, Finish, Json, RunStatus, Session, VERSION, Wire,
    ports::{Cancel, Live, Model, Request},
};
use kalita_provider::{
    ChatFormat, DEFAULT_SYSTEM_PROMPT, Endpoint, Failure, Format, Transport, TransportConfig,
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

fn chat_session() -> Session {
    Session {
        version: VERSION,
        format: "chat".to_owned(),
        model: "gpt-4o".to_owned(),
        root: "/tmp/proj".to_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    }
}

fn chat_endpoint(base_url: String) -> Endpoint {
    Endpoint {
        format: Arc::new(ChatFormat),
        base_url,
        model: "gpt-4o".to_owned(),
        key_env: None,
        window: 128_000,
        headers: Vec::new(),
        extra: json!({}),
        price: None,
        cache_ttl_s: 300,
    }
}

#[test]
fn builds_chat_request_protects_all_keys_and_formats_wire_items() {
    let fmt = ChatFormat;
    assert_eq!(fmt.name(), "chat");
    assert_eq!(format_by_name("chat").unwrap().name(), "chat");

    let user_msg = fmt.user("check files");
    assert_eq!(
        user_msg,
        json!({ "role": "user", "content": "check files" })
    );
    assert_eq!(
        fmt.note("[harness] ok"),
        json!({ "role": "user", "content": "[harness] ok" })
    );
    let call = Call {
        id: "call_7".to_owned(),
        command: Ok("pwd".to_owned()),
        timeout_s: None,
        label: None,
    };
    assert_eq!(
        fmt.result(&call, RunStatus::Ok, "/tmp/proj"),
        json!({ "role": "tool", "tool_call_id": "call_7", "content": "/tmp/proj" })
    );

    let mut ep = chat_endpoint("https://api.openai.com/v1".to_owned());
    ep.extra = json!({
        "temperature": 0.1,
        "max_tokens": 2048,
        "model": "hijacked",
        "stream": false,
        "stream_options": { "include_usage": false },
        "tools": [],
        "messages": []
    });
    let session = chat_session();
    let ctx = vec![user_msg];
    let http = fmt.http(
        &ep,
        Some("sk-chat-1"),
        &Request {
            session: &session,
            context: &ctx,
            edited: false,
        },
    );

    assert_eq!(http.path, "/chat/completions");
    assert_eq!(
        http.headers,
        vec![("authorization".to_owned(), "Bearer sk-chat-1".to_owned())]
    );
    assert_eq!(http.body["model"], "gpt-4o");
    assert_eq!(http.body["stream"], true);
    assert_eq!(http.body["stream_options"]["include_usage"], true);
    assert_eq!(http.body["temperature"], 0.1);
    assert_eq!(http.body["max_tokens"], 2048);
    assert_eq!(http.body["tools"][0]["type"], "function");
    assert_eq!(http.body["tools"][0]["function"]["name"], "bash");
    let msgs = http.body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2);
    assert_eq!(
        msgs[0],
        json!({ "role": "system", "content": DEFAULT_SYSTEM_PROMPT })
    );
    assert_eq!(msgs[1], json!({ "role": "user", "content": "check files" }));
}

#[test]
fn decodes_streamed_text_multi_index_tool_calls_reasoning_and_usage() {
    let mut dec = ChatFormat.decoder();
    let chunks = [
        r#"{"choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"step 1. "},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"content":"Running ","reasoning_content":"step 2."},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"content":"two commands."},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"tc_2","type":"function","function":{"name":"bash","arguments":"{\"command\":\"echo two\"}"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"tc_1","type":"function","function":{"name":"bash","arguments":"{\"command\":"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"echo one\",\"timeout_s\":5}"}}]},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":600,"prompt_tokens_details":{"cached_tokens":400},"completion_tokens":55,"total_tokens":655}}"#,
    ];

    let mut live = Vec::new();
    for chunk in chunks {
        if let Some(t) = dec.event(None, chunk).unwrap() {
            live.push(t);
        }
    }
    dec.event(None, "[DONE]").unwrap();
    assert_eq!(live, vec!["Running ", "two commands."]);

    let reply = dec.finish().unwrap();
    assert_eq!(reply.text, "Running two commands.");
    assert_eq!(reply.finish, Finish::Complete);
    assert_eq!(reply.calls.len(), 2);
    assert_eq!(reply.calls[0].id, "tc_1");
    assert_eq!(reply.calls[0].command, Ok("echo one".to_owned()));
    assert_eq!(reply.calls[0].timeout_s, Some(5));
    assert_eq!(reply.calls[1].id, "tc_2");
    assert_eq!(reply.calls[1].command, Ok("echo two".to_owned()));
    assert_eq!(reply.items[0]["reasoning_content"], "step 1. step 2.");
    assert_eq!(reply.usage.input, 600);
    assert_eq!(reply.usage.cached, 400);
    assert_eq!(reply.usage.output, 55);
    assert_eq!(reply.usage.context, 655);
}

#[test]
fn handles_missing_sparse_negative_tool_indices_non_objects_and_event_errors() {
    let fmt = ChatFormat;

    // Missing index with id allocates new entry; missing index without id attaches to last active;
    // negative index and non-object entries are ignored; sparse huge u64 indices work.
    let mut dec = fmt.decoder();
    for chunk in [
        r#"{"choices":[{"index":0,"delta":{"tool_calls":["garbage",42,{"index":-1,"id":"bad","function":{"name":"bash","arguments":"{\"command\":\"x\"}"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"id":"tc_a","function":{"name":"bash","arguments":"{\"command\":"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"function":{"arguments":"\"ls\"}"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1000000000,"id":"tc_big","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":18446744073709551615,"id":"tc_max","function":{"name":"bash","arguments":"{\"command\":\"id\"}"}}]},"finish_reason":"tool_calls"}]}"#,
    ] {
        dec.event(None, chunk).unwrap();
    }
    dec.event(None, "[DONE]").unwrap();
    let reply = dec.finish().unwrap();
    assert_eq!(reply.calls.len(), 3);
    assert_eq!(reply.calls[0].id, "tc_a");
    assert_eq!(reply.calls[0].command, Ok("ls".to_owned()));
    assert_eq!(reply.calls[1].id, "tc_big");
    assert_eq!(reply.calls[1].command, Ok("pwd".to_owned()));
    assert_eq!(reply.calls[2].id, "tc_max");
    assert_eq!(reply.calls[2].command, Ok("id".to_owned()));

    // Malformed SSE JSON -> Fatal.
    let mut bad = fmt.decoder();
    assert!(matches!(
        bad.event(None, "{invalid-json"),
        Err(Failure::Fault(Fault::Fatal(_)))
    ));

    // SSE `event: error` without nested `error` key is classified properly.
    let mut ev_err = fmt.decoder();
    assert_eq!(
        ev_err.event(
            Some("error"),
            r#"{"code":"rate_limit_exceeded","message":"Request too large for TPM"}"#
        ),
        Err(Failure::Retry { after_ms: None })
    );
    let mut ev_rej = fmt.decoder();
    assert_eq!(
        ev_rej.event(
            Some("error"),
            r#"{"type":"invalid_request_error","message":"bad payload"}"#
        ),
        Err(Failure::Fault(Fault::Rejected("bad payload".to_owned())))
    );
}

#[test]
fn handles_finish_reasons_refusal_invalid_args_eof_and_http_failures() {
    let fmt = ChatFormat;

    let mut dec_len = fmt.decoder();
    dec_len
        .event(
            None,
            r#"{"choices":[{"index":0,"delta":{"content":"cut"},"finish_reason":"length"}]}"#,
        )
        .unwrap();
    dec_len.event(None, "[DONE]").unwrap();
    assert_eq!(dec_len.finish().unwrap().finish, Finish::Truncated);

    let mut dec_cf = fmt.decoder();
    dec_cf
        .event(
            None,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}"#,
        )
        .unwrap();
    dec_cf.event(None, "[DONE]").unwrap();
    assert_eq!(
        dec_cf.finish().unwrap().finish,
        Finish::Refused("content filtered".to_owned())
    );

    let mut dec_ref = fmt.decoder();
    dec_ref
        .event(
            None,
            r#"{"choices":[{"index":0,"delta":{"refusal":"policy block"},"finish_reason":"stop"}]}"#,
        )
        .unwrap();
    dec_ref.event(None, "[DONE]").unwrap();
    assert_eq!(
        dec_ref.finish().unwrap().finish,
        Finish::Refused("policy block".to_owned())
    );

    let mut dec_bad = fmt.decoder();
    dec_bad
        .event(
            None,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"bash","arguments":"{\"command\":\"\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        )
        .unwrap();
    dec_bad.event(None, "[DONE]").unwrap();
    let r_bad = dec_bad.finish().unwrap();
    assert!(r_bad.calls[0].command.is_err());
    assert_eq!(r_bad.items[0]["content"], Json::Null);

    let mut dec_eof = fmt.decoder();
    dec_eof
        .event(
            None,
            r#"{"choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]}"#,
        )
        .unwrap();
    assert_eq!(
        dec_eof.finish().unwrap_err(),
        Failure::Retry { after_ms: None }
    );

    assert_eq!(
        fmt.failure(
            400,
            r#"{"error":{"message":"This model's maximum context length is 128000 tokens."}}"#
        ),
        Failure::Fault(Fault::Overflow)
    );
    assert_eq!(
        fmt.failure(400, r#"{"error":{"message":"invalid role sequence"}}"#),
        Failure::Fault(Fault::Rejected("invalid role sequence".to_owned()))
    );
    assert_eq!(
        fmt.failure(413, "too large"),
        Failure::Fault(Fault::Overflow)
    );
    assert_eq!(fmt.failure(429, "limit"), Failure::Retry { after_ms: None });
    assert_eq!(fmt.failure(500, "boom"), Failure::Retry { after_ms: None });
    assert!(matches!(
        fmt.failure(403, "denied"),
        Failure::Fault(Fault::Fatal(_))
    ));
}

#[test]
fn end_to_end_transport_streams_chat_sse() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        *captured_srv.lock().unwrap() = read_http_request(&mut stream);
        let sse = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Ready.\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":5,\"total_tokens\":35}}\n\n",
            "data: [DONE]\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut ep = chat_endpoint(format!("http://{addr}/v1"));
    ep.key_env = Some("CHAT_KEY".to_owned());
    let cfg = TransportConfig::default().with_key_resolver(Arc::new(|name| {
        (name == "CHAT_KEY").then(|| "sk-chat-test".to_owned())
    }));
    let transport = Transport::with_config(ep, cfg).unwrap();

    let session = chat_session();
    let ctx = vec![ChatFormat.user("hello")];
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

    assert_eq!(reply.text, "Ready.");
    assert_eq!(reply.usage.context, 35);
    assert_eq!(
        *events.lock().unwrap(),
        vec![Live::Text("Ready.".to_owned())]
    );

    let raw_req = captured.lock().unwrap();
    assert!(raw_req.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
    assert!(
        raw_req
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-chat-test\r\n")
    );
}
