/*!
 * Hardening and edge-case integration tests for `BrokerServer` and
 * `BrokerClient`: terminal escape sanitization in error `Display`, slowloris
 * `io_timeout` and slot release, empty/control-char method and deeply nested
 * JSON rejection, `BrokerClient::call_with_timeout` total deadline enforcement,
 * and `BrokerClientError::ResponseTooLarge` fast-fail.
 */
use kalita_core::ports::{Cancel, Executor, Exit};
use kalita_host::{
    ActivePgidTracker, BashRunner, BrokerClient, BrokerClientError, BrokerConfig, BrokerHandler,
    BrokerRequest, BrokerRpcError, BrokerServer, MAX_BROKER_MESSAGE_BYTES, RunnerConfig,
    RuntimeDirConfig, SessionLayout,
};
use serde_json::{Value, json};
use std::{
    env,
    error::Error,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir_in;

type TestResult = Result<(), Box<dyn Error>>;

const HELPER_ENV: &str = "KALITA_BROKER_HARDENING_HELPER";

struct HardeningHandler {
    calls: AtomicUsize,
    delay: Duration,
}

impl HardeningHandler {
    fn new(delay: Duration) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            delay,
        }
    }
}

impl BrokerHandler for HardeningHandler {
    fn is_write_method(&self, _method: &str) -> bool {
        false
    }

    fn handle(&self, req: BrokerRequest) -> Result<Value, BrokerRpcError> {
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(json!({ "method": req.method, "calls": n }))
    }
}

fn read_all(file: &mut fs::File) -> io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    Ok(buf)
}

fn run_bash(runner: &BashRunner, layout: &SessionLayout, name: &str, cmd: &str) -> TestResult {
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let mut out = layout.create_out_file(name)?;
    let exit = runner.run(cmd, Duration::from_secs(15), out.try_clone()?, &cancel)?;
    let log = read_all(&mut out)?;
    assert_eq!(exit, Exit::Code(0), "bash '{name}' failed:\n{log}");
    Ok(())
}

fn read_json(path: &Path) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn send_raw(sock: &Path, payload: &[u8]) -> io::Result<Vec<u8>> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(payload)?;
    let mut out = Vec::new();
    stream.read_to_end(&mut out)?;
    Ok(out)
}

/// Child helper re-executed inside `BashRunner` for hardening tests.
/// No-op when invoked directly by `cargo test`.
#[test]
fn broker_hardening_subproc_helper() -> TestResult {
    let Ok(action) = env::var(HELPER_ENV) else {
        return Ok(());
    };
    let sock = PathBuf::from(env::var("KALITA_MEM_SOCK")?);
    let out_file = PathBuf::from(env::var("KALITA_HELPER_OUT")?);

    let payload = match action.as_str() {
        "slowloris" => {
            // Connect and send partial JSON without newline, then wait for the
            // broker's `io_timeout` to close the socket with EOF.
            let mut stream = UnixStream::connect(&sock)?;
            stream.set_read_timeout(Some(Duration::from_secs(3)))?;
            stream.set_write_timeout(Some(Duration::from_secs(3)))?;
            stream.write_all(b"{\"method\":\"read\"")?;
            let start = Instant::now();
            let mut buf = [0u8; 64];
            let read_res = stream.read(&mut buf);
            let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
            match read_res {
                Ok(0) => json!({ "closed": true, "elapsed_ms": elapsed_ms }),
                Ok(n) => json!({ "closed": false, "bytes": n, "elapsed_ms": elapsed_ms }),
                Err(err) => {
                    json!({ "closed": false, "err": err.to_string(), "elapsed_ms": elapsed_ms })
                }
            }
        }
        "empty_method" => {
            let raw = send_raw(&sock, b"{\"method\":\"\",\"params\":{}}\n")?;
            serde_json::from_slice::<Value>(&raw)?
        }
        "control_method" => {
            let raw = send_raw(&sock, b"{\"method\":\"read\\u0007\",\"params\":{}}\n")?;
            serde_json::from_slice::<Value>(&raw)?
        }
        "deep_json" => {
            // Exceeds serde_json's default 128-level recursion limit cleanly.
            let depth = 200usize;
            let mut body = b"{\"method\":\"read\",\"params\":".to_vec();
            body.extend(std::iter::repeat_n(b'[', depth));
            body.push(b'0');
            body.extend(std::iter::repeat_n(b']', depth));
            body.extend_from_slice(b"}\n");
            let raw = send_raw(&sock, &body)?;
            serde_json::from_slice::<Value>(&raw)?
        }
        "call_ok" => match BrokerClient::call(&sock, "read", json!({})) {
            Ok(result) => json!({ "ok": true, "result": result }),
            Err(err) => json!({ "ok": false, "error": err.to_string() }),
        },
        "call_short_timeout" => {
            match BrokerClient::call_with_timeout(
                &sock,
                "read",
                json!({}),
                Duration::from_millis(60),
            ) {
                Ok(result) => json!({ "ok": true, "result": result }),
                Err(BrokerClientError::Io(err)) => {
                    json!({ "ok": false, "timed_out": err.kind() == io::ErrorKind::TimedOut })
                }
                Err(err) => json!({ "ok": false, "error": err.to_string() }),
            }
        }
        other => return Err(format!("unknown helper action: {other}").into()),
    };

    fs::write(out_file, serde_json::to_vec(&payload)?)?;
    Ok(())
}

