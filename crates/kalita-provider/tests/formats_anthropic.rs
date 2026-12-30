/*!
 * Integration tests for `AnthropicFormat`: request layout, `prefix_mismatch_behavior`,
 * consecutive `user` coalescing, prompt-cache breakpoints, SSE decoding (`thinking`,
 * `signature`, `redacted_thinking`, `tool_use`, empty-text omission, sparse/negative
 * indices, block collision safety), error classification, and loopback `Transport`.
 */
use kalita_core::{
    Call, Fault, Finish, Price, RunStatus, Session, VERSION, Wire,
    ports::{Cancel, Live, Model, Request},
};
use kalita_provider::{
    AnthropicFormat, DEFAULT_SYSTEM_PROMPT, Endpoint, Failure, Format, Transport, TransportConfig,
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

fn anthropic_session() -> Session {
    Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "claude-sonnet-4-5".to_owned(),
        root: "/tmp/proj".to_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    }
}

fn anthropic_endpoint(base_url: String) -> Endpoint {
    Endpoint {
        format: Arc::new(AnthropicFormat),
        base_url,
        model: "claude-sonnet-4-5".to_owned(),
        key_env: None,
        window: 200_000,
        headers: Vec::new(),
        extra: json!({}),
        price: None,
        cache_ttl_s: 300,
    }
}

#[test]
fn builds_request_protects_all_keys_and_sets_edited_prefix_flag() {
    let fmt = AnthropicFormat;
    assert_eq!(fmt.name(), "anthropic");
    assert_eq!(format_by_name("anthropic").unwrap().name(), "anthropic");

    let mut ep = anthropic_endpoint("https://api.anthropic.com/v1".to_owned());
    ep.extra = json!({
        "max_tokens": 8192,
        "temperature": 0.2,
        "thinking": { "type": "enabled", "budget_tokens": 2048 },
        "model": "hijacked",
        "stream": false,
        "system": "hijacked",
        "tools": [],
        "messages": [],
        "prefix_mismatch_behavior": "illegal"
    });
    let session = anthropic_session();
    let ctx = vec![fmt.user("hello")];

    let http = fmt.http(
        &ep,
        Some("sk-ant-123"),
        &Request {
            session: &session,
            context: &ctx,
            edited: false,
        },
    );
    assert_eq!(http.path, "/messages");
    assert!(
        http.headers
            .contains(&("anthropic-version".to_owned(), "2023-06-01".to_owned()))
    );
    assert!(
        http.headers
            .contains(&("x-api-key".to_owned(), "sk-ant-123".to_owned()))
    );
    assert_eq!(http.body["model"], "claude-sonnet-4-5");
    assert_eq!(http.body["max_tokens"], 8192);
    assert_eq!(http.body["stream"], true);
    assert_eq!(http.body["temperature"], 0.2);
    assert_eq!(http.body["thinking"]["budget_tokens"], 2048);
    assert!(http.body.get("prefix_mismatch_behavior").is_none());
    let eph = json!({ "type": "ephemeral" });
    assert_eq!(http.body["system"][0]["cache_control"], eph);
    assert_eq!(http.body["tools"][0]["name"], "bash");
    assert_eq!(
        http.body["tools"][0]["input_schema"],
        bash_tool_schema()["parameters"]
    );
    assert_eq!(http.body["tools"][0]["cache_control"], eph);
    assert_eq!(http.body["messages"][0]["content"][0]["cache_control"], eph);
    assert!(ctx[0]["content"][0].get("cache_control").is_none());

    let http_edited = fmt.http(
        &ep,
        None,
        &Request {
            session: &session,
            context: &ctx,
            edited: true,
        },
    );
    assert!(!http_edited.headers.iter().any(|(k, _)| k == "x-api-key"));
    assert_eq!(http_edited.body["prefix_mismatch_behavior"], "drop_block");
}

