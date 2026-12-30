/*!
 * Retry and `Live::Reset` integration tests for `Transport` against local
 * loopback (`127.0.0.1:0`) mock servers: HTTP 429/503 retries, mid-stream
 * disconnects, premature clean EOF (`decoder.finish()` retry and fault),
 * connection-refused retries, exhaustion redaction, and no reset on final fail.
 */
mod common;

use common::{mock_endpoint, read_http_request, sample_session};
use kalita_core::{
    Fault,
    ports::{Cancel, Live, Model, Request},
};
use kalita_provider::{Transport, TransportConfig};
use std::{
    io::Write,
    net::{SocketAddr, TcpListener},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

fn retry_transport(addr: SocketAddr, max_retries: u32) -> Transport {
    let mut cfg = TransportConfig::default();
    cfg.max_retries = max_retries;
    cfg.base_backoff = Duration::from_millis(5);
    cfg.max_backoff = Duration::from_secs(30);
    cfg.cancel_poll_interval = Duration::from_millis(10);
    match Transport::with_config(mock_endpoint(format!("http://{addr}")), cfg) {
        Ok(t) => t,
        Err(err) => panic!("failed to initialize test transport: {err}"),
    }
}

#[test]
fn retries_on_429_and_503_then_succeeds_without_spurious_reset() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let srv = thread::spawn(move || {
        for attempt in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            match attempt {
                0 => {
                    stream
                        .write_all(
                            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow",
                        )
                        .unwrap();
                }
                1 => {
                    stream
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy",
                        )
                        .unwrap();
                }
                _ => {
                    let sse = "event: delta\ndata: recovered\n\nevent: done\ndata: {}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    stream.write_all(resp.as_bytes()).unwrap();
                }
            }
        }
    });

    let transport = retry_transport(addr, 3);
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);

    let reply = transport
        .ask(&req, &cancel, &move |ev| events_cb.lock().unwrap().push(ev))
        .unwrap();
    srv.join().unwrap();

    assert_eq!(reply.text, "recovered");
    assert_eq!(
        *events.lock().unwrap(),
        vec![Live::Text("recovered".to_owned())]
    );
}

#[test]
fn mid_stream_disconnect_emits_live_reset_and_uses_fresh_decoder() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let srv = thread::spawn(move || {
        {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let partial = "event: delta\ndata: partial\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
                partial.len(),
                partial
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
        {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let sse = "event: delta\ndata: clean\n\nevent: done\ndata: {}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });

    let transport = retry_transport(addr, 2);
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);

    let reply = transport
        .ask(&req, &cancel, &move |ev| events_cb.lock().unwrap().push(ev))
        .unwrap();
    srv.join().unwrap();

    assert_eq!(reply.text, "clean");
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            Live::Text("partial".to_owned()),
            Live::Reset,
            Live::Text("clean".to_owned()),
        ]
    );
}

#[test]
fn clean_premature_eof_handles_decoder_finish_retry_and_fault() {
    // Attempt 0: clean EOF without `done` -> decoder.finish() returns Retry -> Reset + succeed.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let sse = "event: delta\ndata: incomplete\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
        {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let sse = "event: delta\ndata: finished\n\nevent: done\ndata: {}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });

    let transport = retry_transport(addr, 2);
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);
    let reply = transport
        .ask(&req, &cancel, &move |ev| events_cb.lock().unwrap().push(ev))
        .unwrap();
    srv.join().unwrap();

    assert_eq!(reply.text, "finished");
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            Live::Text("incomplete".to_owned()),
            Live::Reset,
            Live::Text("finished".to_owned()),
        ]
    );

    // decoder.finish() returning Fault stops immediately with 1 attempt.
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let srv2 = thread::spawn(move || {
        let (mut stream, _) = listener2.accept().unwrap();
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let _ = read_http_request(&mut stream);
        let sse = "event: eof_fault\ndata: bad final frame\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let err = retry_transport(addr2, 3)
        .ask(&req, &cancel, &|_| {})
        .unwrap_err();
    srv2.join().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(err, Fault::Rejected("bad final frame".to_owned()));
}

#[test]
fn decoder_retry_emits_reset_and_decoder_fault_redacts_secret_without_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let secret = "sk-midstream-secret";

    let srv = thread::spawn(move || {
        {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let sse = "event: delta\ndata: draft\n\nevent: retry\ndata: overloaded\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
        {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let sse = format!("event: reject\ndata: bad edit {secret}\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });

    let mut ep = mock_endpoint(format!("http://{addr}"));
    ep.key_env = Some("API_KEY".to_owned());
    let mut cfg =
        TransportConfig::default().with_key_resolver(Arc::new(move |_| Some(secret.to_owned())));
    cfg.max_retries = 3;
    cfg.base_backoff = Duration::from_millis(5);
    let transport = Transport::with_config(ep, cfg).unwrap();

    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);

    let err = transport
        .ask(&req, &cancel, &move |ev| events_cb.lock().unwrap().push(ev))
        .unwrap_err();
    srv.join().unwrap();

    assert_eq!(err, Fault::Rejected("bad edit [REDACTED]".to_owned()));
    assert_eq!(
        *events.lock().unwrap(),
        vec![Live::Text("draft".to_owned()), Live::Reset]
    );
}

#[test]
fn retry_exhaustion_redacts_secret_and_skips_reset_when_no_retries_remain() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);
    let secret = "sk-exhaust-secret";

    let srv = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            attempts_srv.fetch_add(1, Ordering::SeqCst);
            let _ = read_http_request(&mut stream);
            let body = format!("down for {secret}");
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });

    let mut ep = mock_endpoint(format!("http://{addr}"));
    ep.key_env = Some("API_KEY".to_owned());
    let mut cfg =
        TransportConfig::default().with_key_resolver(Arc::new(move |_| Some(secret.to_owned())));
    cfg.max_retries = 2;
    cfg.base_backoff = Duration::from_millis(5);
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

    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    let Fault::Fatal(msg) = err else {
        panic!("expected fatal exhaustion error");
    };
    assert!(msg.contains("3 attempts"));
    assert!(msg.contains("[REDACTED]"));
    assert!(!msg.contains(secret));

    // Partial text followed by immediate exhaustion (max_retries == 0) must NOT emit Live::Reset.
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let srv2 = thread::spawn(move || {
        let (mut stream, _) = listener2.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let sse = "event: delta\ndata: only\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let events = Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&events);
    let err2 = retry_transport(addr2, 0)
        .ask(&req, &cancel, &move |ev| events_cb.lock().unwrap().push(ev))
        .unwrap_err();
    srv2.join().unwrap();

    assert!(matches!(err2, Fault::Fatal(m) if m.contains("1 attempts")));
    assert_eq!(*events.lock().unwrap(), vec![Live::Text("only".to_owned())]);
}

#[test]
fn connection_refused_retries_and_surfaces_root_cause_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_addr = listener.local_addr().unwrap();
    drop(listener);

    let transport = retry_transport(closed_addr, 1);
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();

    let Fault::Fatal(msg) = err else {
        panic!("expected fatal connection refused error");
    };
    assert!(msg.contains("2 attempts"));
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("refused") || lower.contains("connect"),
        "expected root-cause detail in '{msg}'"
    );
}