#[test]
fn error_display_sanitizes_ansi_osc52_and_bidi_sequences() {
    let hostile = "bad\x1b[31mred\x1b]52;c;YWJj\x07\u{202E}spoof\nnewline";

    let rpc_err = BrokerRpcError::new(format!("code\x1b[2J{hostile}"), hostile);
    let rpc_text = rpc_err.to_string();
    assert!(!rpc_text.contains('\x1b'));
    assert!(!rpc_text.contains('\x07'));
    assert!(!rpc_text.contains('\u{202E}'));
    assert!(!rpc_text.contains('\n'));
    assert!(!rpc_text.contains("YWJj"));

    let client_invalid = BrokerClientError::InvalidResponse(hostile.to_owned()).to_string();
    assert!(!client_invalid.contains('\x1b'));
    assert!(!client_invalid.contains('\x07'));
    assert!(!client_invalid.contains('\u{202E}'));
    assert!(!client_invalid.contains('\n'));
    assert!(!client_invalid.contains("YWJj"));

    let client_rpc = BrokerClientError::Rpc(rpc_err).to_string();
    assert!(!client_rpc.contains('\x1b'));
    assert!(!client_rpc.contains('\u{202E}'));
    assert!(!client_rpc.contains('\n'));
}

#[test]
fn slowloris_timeout_closes_stalled_connection_and_releases_slot() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let layout = SessionLayout::prepare(dir.path(), "broker_slowloris")?;
    let rt = dir.path().join("rt");
    fs::create_dir(&rt)?;

    let tracker = ActivePgidTracker::new();
    let handler = Arc::new(HardeningHandler::new(Duration::ZERO));
    let server = BrokerServer::start(
        tracker.clone(),
        BrokerConfig {
            io_timeout: Duration::from_millis(120),
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: None,
                fallback_temp_dir: Some(rt),
            },
            ..BrokerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn BrokerHandler>,
    )?;
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            active_pgids: Some(tracker),
            extra_env: vec![(
                "KALITA_MEM_SOCK".to_owned(),
                server.socket_path().to_string_lossy().into_owned(),
            )],
            ..RunnerConfig::default()
        },
    );

    let bin = env::current_exe()?;
    let out_slow = dir.path().join("slow.json");
    let out_ok = dir.path().join("ok.json");
    let cmd = format!(
        "set -e\n\
         {HELPER_ENV}=slowloris KALITA_HELPER_OUT='{}' '{}' --exact broker_hardening_subproc_helper --test-threads=1\n\
         {HELPER_ENV}=call_ok KALITA_HELPER_OUT='{}' '{}' --exact broker_hardening_subproc_helper --test-threads=1",
        out_slow.display(),
        bin.display(),
        out_ok.display(),
        bin.display(),
    );
    run_bash(&runner, &layout, "out/0001_slowloris.txt", &cmd)?;

    let slow_val = read_json(&out_slow)?;
    assert_eq!(slow_val["closed"], json!(true), "slowloris: {slow_val}");
    assert_eq!(read_json(&out_ok)?["ok"], json!(true));
    assert_eq!(handler.calls.load(Ordering::SeqCst), 1);

    server.shutdown();
    Ok(())
}

