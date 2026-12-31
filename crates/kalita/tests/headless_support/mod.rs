/*!
 * Shared loopback HTTP/SSE mock server and isolated `TestEnv` harness for
 * end-to-end `kalita` CLI integration tests.
 */
use kalita_core::{Call, Finish, Record, Reply, Session, Usage, VERSION};
use kalita_host::{Journal, SessionLayout, TrustStore};
use kalita_provider::{AnthropicFormat, DEFAULT_SYSTEM_PROMPT, Format, bash_tool_schema};
use std::{
    collections::VecDeque,
    error::Error,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tempfile::TempDir;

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

    pub fn json_error(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "application/json".to_owned(),
            body: body.to_owned(),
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
        if head_end.is_some_and(|end| raw.len() >= end + content_len) {
            break;
        }
    }
    let split = head_end.unwrap_or(raw.len());
    CapturedRequest {
        raw_headers: String::from_utf8_lossy(&raw[..split]).into_owned(),
        body: String::from_utf8_lossy(&raw[split..]).into_owned(),
    }
}

/// Isolated temporary filesystem environment for running the compiled `kalita` binary.
pub struct TestEnv {
    _root: TempDir,
    pub project: PathBuf,
    pub home: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_state: PathBuf,
}

impl TestEnv {
    pub fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new()?;
        let base = fs::canonicalize(root.path())?;
        let project = base.join("project");
        let home = base.join("home");
        let xdg_config = base.join("xdg_config");
        let xdg_state = base.join("xdg_state");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&home)?;
        fs::create_dir_all(xdg_config.join("kalita"))?;
        fs::create_dir_all(&xdg_state)?;
        Ok(Self {
            _root: root,
            project,
            home,
            xdg_config,
            xdg_state,
        })
    }

    pub fn write_user_config(&self, toml: &str) -> Result<(), Box<dyn Error>> {
        fs::write(self.xdg_config.join("kalita").join("config.toml"), toml)?;
        Ok(())
    }

    pub fn trust_store_path(&self) -> PathBuf {
        self.xdg_state.join("kalita").join("trusted_repos.toml")
    }

    pub fn run_kalita(
        &self,
        args: &[&str],
        stdin_data: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> Result<Output, Box<dyn Error>> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kalita"));
        cmd.args(args)
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_STATE_HOME", &self.xdg_state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Some(data) = stdin_data {
                stdin.write_all(data.as_bytes())?;
            }
            drop(stdin);
        }
        Ok(child.wait_with_output()?)
    }
}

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

pub fn sse_anthropic_bash(id: &str, command: &str) -> MockResponse {
    let input_json = serde_json::json!({ "command": command }).to_string();
    let start = serde_json::json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": { "type": "tool_use", "id": id, "name": "bash", "input": {} }
    })
    .to_string();
    let delta = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": { "type": "input_json_delta", "partial_json": input_json }
    })
    .to_string();
    MockResponse::sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":40,"output_tokens":1}}}"#,
        ),
        ("content_block_start", &start),
        ("content_block_delta", &delta),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":15}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ])
}

pub fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn format_user_config(format: &str, base_url: &str, extra: &str) -> String {
    format!(
        r#"default_endpoint = "mock"
{extra}
[endpoint.mock]
format = "{format}"
base_url = "{base_url}"
model = "test-model"
window = 100000
"#
    )
}

pub fn assert_clean_stderr(stderr: &str) {
    assert!(
        !stderr.contains('\x1b'),
        "raw ESC leaked to stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains('\u{202e}'),
        "raw BiDi leaked to stderr: {stderr:?}"
    );
}

pub fn config_path_for(project: &Path) -> PathBuf {
    project.join(".kalita").join("config.toml")
}

pub fn seed_crashed_session(env: &TestEnv, session_id: &str) -> Result<(), Box<dyn Error>> {
    let layout = SessionLayout::prepare(&env.project, session_id)?;
    TrustStore::new(env.trust_store_path())?.record(&env.project)?;
    let mut journal = Journal::open(&layout)?.journal;
    let fmt = AnthropicFormat;
    let session = Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "test-model".to_owned(),
        root: env.project.to_string_lossy().into_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    };
    let call = Call {
        id: "toolu_crash".to_owned(),
        command: Ok("touch must_not_rerun.txt".to_owned()),
        timeout_s: None,
        label: Some("crash".to_owned()),
    };
    let reply = Reply {
        items: vec![serde_json::json!({
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "toolu_crash",
                "name": "bash",
                "input": { "command": "touch must_not_rerun.txt" }
            }]
        })],
        text: String::new(),
        calls: vec![call],
        finish: Finish::Complete,
        usage: Usage::default(),
    };
    journal.append(&[
        Record::Open(session),
        Record::User {
            text: "start".to_owned(),
            item: fmt.user("start"),
            human: true,
            at: 1_000,
        },
        Record::Ask {
            ticket: 0,
            meter: None,
        },
        Record::Reply(reply),
        Record::Begin {
            ticket: 1,
            out: "out/0001_crash.txt".to_owned(),
        },
    ])?;
    Ok(())
}