#[test]
fn coalesces_users_and_places_cache_breakpoint_safely() {
    let fmt = AnthropicFormat;
    let ep = anthropic_endpoint("https://api.anthropic.com/v1".to_owned());
    let session = anthropic_session();
    let eph = json!({ "type": "ephemeral" });

    // Coalesce plain-string user + tool_result + note.
    let mk_call = |id: &str, cmd: &str| Call {
        id: id.to_owned(),
        command: Ok(cmd.to_owned()),
        timeout_s: None,
        label: None,
    };
    let ctx = vec![
        json!({ "role": "user", "content": "plain 1" }),
        json!({ "role": "user", "content": "plain 2" }),
        json!({ "role": "assistant", "content": [{ "type": "text", "text": "running" }] }),
        fmt.result(&mk_call("toolu_1", "ls"), RunStatus::Ok, "README.md"),
        fmt.result(&mk_call("toolu_2", "false"), RunStatus::Error, "exit 1"),
        fmt.note("[harness] turn 1"),
    ];
    let http = fmt.http(
        &ep,
        None,
        &Request {
            session: &session,
            context: &ctx,
            edited: false,
        },
    );
    let msgs = http.body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0]["content"][0]["text"], "plain 1");
    assert_eq!(msgs[0]["content"][1]["text"], "plain 2");
    let coalesced = msgs[2]["content"].as_array().unwrap();
    assert_eq!(coalesced.len(), 3);
    assert_eq!(coalesced[0]["is_error"], false);
    assert_eq!(coalesced[1]["is_error"], true);
    assert_eq!(coalesced[2]["cache_control"], eph);

    // Trailing plain-string user message gets wrapped into a cacheable text block.
    let plain_ctx = vec![json!({ "role": "user", "content": "manual edit" })];
    let http_plain = fmt.http(
        &ep,
        None,
        &Request {
            session: &session,
            context: &plain_ctx,
            edited: true,
        },
    );
    assert_eq!(
        http_plain.body["messages"][0]["content"],
        json!([{ "type": "text", "text": "manual edit", "cache_control": { "type": "ephemeral" } }])
    );
    assert_eq!(plain_ctx[0]["content"], "manual edit");

    // Trailing thinking, redacted_thinking, and empty text blocks are skipped for cache_control.
    let skip_ctx = vec![json!({
        "role": "assistant",
        "content": [
            { "type": "text", "text": "cacheable" },
            { "type": "text", "text": "" },
            { "type": "thinking", "thinking": "x", "signature": "s" },
            { "type": "redacted_thinking", "data": "d" }
        ]
    })];
    let http_skip = fmt.http(
        &ep,
        None,
        &Request {
            session: &session,
            context: &skip_ctx,
            edited: false,
        },
    );
    let blocks = http_skip.body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["cache_control"], eph);
    assert!(blocks[1].get("cache_control").is_none());
    assert!(blocks[2].get("cache_control").is_none());
    assert!(blocks[3].get("cache_control").is_none());
}

#[test]
fn decodes_thinking_signature_redacted_text_tool_use_and_total_usage() {
    let mut dec = AnthropicFormat.decoder();
    let events = [
        r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"cache_read_input_tokens":500,"cache_creation_input_tokens":250,"output_tokens":1}}}"#,
        r#"{"type":"ping"}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan step"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_abc"}}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque=="}}"#,
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Checking files."}}"#,
        r#"{"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_99","name":"bash","input":{}}}"#,
        r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls -la\","}}"#,
        r#"{"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"\"timeout_s\":15,\"label\":\"list\"}"}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#,
        r#"{"type":"message_stop"}"#,
    ];

    let mut streamed = Vec::new();
    for payload in events {
        if let Some(chunk) = dec.event(None, payload).unwrap() {
            streamed.push(chunk);
        }
    }
    assert_eq!(streamed, vec!["Checking files."]);

    let reply = dec.finish().unwrap();
    assert_eq!(reply.text, "Checking files.");
    assert_eq!(reply.finish, Finish::Complete);
    assert_eq!(reply.usage.input, 850);
    assert_eq!(reply.usage.cached, 500);
    assert_eq!(reply.usage.cache_write, 250);
    assert_eq!(reply.usage.output, 42);
    assert_eq!(reply.usage.context, 892);
    assert_eq!(reply.calls[0].command, Ok("ls -la".to_owned()));
    assert_eq!(reply.calls[0].timeout_s, Some(15));
    assert_eq!(reply.calls[0].label.as_deref(), Some("list"));

    let blocks = reply.items[0]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 4);
    assert_eq!(
        blocks[0],
        json!({ "type": "thinking", "thinking": "plan step", "signature": "sig_abc" })
    );
    assert_eq!(
        blocks[1],
        json!({ "type": "redacted_thinking", "data": "opaque==" })
    );
    assert_eq!(blocks[3]["input"]["command"], "ls -la");
}