#[test]
fn empty_control_method_and_deeply_nested_json_are_rejected_cleanly() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let layout = SessionLayout::prepare(dir.path(), "broker_invalid_json")?;
    let rt = dir.path().join("rt");
    fs::create_dir(&rt)?;

    let tracker = ActivePgidTracker::new();
    let handler = Arc::new(HardeningHandler::new(Duration::ZERO));
    let server = BrokerServer::start(
        tracker.clone(),
        BrokerConfig {
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: None,
                fallback_temp_dir: Some(rt),
            },
            ..BrokerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn BrokerHandler>,
    )?;
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            active_pgids: Some(tracker),
            extra_env: vec![(
                "KALITA_MEM_SOCK".to_owned(),
                server.socket_path().to_string_lossy().into_owned(),
            )],
            ..RunnerConfig::default()
        },
    );

    let bin = env::current_exe()?;
    let out_empty = dir.path().join("empty.json");
    let out_ctrl = dir.path().join("ctrl.json");
    let out_deep = dir.path().join("deep.json");
    let out_ok = dir.path().join("ok.json");
    let cmd = format!(
        "set -e\n\
         {HELPER_ENV}=empty_method KALITA_HELPER_OUT='{}' '{}' --exact broker_hardening_subproc_helper --test-threads=1\n\
         {HELPER_ENV}=control_method KALITA_HELPER_OUT='{}' '{}' --exact broker_hardening_subproc_helper --test-threads=1\n\
         {HELPER_ENV}=deep_json KALITA_HELPER_OUT='{}' '{}' --exact broker_hardening_subproc_helper --test-threads=1\n\
         {HELPER_ENV}=call_ok KALITA_HELPER_OUT='{}' '{}' --exact broker_hardening_subproc_helper --test-threads=1",
        out_empty.display(),
        bin.display(),
        out_ctrl.display(),
        bin.display(),
        out_deep.display(),
        bin.display(),
        out_ok.display(),
        bin.display(),
    );
    run_bash(&runner, &layout, "out/0001_invalid.txt", &cmd)?;

    assert_eq!(read_json(&out_empty)?["code"], json!("invalid_request"));
    assert_eq!(read_json(&out_ctrl)?["code"], json!("invalid_request"));
    assert_eq!(read_json(&out_deep)?["code"], json!("invalid_request"));
    assert_eq!(read_json(&out_ok)?["ok"], json!(true));
    assert_eq!(handler.calls.load(Ordering::SeqCst), 1);

    server.shutdown();
    Ok(())
}

#[test]
fn client_call_with_timeout_enforces_total_deadline_on_slow_and_trickling_peers() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let layout = SessionLayout::prepare(dir.path(), "broker_timeout")?;
    let rt = dir.path().join("rt");
    fs::create_dir(&rt)?;

    // 1. Slow BrokerServer handler exceeds `call_with_timeout`.
    let tracker = ActivePgidTracker::new();
    let handler = Arc::new(HardeningHandler::new(Duration::from_millis(250)));
    let server = BrokerServer::start(
        tracker.clone(),
        BrokerConfig {
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: None,
                fallback_temp_dir: Some(rt),
            },
            ..BrokerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn BrokerHandler>,
    )?;
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            active_pgids: Some(tracker),
            extra_env: vec![(
                "KALITA_MEM_SOCK".to_owned(),
                server.socket_path().to_string_lossy().into_owned(),
            )],
            ..RunnerConfig::default()
        },
    );

    let bin = env::current_exe()?;
    let out_to = dir.path().join("to.json");
    let cmd = format!(
        "{HELPER_ENV}=call_short_timeout KALITA_HELPER_OUT='{}' '{}' --exact broker_hardening_subproc_helper --test-threads=1",
        out_to.display(),
        bin.display(),
    );
    run_bash(&runner, &layout, "out/0001_timeout.txt", &cmd)?;
    assert_eq!(read_json(&out_to)?["timed_out"], json!(true));
    server.shutdown();

    // 2. Trickling mock peer sends 1 byte every 25 ms; total deadline (100 ms)
    // must still expire instead of resetting per chunk.
    let trickle_sock = dir.path().join("trickle.sock");
    let listener = UnixListener::bind(&trickle_sock)?;
    let mock = thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let mut req_buf = [0u8; 256];
            let _ = conn.read(&mut req_buf);
            for _ in 0..20 {
                if conn.write_all(b"{").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    });

    let start = Instant::now();
    let res = BrokerClient::call_with_timeout(
        &trickle_sock,
        "read",
        json!({}),
        Duration::from_millis(100),
    );
    let elapsed = start.elapsed();
    let _ = mock.join();

    assert!(
        matches!(res, Err(BrokerClientError::Io(ref err)) if err.kind() == io::ErrorKind::TimedOut),
        "expected TimedOut on trickling peer, got {res:?}"
    );
    assert!(
        elapsed < Duration::from_millis(400),
        "total deadline did not cap trickling peer (elapsed {elapsed:?})"
    );
    Ok(())
}

#[test]
fn client_rejects_oversized_response_fast_at_max_bytes_without_newline() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let big_sock = dir.path().join("big.sock");
    let listener = UnixListener::bind(&big_sock)?;

    let mock = thread::spawn(move || {
        if let Ok((mut conn, _)) = listener.accept() {
            let mut req_buf = [0u8; 256];
            let _ = conn.read(&mut req_buf);
            // Send exactly `MAX_BROKER_MESSAGE_BYTES` without any newline:
            // client must fail fast with `ResponseTooLarge` without waiting.
            let payload = vec![b'a'; MAX_BROKER_MESSAGE_BYTES];
            let _ = conn.write_all(&payload);
            thread::sleep(Duration::from_millis(200));
        }
    });

    let res = BrokerClient::call_with_timeout(&big_sock, "read", json!({}), Duration::from_secs(2));
    let _ = mock.join();

    assert!(
        matches!(
            res,
            Err(BrokerClientError::ResponseTooLarge {
                max: MAX_BROKER_MESSAGE_BYTES
            })
        ),
        "expected ResponseTooLarge, got {res:?}"
    );
    Ok(())
}
