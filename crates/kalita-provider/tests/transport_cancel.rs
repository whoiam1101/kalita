/*!
 * Cooperative cancellation and handshake-timeout integration tests for
 * `Transport` against local loopback (`127.0.0.1:0`) mock servers using `mpsc`
 * synchronization: pre-cancel, stalled TTFT headers, parked mid-SSE stream,
 * stalled error body, long `Retry-After` backoff, stalled TLS handshake
 * (both cancel and `connect_timeout`), and slow legitimate TTFT > `connect_timeout`.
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
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

fn cancel_transport(base_url: String) -> Transport {
    let mut cfg = TransportConfig::default();
    cfg.max_retries = 3;
    cfg.base_backoff = Duration::from_millis(5);
    cfg.max_backoff = Duration::from_secs(30);
    cfg.cancel_poll_interval = Duration::from_millis(5);
    match Transport::with_config(mock_endpoint(base_url), cfg) {
        Ok(t) => t,
        Err(err) => panic!("failed to initialize test transport: {err}"),
    }
}

fn http_url(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

#[test]
fn pre_cancelled_request_returns_immediately_without_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();

    let transport = cancel_transport(http_url(addr));
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(true));

    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    assert!(matches!(err, Fault::Fatal(msg) if msg.contains("cancelled")));
    assert!(listener.accept().is_err());
}

#[test]
fn cancel_within_200ms_during_stalled_headers_ttft() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_stop_srv = Arc::clone(&server_stop);
    let (ready_tx, ready_rx) = mpsc::channel();

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let _ = ready_tx.send(());
        while !server_stop_srv.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
    });

    let transport = cancel_transport(http_url(addr));
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let cancel_at = Arc::new(Mutex::new(None::<Instant>));
    let cancel_at_trig = Arc::clone(&cancel_at);

    let trigger = thread::spawn(move || {
        ready_rx.recv().unwrap();
        *cancel_at_trig.lock().unwrap() = Some(Instant::now());
        cancel_trigger.store(true, Ordering::Release);
    });

    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    assert!(matches!(err, Fault::Fatal(msg) if msg.contains("cancelled")));
    let elapsed = cancel_at.lock().unwrap().unwrap().elapsed();

    server_stop.store(true, Ordering::Release);
    trigger.join().unwrap();
    srv.join().unwrap();

    assert!(
        elapsed < Duration::from_millis(200),
        "TTFT cancellation took {elapsed:?}, expected < 200ms"
    );
}

#[test]
fn cancel_within_200ms_during_parked_stalled_mid_sse_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_stop_srv = Arc::clone(&server_stop);

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let first = "event: delta\ndata: hello\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
            first.len(),
            first
        );
        stream.write_all(resp.as_bytes()).unwrap();
        stream.flush().unwrap();
        while !server_stop_srv.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
    });

    let transport = cancel_transport(http_url(addr));
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let cancel_at = Arc::new(Mutex::new(None::<Instant>));
    let cancel_at_trig = Arc::clone(&cancel_at);
    let (saw_text_tx, saw_text_rx) = mpsc::channel();

    // Wait until `stream_sse_body` finishes handling the first chunk and parks in Poll::Pending.
    let trigger = thread::spawn(move || {
        saw_text_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(15));
        *cancel_at_trig.lock().unwrap() = Some(Instant::now());
        cancel_trigger.store(true, Ordering::Release);
    });

    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let err = transport
        .ask(&req, &cancel, &move |ev| {
            if matches!(ev, Live::Text(_)) {
                let _ = saw_text_tx.send(());
            }
        })
        .unwrap_err();
    assert!(matches!(err, Fault::Fatal(msg) if msg.contains("cancelled")));
    let elapsed = cancel_at.lock().unwrap().unwrap().elapsed();

    server_stop.store(true, Ordering::Release);
    trigger.join().unwrap();
    srv.join().unwrap();

    assert!(
        elapsed < Duration::from_millis(200),
        "mid-SSE cancellation took {elapsed:?}, expected < 200ms"
    );
}

#[test]
fn cancel_within_200ms_during_long_retry_after_backoff() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (sent_tx, sent_rx) = mpsc::channel();

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let _ = read_http_request(&mut stream);
        stream
            .write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait",
            )
            .unwrap();
        stream.flush().unwrap();
        drop(stream);
        let _ = sent_tx.send(());
    });

    let transport = cancel_transport(http_url(addr));
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let cancel_at = Arc::new(Mutex::new(None::<Instant>));
    let cancel_at_trig = Arc::clone(&cancel_at);

    let trigger = thread::spawn(move || {
        sent_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(15));
        *cancel_at_trig.lock().unwrap() = Some(Instant::now());
        cancel_trigger.store(true, Ordering::Release);
    });

    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    assert!(matches!(err, Fault::Fatal(msg) if msg.contains("cancelled")));
    let elapsed = cancel_at.lock().unwrap().unwrap().elapsed();

    trigger.join().unwrap();
    srv.join().unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_millis(200),
        "Retry-After backoff cancellation took {elapsed:?}, expected < 200ms"
    );
}

#[test]
fn cancel_within_200ms_during_stalled_error_body_read() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_stop_srv = Arc::clone(&server_stop);
    let (sent_tx, sent_rx) = mpsc::channel();

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        // Declare Content-Length: 5000 but send only 5 bytes and stall.
        stream
            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5000\r\n\r\nerror")
            .unwrap();
        stream.flush().unwrap();
        let _ = sent_tx.send(());
        while !server_stop_srv.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
    });

    let transport = cancel_transport(http_url(addr));
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let cancel_at = Arc::new(Mutex::new(None::<Instant>));
    let cancel_at_trig = Arc::clone(&cancel_at);

    let trigger = thread::spawn(move || {
        sent_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(15));
        *cancel_at_trig.lock().unwrap() = Some(Instant::now());
        cancel_trigger.store(true, Ordering::Release);
    });

    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    assert!(matches!(err, Fault::Fatal(msg) if msg.contains("cancelled")));
    let elapsed = cancel_at.lock().unwrap().unwrap().elapsed();

    server_stop.store(true, Ordering::Release);
    trigger.join().unwrap();
    srv.join().unwrap();

    assert!(
        elapsed < Duration::from_millis(200),
        "stalled error-body cancellation took {elapsed:?}, expected < 200ms"
    );
}

#[test]
fn stalled_tls_handshake_cancels_within_200ms_and_honors_connect_timeout() {
    // Part A: cancellation aborts a stalled TLS handshake within 200 ms.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_stop_srv = Arc::clone(&server_stop);
    let (accepted_tx, accepted_rx) = mpsc::channel();

    let srv = thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        let _ = accepted_tx.send(());
        while !server_stop_srv.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
    });

    let transport = cancel_transport(format!("https://{addr}"));
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let cancel_at = Arc::new(Mutex::new(None::<Instant>));
    let cancel_at_trig = Arc::clone(&cancel_at);

    let trigger = thread::spawn(move || {
        accepted_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(15));
        *cancel_at_trig.lock().unwrap() = Some(Instant::now());
        cancel_trigger.store(true, Ordering::Release);
    });

    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    assert!(matches!(err, Fault::Fatal(msg) if msg.contains("cancelled")));
    let elapsed = cancel_at.lock().unwrap().unwrap().elapsed();

    server_stop.store(true, Ordering::Release);
    trigger.join().unwrap();
    srv.join().unwrap();

    assert!(
        elapsed < Duration::from_millis(200),
        "TLS handshake cancellation took {elapsed:?}, expected < 200ms"
    );

    // Part B: without Cancel, connect_timeout aborts a stalled TLS handshake promptly.
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let timeout_stop = Arc::new(AtomicBool::new(false));
    let timeout_stop_srv = Arc::clone(&timeout_stop);
    let srv2 = thread::spawn(move || {
        let (_stream, _) = listener2.accept().unwrap();
        while !timeout_stop_srv.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
    });

    let mut cfg = TransportConfig::default();
    cfg.max_retries = 0;
    cfg.connect_timeout = Duration::from_millis(60);
    let transport2 =
        Transport::with_config(mock_endpoint(format!("https://{addr2}")), cfg).unwrap();
    let cancel2: Cancel = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let err2 = transport2.ask(&req, &cancel2, &|_| {}).unwrap_err();
    let elapsed2 = started.elapsed();

    timeout_stop.store(true, Ordering::Release);
    srv2.join().unwrap();

    assert!(matches!(err2, Fault::Fatal(msg) if msg.contains("timed out")));
    assert!(
        elapsed2 < Duration::from_millis(500),
        "TLS handshake timeout took {elapsed2:?}, expected < 500ms"
    );
}

#[test]
fn slow_legitimate_ttft_longer_than_connect_timeout_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        // Deliberately delay headers longer than connect_timeout (60ms).
        thread::sleep(Duration::from_millis(140));
        let sse = "event: delta\ndata: slow-ok\n\nevent: done\ndata: {}\n\n";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse.len(),
            sse
        );
        stream.write_all(resp.as_bytes()).unwrap();
    });

    let mut cfg = TransportConfig::default();
    cfg.max_retries = 0;
    cfg.connect_timeout = Duration::from_millis(60);
    let transport = Transport::with_config(mock_endpoint(http_url(addr)), cfg).unwrap();
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    let reply = transport.ask(&req, &cancel, &|_| {}).unwrap();
    srv.join().unwrap();
    assert_eq!(reply.text, "slow-ok");
}

#[test]
fn stalled_error_body_respects_error_body_timeout_without_cancel() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(AtomicBool::new(false));
    let server_stop_srv = Arc::clone(&server_stop);

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 5000\r\n\r\npartial-err")
            .unwrap();
        stream.flush().unwrap();
        while !server_stop_srv.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(10));
        }
    });

    let mut cfg = TransportConfig::default();
    cfg.max_retries = 0;
    cfg.error_body_timeout = Duration::from_millis(50);
    let transport = Transport::with_config(mock_endpoint(http_url(addr)), cfg).unwrap();
    let session = sample_session();
    let req = Request {
        session: &session,
        context: &[],
        edited: false,
    };
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let err = transport.ask(&req, &cancel, &|_| {}).unwrap_err();
    let elapsed = started.elapsed();

    server_stop.store(true, Ordering::Release);
    srv.join().unwrap();

    assert_eq!(err, Fault::Rejected("partial-err".to_owned()));
    assert!(
        elapsed < Duration::from_millis(400),
        "error_body_timeout took {elapsed:?}, expected < 400ms"
    );
}
