/*!
 * Shared loopback HTTP/1.1 + SSE mock provider (`127.0.0.1:0`) used by both
 * headless and interactive PTY `kalita` binary integration tests.
 */
use std::{
    collections::VecDeque,
    error::Error,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// Captured HTTP request received by [`MockServer`].
#[derive(Clone, Debug)]
pub struct CapturedRequest {
    pub raw_headers: String,
    pub body: String,
}

/// Scripted HTTP response emitted by [`MockServer`].
#[derive(Clone, Debug)]
pub struct MockResponse {
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

impl MockResponse {
    /// Build a `200 text/event-stream` response from `(event, data)` pairs.
    #[must_use]
    pub fn sse(events: &[(&str, &str)]) -> Self {
        let mut body = String::new();
        for (event, data) in events {
            if !event.is_empty() {
                body.push_str("event: ");
                body.push_str(event);
                body.push('\n');
            }
            body.push_str("data: ");
            body.push_str(data);
            body.push_str("\n\n");
        }
        Self {
            status: 200,
            content_type: "text/event-stream".to_owned(),
            body,
        }
    }
}

/// Loopback HTTP/1.1 mock server serving a deterministic queue of responses.
pub struct MockServer {
    addr: SocketAddr,
    base_url: String,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    pub fn start(responses: Vec<MockResponse>) -> Result<Self, Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}/v1");
        let expected = responses.len();
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));

        let cap_clone = Arc::clone(&captured);
        let q_clone = Arc::clone(&queue);
        let shut_clone = Arc::clone(&shutdown);
        let done_clone = Arc::clone(&done);
        let handle = thread::spawn(move || {
            let mut served = 0usize;
            while !shut_clone.load(Ordering::Acquire) && (expected == 0 || served < expected) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if shut_clone.load(Ordering::Acquire) {
                    break;
                }
                let req = read_http_request(&mut stream);
                if let Ok(mut guard) = cap_clone.lock() {
                    guard.push(req);
                }
                let next = q_clone.lock().ok().and_then(|mut g| g.pop_front());
                if let Some(resp) = next {
                    let wire = format!(
                        "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.status,
                        resp.content_type,
                        resp.body.len(),
                        resp.body
                    );
                    let _ = stream.write_all(wire.as_bytes());
                    let _ = stream.flush();
                }
                served += 1;
            }
            done_clone.store(true, Ordering::Release);
        });

        Ok(Self {
            addr,
            base_url,
            captured,
            shutdown,
            done,
            handle: Some(handle),
        })
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn stop_and_join(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        self.shutdown.store(true, Ordering::Release);
        if !self.done.load(Ordering::Acquire) {
            let _ = TcpStream::connect(self.addr);
        }
        let _ = handle.join();
    }

    #[must_use]
    pub fn finish(mut self) -> Vec<CapturedRequest> {
        self.stop_and_join();
        self.captured.lock().map_or_default(|g| g.clone())
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn read_http_request(stream: &mut TcpStream) -> CapturedRequest {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let (mut raw, mut buf, mut head_end, mut content_len) = (Vec::new(), [0u8; 4096], None, 0usize);
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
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
                if head_end.is_some_and(|end| raw.len() >= end.saturating_add(content_len)) {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let split = head_end.unwrap_or(raw.len());
    CapturedRequest {
        raw_headers: String::from_utf8_lossy(&raw[..split]).into_owned(),
        body: String::from_utf8_lossy(&raw[split..]).into_owned(),
    }
}

/// Build an Anthropic SSE stream emitting a single assistant text reply.
#[must_use]
pub fn sse_anthropic_text(text: &str, stop_reason: &str) -> MockResponse {
    let delta = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": { "type": "text_delta", "text": text }
    })
    .to_string();
    let msg_delta = serde_json::json!({
        "type": "message_delta",
        "delta": { "stop_reason": stop_reason },
        "usage": { "output_tokens": 10 }
    })
    .to_string();
    MockResponse::sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":50,"output_tokens":1}}}"#,
        ),
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        ("content_block_delta", &delta),
        ("message_delta", &msg_delta),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ])
}
