/*!
 * Integration tests for `Transport` against local loopback (`127.0.0.1:0`) mock
 * TCP/HTTP servers: SSE streaming, `Content-Type` validation, cost calculation,
 * pre-flight overflow, non-retryable HTTP faults, redirect refusal, bounded
 * error bodies, secret hygiene, and SSE line/event caps.
 */
mod common;

use common::{mock_endpoint, read_http_request, sample_session};
use kalita_core::{
    Fault, Price,
    ports::{Cancel, Live, Model, Request},
};
use kalita_provider::{Transport, TransportConfig};
use serde_json::json;
use std::{
    io::Write,
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

#[test]
fn streams_sse_with_charset_param_computes_cost_and_trims_key() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_srv = Arc::clone(&captured);

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        *captured_srv.lock().unwrap() = read_http_request(&mut stream);
        let sse = concat!(
            "event: delta\r\n",
            "data: Hello, \r\n\r\n",
            "event: delta\n",
            "data: world!\n\n",
            "event: usage\n",
            "data: {\"context\":1000,\"input\":1000,\"cached\":500,\"cache_write\":100,\"output\":200}\n\n",
            "event: done\n",
            "data: {}\n\n",
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut ep = mock_endpoint(format!("http://{addr}/v1"));
    ep.key_env = Some("TEST_API_KEY".to_owned());
    ep.price = Some(Price {
        input: 4.0,
        cached: 0.4,
        cache_write: 5.0,
        output: 20.0,
    });
    let cfg = TransportConfig::default().with_key_resolver(Arc::new(|name| {
        (name == "TEST_API_KEY").then(|| "  sk-live-secret\n".to_owned())
    }));
    let transport = Transport::with_config(ep, cfg).unwrap();
    assert_eq!(transport.endpoint().model, "test-model");

    let session = sample_session();
    let ctx = vec![json!({ "role": "user", "content": "hi" })];
    let req = Request {
        session: &session,
        context: &ctx,
        edited: true,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);

    let reply = transport
        .ask(&req, &cancel, &move |ev| events_cb.lock().unwrap().push(ev))
        .unwrap();
    srv.join().unwrap();

    assert_eq!(reply.text, "Hello, world!");
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            Live::Text("Hello, ".to_owned()),
            Live::Text("world!".to_owned()),
        ]
    );
    let expected_cost = (400.0 * 4.0 + 500.0 * 0.4 + 100.0 * 5.0 + 200.0 * 20.0) / 1_000_000.0;
    assert!((reply.usage.cost.unwrap() - expected_cost).abs() < 1e-12);

    let raw_req = captured.lock().unwrap();
    assert!(raw_req.starts_with("POST /v1/messages HTTP/1.1\r\n"));
    let lower = raw_req.to_ascii_lowercase();
    assert!(lower.contains("x-api-key: sk-live-secret\r\n"));
    assert!(lower.contains("x-custom: yes\r\n"));
    assert!(lower.contains("content-type: application/json\r\n"));
    assert!(lower.contains("accept: text/event-stream\r\n"));
    assert!(raw_req.contains("\"edited\":true"));
}

#[test]
fn leaves_usage_cost_none_when_endpoint_price_is_unknown() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let sse = "event: delta\ndata: ok\n\nevent: usage\ndata: {\"context\":10,\"input\":10,\"cached\":0,\"cache_write\":0,\"output\":5}\n\nevent: done\ndata: {}\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let transport = Transport::new(mock_endpoint(format!("http://{addr}"))).unwrap();
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let reply = transport.ask(&req, &cancel, &|_| {}).unwrap();
    srv.join().unwrap();

    assert_eq!(reply.text, "ok");
    assert_eq!(reply.usage.cost, None);
}

#[test]
fn rejects_non_event_stream_2xx_response_without_retry_and_redacts_body() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let secret = "sk+json/secret=1";

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let _ = read_http_request(&mut stream);
        let body = format!("{{\"error\":\"bad key {secret}\"}}");
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut ep = mock_endpoint(format!("http://{addr}"));
    ep.key_env = Some("API_KEY".to_owned());
    let cfg =
        TransportConfig::default().with_key_resolver(Arc::new(move |_| Some(secret.to_owned())));
    let transport = Transport::with_config(ep, cfg).unwrap();

    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    srv.join().unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let Fault::Fatal(msg) = err else {
        panic!("expected fatal fault for non-SSE 200");
    };
    assert!(msg.contains("application/json"));
    assert!(msg.contains("200"));
    assert!(msg.contains("[REDACTED]"));
    assert!(!msg.contains(secret));
}

#[test]
fn preflight_overflow_returns_overflow_with_zero_http_connections() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();

    let mut ep = mock_endpoint(format!("http://{addr}"));
    ep.window = 50;
    let transport = Transport::new(ep).unwrap();

    let session = sample_session();
    let huge = "x".repeat(400);
    let ctx = vec![json!({ "role": "user", "content": huge })];
    let req = Request {
        session: &session,
        context: &ctx,
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    assert_eq!(err, Fault::Overflow);
    assert!(listener.accept().is_err());
}