#[test]
fn guards_block_overwrite_empty_text_sparse_negative_indices_and_bad_json() {
    let fmt = AnthropicFormat;

    // Malformed SSE JSON -> Fatal.
    let mut bad_dec = fmt.decoder();
    assert!(matches!(
        bad_dec.event(None, "{not-json"),
        Err(Failure::Fault(Fault::Fatal(_)))
    ));

    // Empty text omitted; text_delta never overwrites ToolUse; sparse huge & negative indices;
    // reply.text assembled in BTreeMap key order.
    let mut dec = fmt.decoder();
    for data in [
        r#"{"type":"content_block_start","index":-1,"content_block":{"type":"text","text":"ignored"}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"bash","input":{"command":"pwd"}}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"must not overwrite tool"}}"#,
        r#"{"type":"content_block_delta","index":1000000000,"delta":{"type":"text_delta","text":"second"}}"#,
        r#"{"type":"content_block_delta","index":5,"delta":{"type":"text_delta","text":"first "}}"#,
        r#"{"type":"content_block_start","index":18446744073709551615,"content_block":{"type":"text","text":"!"}}"#,
        r#"{"type":"message_stop"}"#,
    ] {
        dec.event(None, data).unwrap();
    }
    let reply = dec.finish().unwrap();
    assert_eq!(reply.text, "first second!");
    assert_eq!(reply.calls.len(), 1);
    assert_eq!(reply.calls[0].command, Ok("pwd".to_owned()));
    let blocks = reply.items[0]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 4);
    assert_eq!(blocks[0]["type"], "tool_use");
    assert_eq!(blocks[1]["text"], "first ");
    assert_eq!(blocks[2]["text"], "second");
    assert_eq!(blocks[3]["text"], "!");
}

#[test]
fn handles_invalid_tool_args_and_stop_reasons() {
    let fmt = AnthropicFormat;
    let mut dec = fmt.decoder();
    for data in [
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"bash","input":{}}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{bad json"}}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t2","name":"read_file","input":{"path":"a"}}}"#,
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t3","name":"bash","input":{"command":"ls","extra":1}}}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
        r#"{"type":"message_stop"}"#,
    ] {
        dec.event(None, data).unwrap();
    }
    let reply = dec.finish().unwrap();
    assert_eq!(reply.calls.len(), 3);
    assert!(reply.calls[0].command.is_err());
    assert_eq!(reply.items[0]["content"][0]["input"], json!({}));
    assert!(
        reply.calls[1]
            .command
            .as_ref()
            .unwrap_err()
            .contains("unknown tool")
    );
    assert!(
        reply.calls[2]
            .command
            .as_ref()
            .unwrap_err()
            .contains("unknown bash argument")
    );

    for (reason, expected) in [
        ("max_tokens", Finish::Truncated),
        (
            "refusal",
            Finish::Refused("model refused request".to_owned()),
        ),
        ("model_context_window_exceeded", Finish::ContextFull),
    ] {
        let mut d = fmt.decoder();
        d.event(
            None,
            &json!({ "type": "message_delta", "delta": { "stop_reason": reason } }).to_string(),
        )
        .unwrap();
        d.event(None, r#"{"type":"message_stop"}"#).unwrap();
        assert_eq!(d.finish().unwrap().finish, expected);
    }
}

