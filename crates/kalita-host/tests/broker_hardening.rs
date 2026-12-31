/*!
 * Hardening and edge-case integration tests for `BrokerServer` and
 * `BrokerClient`: terminal escape sanitization in error `Display`, slowloris
 * `io_timeout` and slot release, blocking handler isolation from `io_timeout`
 * and `shutdown`, empty/control-char method and deeply nested JSON rejection,
 * `BrokerClient::call_with_timeout` total deadline enforcement, and
 * `BrokerClientError::ResponseTooLarge` fast-fail.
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
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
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

struct BlockingHandler {
    entered_tx: Mutex<Option<mpsc::Sender<()>>>,
    release: Arc<(Mutex<bool>, Condvar)>,
}

impl BrokerHandler for BlockingHandler {
    fn is_write_method(&self, _method: &str) -> bool {
        false
    }

    fn handle(&self, req: BrokerRequest) -> Result<Value, BrokerRpcError> {
        assert_ne!(req.method, "panic", "simulated handler panic");
        if let Some(tx) = self
            .entered_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = tx.send(());
        }
        let (lock, cvar) = &*self.release;
        let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = cvar.wait_timeout_while(guard, Duration::from_secs(10), |released| !*released);
        Ok(json!({ "unblocked": true }))
    }
}

struct ReleaseGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ReleaseGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cvar.notify_all();
    }
}

struct CancelGuard(Cancel);

impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn wait_for_file(path: &Path, limit: Duration) {
    let deadline = Instant::now() + limit;
    while !path.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

fn helper_cmd(bin: &Path, action: &str, out: &Path) -> String {
    format!(
        "{HELPER_ENV}={action} KALITA_HELPER_OUT='{}' '{}' --exact broker_hardening_subproc_helper --test-threads=1",
        out.display(),
        bin.display(),
    )
}

fn start_server_and_runner(
    dir: &Path,
    name: &str,
    io_timeout: Duration,
    handler: Arc<dyn BrokerHandler>,
) -> Result<(SessionLayout, BrokerServer, BashRunner), Box<dyn Error>> {
    let layout = SessionLayout::prepare(dir, name)?;
    let rt = dir.join(format!("rt_{name}"));
    fs::create_dir(&rt)?;
    let tracker = ActivePgidTracker::new();
    let server = BrokerServer::start(
        tracker.clone(),
        BrokerConfig {
            io_timeout,
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: None,
                fallback_temp_dir: Some(rt),
            },
            ..BrokerConfig::default()
        },
        handler,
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
    Ok((layout, server, runner))
}

fn probe_slowloris(sock: &Path) -> io::Result<Value> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(b"{\"method\":\"read\"")?;
    let start = Instant::now();
    let mut buf = [0u8; 64];
    let read_res = stream.read(&mut buf);
    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(match read_res {
        Ok(0) => json!({ "closed": true, "elapsed_ms": elapsed_ms }),
        Ok(n) => json!({ "closed": false, "bytes": n, "elapsed_ms": elapsed_ms }),
        Err(err) => json!({ "closed": false, "err": err.to_string(), "elapsed_ms": elapsed_ms }),
    })
}

fn run_bash(runner: &BashRunner, layout: &SessionLayout, name: &str, cmd: &str) -> TestResult {
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let mut out = layout.create_out_file(name)?;
    let exit = runner.run(cmd, Duration::from_secs(15), out.try_clone()?, &cancel)?;
    out.seek(SeekFrom::Start(0))?;
    let mut log = String::new();
    out.read_to_string(&mut log)?;
    assert_eq!(exit, Exit::Code(0), "bash '{name}' failed:\n{log}");
    Ok(())
}

fn read_json(path: &Path) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn send_json(sock: &Path, payload: &[u8]) -> Result<Value, Box<dyn Error>> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(payload)?;
    let mut out = Vec::new();
    stream.read_to_end(&mut out)?;
    Ok(serde_json::from_slice(&out)?)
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
        "slowloris" => probe_slowloris(&sock)?,
        "block_and_slowloris" => {
            let go_file = PathBuf::from(env::var("KALITA_HELPER_GO")?);
            let panic_resp = send_json(&sock, b"{\"method\":\"panic\",\"params\":{}}\n")?;
            let sock_bg = sock.clone();
            let blocker = thread::spawn(move || -> io::Result<()> {
                let mut stream = UnixStream::connect(&sock_bg)?;
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                stream.set_write_timeout(Some(Duration::from_secs(3)))?;
                stream.write_all(b"{\"method\":\"block\",\"params\":{}}\n")?;
                let _ = stream.read(&mut [0u8; 64]);
                Ok(())
            });
            wait_for_file(&go_file, Duration::from_secs(5));
            let result = json!({ "panic": panic_resp, "slowloris": probe_slowloris(&sock)? });
            let tmp_out = out_file.with_extension("tmp");
            fs::write(&tmp_out, serde_json::to_vec(&result)?)?;
            fs::rename(&tmp_out, &out_file)?;
            let _ = blocker.join();
            return Ok(());
        }
        "empty_method" => send_json(&sock, b"{\"method\":\"\",\"params\":{}}\n")?,
        "control_method" => send_json(&sock, b"{\"method\":\"read\\u0007\",\"params\":{}}\n")?,
        "deep_json" => {
            // Exceeds serde_json's default 128-level recursion limit cleanly.
            let mut body = b"{\"method\":\"read\",\"params\":".to_vec();
            body.extend(std::iter::repeat_n(b'[', 200));
            body.push(b'0');
            body.extend(std::iter::repeat_n(b']', 200));
            body.extend_from_slice(b"}\n");
            send_json(&sock, &body)?
        }
        "call_ok" => match BrokerClient::call(&sock, "read", json!({})) {
            Ok(result) => json!({ "ok": true, "result": result }),
            Err(err) => json!({ "ok": false, "error": err.to_string() }),
        },
        "call_short_timeout" => match BrokerClient::call_with_timeout(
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
        },
        other => return Err(format!("unknown helper action: {other}").into()),
    };

    fs::write(out_file, serde_json::to_vec(&payload)?)?;
    Ok(())
}

#[test]
fn error_display_sanitizes_ansi_osc52_and_bidi_sequences() {
    let hostile = "bad\x1b[31mred\x1b]52;c;YWJj\x07\u{202E}spoof\nnewline";
    let rpc_err = BrokerRpcError::new(format!("code\x1b[2J{hostile}"), hostile);
    let rendered = [
        rpc_err.to_string(),
        BrokerClientError::InvalidResponse(hostile.to_owned()).to_string(),
        BrokerClientError::Rpc(rpc_err).to_string(),
    ];
    for text in rendered {
        for forbidden in ["\x1b", "\x07", "\u{202E}", "\n", "YWJj"] {
            assert!(!text.contains(forbidden), "unsanitized output: {text:?}");
        }
    }
}

#[test]
fn slowloris_timeout_closes_stalled_connection_and_releases_slot() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let handler = Arc::new(HardeningHandler {
        calls: AtomicUsize::new(0),
        delay: Duration::ZERO,
    });
    let (layout, server, runner) = start_server_and_runner(
        dir.path(),
        "broker_slowloris",
        Duration::from_millis(120),
        Arc::clone(&handler) as Arc<dyn BrokerHandler>,
    )?;

    let bin = env::current_exe()?;
    let out_slow = dir.path().join("slow.json");
    let out_ok = dir.path().join("ok.json");
    let cmd = format!(
        "set -e\n{}\n{}",
        helper_cmd(&bin, "slowloris", &out_slow),
        helper_cmd(&bin, "call_ok", &out_ok),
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
fn blocking_handler_does_not_starve_io_timeout_or_shutdown() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let (entered_tx, entered_rx) = mpsc::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_guard = ReleaseGuard(Arc::clone(&release));
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let _cancel_guard = CancelGuard(Arc::clone(&cancel));
    let handler = Arc::new(BlockingHandler {
        entered_tx: Mutex::new(Some(entered_tx)),
        release,
    });
    let (layout, server, runner) = start_server_and_runner(
        dir.path(),
        "broker_blocking",
        Duration::from_millis(120),
        handler,
    )?;
    let sock_path = server.socket_path().to_path_buf();
    let nonce_dir = sock_path.parent().ok_or("missing parent")?.to_path_buf();
    let (go_file, out_file) = (dir.path().join("go"), dir.path().join("block_slow.json"));
    let cmd = format!(
        "KALITA_HELPER_GO='{}' {}",
        go_file.display(),
        helper_cmd(&env::current_exe()?, "block_and_slowloris", &out_file),
    );
    let out_log = layout.create_out_file("out/0001_blocking.txt")?;
    let bg = thread::spawn(move || runner.run(&cmd, Duration::from_secs(15), out_log, &cancel));

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|err| format!("blocking handler never entered: {err}"))?;
    fs::write(&go_file, b"go")?;
    wait_for_file(&out_file, Duration::from_secs(5));

    let res = read_json(&out_file)?;
    assert_eq!(res["panic"]["ok"], json!(false), "panic resp: {res}");
    assert_eq!(res["panic"]["code"], json!("internal"), "panic resp: {res}");
    assert_eq!(res["slowloris"]["closed"], json!(true), "slowloris: {res}");
    assert!(
        res["slowloris"]["elapsed_ms"].as_u64().unwrap_or(u64::MAX) < 1500,
        "slowloris timeout delayed by blocked handler: {res}"
    );

    let shutdown_start = Instant::now();
    server.shutdown();
    let shutdown_elapsed = shutdown_start.elapsed();
    assert!(
        shutdown_elapsed < Duration::from_secs(2),
        "BrokerServer::shutdown deadlocked on blocked handler ({shutdown_elapsed:?})"
    );
    assert!(!sock_path.exists(), "broker.sock not removed on shutdown");
    assert!(!nonce_dir.exists(), "runtime dir not removed on shutdown");

    drop(release_guard);
    let exit = bg.join().map_err(|_| "runner thread panicked")??;
    assert_eq!(exit, Exit::Code(0));
    Ok(())
}

#[test]
fn empty_control_method_and_deeply_nested_json_are_rejected_cleanly() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let handler = Arc::new(HardeningHandler {
        calls: AtomicUsize::new(0),
        delay: Duration::ZERO,
    });
    let (layout, server, runner) = start_server_and_runner(
        dir.path(),
        "broker_invalid_json",
        BrokerConfig::default().io_timeout,
        Arc::clone(&handler) as Arc<dyn BrokerHandler>,
    )?;

    let bin = env::current_exe()?;
    let out_empty = dir.path().join("empty.json");
    let out_ctrl = dir.path().join("ctrl.json");
    let out_deep = dir.path().join("deep.json");
    let out_ok = dir.path().join("ok.json");
    let cmd = format!(
        "set -e\n{}\n{}\n{}\n{}",
        helper_cmd(&bin, "empty_method", &out_empty),
        helper_cmd(&bin, "control_method", &out_ctrl),
        helper_cmd(&bin, "deep_json", &out_deep),
        helper_cmd(&bin, "call_ok", &out_ok),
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
    // 1. Slow BrokerServer handler exceeds `call_with_timeout`.
    let handler = Arc::new(HardeningHandler {
        calls: AtomicUsize::new(0),
        delay: Duration::from_millis(250),
    });
    let (layout, server, runner) = start_server_and_runner(
        dir.path(),
        "broker_timeout",
        BrokerConfig::default().io_timeout,
        Arc::clone(&handler) as Arc<dyn BrokerHandler>,
    )?;

    let bin = env::current_exe()?;
    let out_to = dir.path().join("to.json");
    let cmd = helper_cmd(&bin, "call_short_timeout", &out_to);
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