#[test]
fn non_retryable_http_faults_return_immediately_and_bound_error_body() {
    for (status, body, expected) in [
        (
            400u16,
            "bad request",
            Fault::Rejected("bad request".to_owned()),
        ),
        (413u16, "too big", Fault::Overflow),
        (
            401u16,
            "unauthorized",
            Fault::Fatal("status 401: unauthorized".to_owned()),
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let body_owned = body.to_owned();

        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = read_http_request(&mut stream);
            let resp = format!(
                "HTTP/1.1 {status} ERR\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_owned.len(),
                body_owned
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let transport = Transport::new(mock_endpoint(format!("http://{addr}"))).unwrap();
        let session = sample_session();
        let req = Request {
            session: &session,
            context: &[],
            edited: false,
        };
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
        srv.join().unwrap();

        assert_eq!(err, expected);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    // Verify oversized error bodies are truncated at max_error_body_bytes.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let body = format!("{}TAIL", "A".repeat(200));
        let resp = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut cfg = TransportConfig::default();
    cfg.max_error_body_bytes = 32;
    let transport = Transport::with_config(mock_endpoint(format!("http://{addr}")), cfg).unwrap();
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    srv.join().unwrap();

    assert_eq!(err, Fault::Rejected("A".repeat(32)));
}

#[test]
fn redirects_are_never_followed_preventing_credential_leakage() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let target_addr = target.local_addr().unwrap();

    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = origin.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 8\r\nConnection: close\r\n\r\nredirect"
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut ep = mock_endpoint(format!("http://{origin_addr}"));
    ep.key_env = Some("API_KEY".to_owned());
    let cfg = TransportConfig::default()
        .with_key_resolver(Arc::new(|_| Some("sk-must-not-leak".to_owned())));
    let transport = Transport::with_config(ep, cfg).unwrap();

    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    srv.join().unwrap();

    assert!(matches!(err, Fault::Fatal(msg) if msg.contains("302")));
    assert!(target.accept().is_err());
}

#[test]
fn missing_or_empty_key_fails_closed_and_echoed_key_and_headers_are_redacted() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    let mut ep = mock_endpoint(format!("http://{addr}"));
    ep.key_env = Some("KALITA_MISSING_KEY".to_owned());
    ep.headers.push((
        "Authorization".to_owned(),
        "Bearer gw-secret-token".to_owned(),
    ));
    let cfg = TransportConfig::default().with_key_resolver(Arc::new(|_| None));
    let transport = Transport::with_config(ep.clone(), cfg).unwrap();
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    assert!(matches!(err, Fault::Fatal(ref m) if m.contains("KALITA_MISSING_KEY")));

    let cfg_empty =
        TransportConfig::default().with_key_resolver(Arc::new(|_| Some("   ".to_owned())));
    let transport_empty = Transport::with_config(ep.clone(), cfg_empty).unwrap();
    assert!(matches!(
        transport_empty.ask(&req, &cancel, &|_| {}),
        Err(Fault::Fatal(ref m)) if m.contains("KALITA_MISSING_KEY")
    ));

    let secret = "sk+echo/secret=999";
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let body = format!("raw={secret} enc=sk%2Becho%2Fsecret%3D999 gw=gw-secret-token");
        let resp = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let cfg_present =
        TransportConfig::default().with_key_resolver(Arc::new(move |_| Some(secret.to_owned())));
    let transport_echo = Transport::with_config(ep, cfg_present).unwrap();
    let err = transport_echo.ask(&req, &cancel, &|_| {}).unwrap_err();
    srv.join().unwrap();

    let Fault::Fatal(msg) = err else {
        panic!("expected fatal fault");
    };
    assert!(!msg.contains(secret));
    assert!(!msg.contains("sk%2Becho%2Fsecret%3D999"));
    assert!(!msg.contains("gw-secret-token"));
    assert!(msg.contains("[REDACTED]"));
}

#[test]
fn oversized_sse_line_and_event_fail_closed_with_single_attempt() {
    for (max_line, max_event, payload) in [
        (64usize, 1024usize, format!("data: {}\n\n", "a".repeat(256))),
        (
            1024usize,
            32usize,
            format!("data: {}\ndata: {}\n\n", "a".repeat(20), "b".repeat(20)),
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = read_http_request(&mut stream);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let mut cfg = TransportConfig::default();
        cfg.max_line_bytes = max_line;
        cfg.max_event_bytes = max_event;
        let transport =
            Transport::with_config(mock_endpoint(format!("http://{addr}")), cfg).unwrap();
        let session = sample_session();
        let req = Request {
            session: &session,
            context: &[],
            edited: false,
        };
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
        srv.join().unwrap();

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(matches!(err, Fault::Fatal(msg) if msg.contains("maximum size")));
    }
}

#[test]
fn sanitizes_invalid_decoder_supplied_cost_and_falls_back_cleanly() {
    let price = Price {
        input: 2.0,
        cached: 0.2,
        cache_write: 2.5,
        output: 10.0,
    };
    let expected = (100.0 * 2.0 + 50.0 * 10.0) / 1_000_000.0;

    for (tag, ep_price, want) in [
        ("nan", Some(price), Some(expected)),
        ("inf", Some(price), Some(expected)),
        ("neg", Some(price), Some(expected)),
        ("neg_zero", None, None),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let tag_owned = tag.to_owned();
        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let sse = format!(
                "event: delta\ndata: ok\n\nevent: usage\ndata: {{\"context\":100,\"input\":100,\"cached\":0,\"cache_write\":0,\"output\":50}}\n\nevent: bad_cost\ndata: {tag_owned}\n\nevent: done\ndata: {{}}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let mut ep = mock_endpoint(format!("http://{addr}"));
        ep.price = ep_price;
        let transport = Transport::new(ep).unwrap();
        let session = sample_session();
        let req = Request {
            session: &session,
            context: &[],
            edited: false,
        };
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let reply = transport.ask(&req, &cancel, &|_| {}).unwrap();
        srv.join().unwrap();

        match (reply.usage.cost, want) {
            (Some(a), Some(b)) => assert!((a - b).abs() < 1e-12),
            (None, None) => {}
            (got, exp) => panic!("case {tag}: got cost {got:?}, expected {exp:?}"),
        }
    }
}