#[test]
fn handles_premature_eof_inline_errors_and_http_failures() {
    let fmt = AnthropicFormat;

    let mut eof_dec = fmt.decoder();
    eof_dec
        .event(
            None,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}"#,
        )
        .unwrap();
    assert_eq!(
        eof_dec.finish().unwrap_err(),
        Failure::Retry { after_ms: None }
    );

    for (payload, expected) in [
        (
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"Request too large for TPM"}}"#,
            Failure::Retry { after_ms: None },
        ),
        (
            r#"{"type":"error","error":{"code":"context_length_exceeded","message":"too long"}}"#,
            Failure::Fault(Fault::Overflow),
        ),
        (
            r#"{"type":"error","error":"plain string fault"}"#,
            Failure::Fault(Fault::Fatal("plain string fault".to_owned())),
        ),
    ] {
        let mut d = fmt.decoder();
        assert_eq!(d.event(Some("error"), payload), Err(expected));
    }

    for (status, body, expected) in [
        (
            400,
            r#"{"error":{"type":"invalid_request_error","message":"bad messages"}}"#,
            Failure::Fault(Fault::Rejected("bad messages".to_owned())),
        ),
        (413, "too large", Failure::Fault(Fault::Overflow)),
        (429, "rate limited", Failure::Retry { after_ms: None }),
        (529, "overloaded", Failure::Retry { after_ms: None }),
    ] {
        assert_eq!(fmt.failure(status, body), expected);
    }
    assert!(matches!(
        fmt.failure(401, r#"{"error":{"message":"invalid key"}}"#),
        Failure::Fault(Fault::Fatal(msg)) if msg.contains("invalid key")
    ));
}

#[test]
fn end_to_end_transport_streams_anthropic_sse_and_computes_cost() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        *captured_srv.lock().unwrap() = read_http_request(&mut stream);
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":200,\"cache_read_input_tokens\":800,\"cache_creation_input_tokens\":0,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Done.\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut ep = anthropic_endpoint(format!("http://{addr}/v1"));
    ep.key_env = Some("ANTHROPIC_KEY".to_owned());
    ep.price = Some(Price {
        input: 3.0,
        cached: 0.3,
        cache_write: 3.75,
        output: 15.0,
    });
    let cfg = TransportConfig::default().with_key_resolver(Arc::new(|name| {
        (name == "ANTHROPIC_KEY").then(|| "sk-ant-test".to_owned())
    }));
    let transport = Transport::with_config(ep, cfg).unwrap();

    let session = anthropic_session();
    let ctx = vec![AnthropicFormat.user("ping")];
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let live_events = Arc::new(Mutex::new(Vec::new()));
    let live_cb = Arc::clone(&live_events);

    let reply = transport
        .ask(
            &Request {
                session: &session,
                context: &ctx,
                edited: false,
            },
            &cancel,
            &move |ev| live_cb.lock().unwrap().push(ev),
        )
        .unwrap();
    srv.join().unwrap();

    assert_eq!(reply.text, "Done.");
    assert_eq!(
        *live_events.lock().unwrap(),
        vec![Live::Text("Done.".to_owned())]
    );
    let expected_cost = (200.0 * 3.0 + 800.0 * 0.3 + 10.0 * 15.0) / 1_000_000.0;
    assert!((reply.usage.cost.unwrap() - expected_cost).abs() < 1e-12);

    let raw_req = captured.lock().unwrap();
    assert!(raw_req.starts_with("POST /v1/messages HTTP/1.1\r\n"));
    let lower = raw_req.to_ascii_lowercase();
    assert!(lower.contains("anthropic-version: 2023-06-01\r\n"));
    assert!(lower.contains("x-api-key: sk-ant-test\r\n"));
}
