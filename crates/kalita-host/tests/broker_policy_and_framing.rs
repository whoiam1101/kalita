/*!
 * Integration tests for `BrokerServer` policy, write quotas, NDJSON framing
 * bounds, and strict concurrency serialization: `read_only` mode, per-call and
 * per-session write quotas (including reset across `bash` calls and bounding
 * failing writes), oversized/malformed requests and oversized responses, and
 * concurrent background subshells sharing one active `bash` PGID.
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
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};
use tempfile::tempdir_in;

type TestResult = Result<(), Box<dyn Error>>;

const HELPER_ENV: &str = "KALITA_BROKER_POLICY_HELPER";

struct PolicyHandler {
    read_calls: AtomicUsize,
    write_calls: AtomicUsize,
    write_delay: Duration,
    in_flight: AtomicUsize,
    overlap_detected: AtomicBool,
    write_log: Mutex<Vec<Value>>,
}

impl PolicyHandler {
    fn new(write_delay: Duration) -> Self {
        Self {
            read_calls: AtomicUsize::new(0),
            write_calls: AtomicUsize::new(0),
            write_delay,
            in_flight: AtomicUsize::new(0),
            overlap_detected: AtomicBool::new(false),
            write_log: Mutex::new(Vec::new()),
        }
    }
}

impl BrokerHandler for PolicyHandler {
    fn is_write_method(&self, method: &str) -> bool {
        matches!(method, "write" | "write_fail")
    }

    fn handle(&self, req: BrokerRequest) -> Result<Value, BrokerRpcError> {
        match req.method.as_str() {
            "read" => {
                let n = self.read_calls.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({ "reads": n }))
            }
            "big_read" => Ok(json!({ "blob": "x".repeat(MAX_BROKER_MESSAGE_BYTES + 1024) })),
            "write" => {
                if self.in_flight.fetch_add(1, Ordering::SeqCst) != 0 {
                    self.overlap_detected.store(true, Ordering::SeqCst);
                }
                if !self.write_delay.is_zero() {
                    thread::sleep(self.write_delay);
                }
                let n = self.write_calls.fetch_add(1, Ordering::SeqCst) + 1;
                self.write_log
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(req.params);
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(json!({ "writes": n }))
            }
            "write_fail" => {
                self.write_calls.fetch_add(1, Ordering::SeqCst);
                Err(BrokerRpcError::invalid_request("simulated write failure"))
            }
            other => Err(BrokerRpcError::not_found(format!("unknown method {other}"))),
        }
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

fn send_raw_and_read_line(
    sock: &Path,
    payload: &[u8],
    shutdown_write: bool,
) -> io::Result<Vec<u8>> {
    let mut stream = UnixStream::connect(sock)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let _ = stream.write_all(payload);
    if shutdown_write {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    let mut out = Vec::new();
    let _ = stream.read_to_end(&mut out);
    Ok(out)
}

/// Child helper re-executed inside `BashRunner` for policy, framing, and
/// concurrency tests. No-op when invoked directly by `cargo test`.
#[test]
fn broker_policy_subproc_helper() -> TestResult {
    let Ok(action) = env::var(HELPER_ENV) else {
        return Ok(());
    };
    let sock = PathBuf::from(env::var("KALITA_MEM_SOCK")?);
    let out_file = PathBuf::from(env::var("KALITA_HELPER_OUT")?);

    let payload = match action.as_str() {
        "call" => {
            let method = env::var("KALITA_HELPER_METHOD")?;
            let params: Value = match env::var("KALITA_HELPER_PARAMS") {
                Ok(raw) => serde_json::from_str(&raw)?,
                Err(_) => json!({}),
            };
            match BrokerClient::call(&sock, &method, params) {
                Ok(result) => json!({ "ok": true, "result": result }),
                Err(BrokerClientError::Rpc(err)) => {
                    json!({ "ok": false, "kind": "rpc", "code": err.code, "error": err.message })
                }
                Err(BrokerClientError::RequestTooLarge { max, actual }) => {
                    json!({ "ok": false, "kind": "request_too_large", "max": max, "actual": actual })
                }
                Err(err) => json!({ "ok": false, "kind": "other", "error": err.to_string() }),
            }
        }
        "oversized_client" => {
            let huge = json!({ "blob": "a".repeat(MAX_BROKER_MESSAGE_BYTES + 128) });
            match BrokerClient::call(&sock, "read", huge) {
                Err(BrokerClientError::RequestTooLarge { max, .. }) => {
                    json!({ "ok": false, "kind": "request_too_large", "max": max })
                }
                other => {
                    json!({ "ok": false, "kind": "unexpected", "detail": format!("{other:?}") })
                }
            }
        }
        "raw_oversized" => {
            let mut body = b"{\"method\":\"read\",\"params\":{\"blob\":\"".to_vec();
            body.resize(MAX_BROKER_MESSAGE_BYTES + 1024, b'x');
            body.extend_from_slice(b"\"}}\n");
            let raw = send_raw_and_read_line(&sock, &body, false)?;
            serde_json::from_slice::<Value>(&raw)?
        }
        "raw_malformed" => {
            let raw = send_raw_and_read_line(&sock, b"{not valid json\n", false)?;
            serde_json::from_slice::<Value>(&raw)?
        }
        "raw_truncated" => {
            let raw = send_raw_and_read_line(&sock, b"{\"method\":\"read\",\"params\":{}}", true)?;
            serde_json::from_slice::<Value>(&raw)?
        }
        other => return Err(format!("unknown helper action: {other}").into()),
    };

    fs::write(out_file, serde_json::to_vec(&payload)?)?;
    Ok(())
}

fn helper_call_cmd(bin: &Path, out: &Path, method: &str, params_json: &str) -> String {
    format!(
        "{HELPER_ENV}=call KALITA_HELPER_METHOD='{method}' KALITA_HELPER_PARAMS='{params_json}' \
         KALITA_HELPER_OUT='{}' '{}' --exact broker_policy_subproc_helper --test-threads=1",
        out.display(),
        bin.display()
    )
}

fn read_json(path: &Path) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

#[test]
fn read_only_broker_allows_reads_and_rejects_writes_without_invoking_handler() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let layout = SessionLayout::prepare(dir.path(), "broker_ro")?;
    let rt = dir.path().join("rt");
    fs::create_dir(&rt)?;

    let tracker = ActivePgidTracker::new();
    let handler = Arc::new(PolicyHandler::new(Duration::ZERO));
    let server = BrokerServer::start(
        tracker.clone(),
        BrokerConfig {
            read_only: true,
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
    let read_out = dir.path().join("r.json");
    let write_out = dir.path().join("w.json");
    let cmd = format!(
        "set -e\n{}\n{}",
        helper_call_cmd(&bin, &read_out, "read", "{}"),
        helper_call_cmd(&bin, &write_out, "write", "{}"),
    );
    run_bash(&runner, &layout, "out/0001_ro.txt", &cmd)?;

    assert_eq!(read_json(&read_out)?["ok"], json!(true));
    assert_eq!(read_json(&write_out)?["ok"], json!(false));
    assert_eq!(read_json(&write_out)?["code"], json!("read_only"));
    assert_eq!(handler.read_calls.load(Ordering::SeqCst), 1);
    assert_eq!(handler.write_calls.load(Ordering::SeqCst), 0);

    server.shutdown();
    Ok(())
}

#[test]
fn write_quotas_enforce_per_call_reset_between_calls_and_cap_session_total() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let layout = SessionLayout::prepare(dir.path(), "broker_quota")?;
    let rt = dir.path().join("rt");
    fs::create_dir(&rt)?;

    let tracker = ActivePgidTracker::new();
    let handler = Arc::new(PolicyHandler::new(Duration::ZERO));
    let server = BrokerServer::start(
        tracker.clone(),
        BrokerConfig {
            max_writes_per_call: 2,
            max_writes_per_session: 3,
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
    // Call 1: one failing write + one normal write consume 2/2 per-call quota;
    // third write is rejected with `quota_exceeded`, while reads still pass.
    let c1_w1 = dir.path().join("c1_w1.json");
    let c1_w2 = dir.path().join("c1_w2.json");
    let c1_w3 = dir.path().join("c1_w3.json");
    let c1_read = dir.path().join("c1_read.json");
    let cmd1 = format!(
        "set -e\n{}\n{}\n{}\n{}",
        helper_call_cmd(&bin, &c1_w1, "write_fail", "{}"),
        helper_call_cmd(&bin, &c1_w2, "write", "{\"id\":1}"),
        helper_call_cmd(&bin, &c1_w3, "write", "{\"id\":2}"),
        helper_call_cmd(&bin, &c1_read, "read", "{}"),
    );
    run_bash(&runner, &layout, "out/0001_call1.txt", &cmd1)?;

    assert_eq!(read_json(&c1_w1)?["code"], json!("invalid_request"));
    assert_eq!(read_json(&c1_w2)?["ok"], json!(true));
    assert_eq!(read_json(&c1_w3)?["code"], json!("quota_exceeded"));
    assert_eq!(read_json(&c1_read)?["ok"], json!(true));
    assert_eq!(handler.write_calls.load(Ordering::SeqCst), 2);

    // Call 2 (new bash PGID): per-call counter resets, so 1 more write passes
    // (hitting session limit 3/3), and the next write hits session quota.
    let c2_w1 = dir.path().join("c2_w1.json");
    let c2_w2 = dir.path().join("c2_w2.json");
    let cmd2 = format!(
        "set -e\n{}\n{}",
        helper_call_cmd(&bin, &c2_w1, "write", "{\"id\":3}"),
        helper_call_cmd(&bin, &c2_w2, "write", "{\"id\":4}"),
    );
    run_bash(&runner, &layout, "out/0002_call2.txt", &cmd2)?;

    assert_eq!(read_json(&c2_w1)?["ok"], json!(true));
    assert_eq!(read_json(&c2_w2)?["code"], json!("quota_exceeded"));
    assert_eq!(handler.write_calls.load(Ordering::SeqCst), 3);

    server.shutdown();
    Ok(())
}

#[test]
fn oversized_and_malformed_frames_are_rejected_without_crashing_broker() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let layout = SessionLayout::prepare(dir.path(), "broker_framing")?;
    let rt = dir.path().join("rt");
    fs::create_dir(&rt)?;

    let tracker = ActivePgidTracker::new();
    let handler = Arc::new(PolicyHandler::new(Duration::ZERO));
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
    let out_client_big = dir.path().join("client_big.json");
    let out_raw_big = dir.path().join("raw_big.json");
    let out_malformed = dir.path().join("malformed.json");
    let out_truncated = dir.path().join("truncated.json");
    let out_resp_big = dir.path().join("resp_big.json");
    let out_ok = dir.path().join("after_ok.json");

    let cmd = format!(
        "set -e\n\
         {HELPER_ENV}=oversized_client KALITA_HELPER_OUT='{}' '{}' --exact broker_policy_subproc_helper --test-threads=1\n\
         {HELPER_ENV}=raw_oversized KALITA_HELPER_OUT='{}' '{}' --exact broker_policy_subproc_helper --test-threads=1\n\
         {HELPER_ENV}=raw_malformed KALITA_HELPER_OUT='{}' '{}' --exact broker_policy_subproc_helper --test-threads=1\n\
         {HELPER_ENV}=raw_truncated KALITA_HELPER_OUT='{}' '{}' --exact broker_policy_subproc_helper --test-threads=1\n\
         {}\n\
         {}",
        out_client_big.display(),
        bin.display(),
        out_raw_big.display(),
        bin.display(),
        out_malformed.display(),
        bin.display(),
        out_truncated.display(),
        bin.display(),
        helper_call_cmd(&bin, &out_resp_big, "big_read", "{}"),
        helper_call_cmd(&bin, &out_ok, "read", "{}"),
    );
    run_bash(&runner, &layout, "out/0001_framing.txt", &cmd)?;

    assert_eq!(
        read_json(&out_client_big)?["kind"],
        json!("request_too_large")
    );
    assert_eq!(read_json(&out_raw_big)?["code"], json!("limit_exceeded"));
    assert_eq!(read_json(&out_malformed)?["code"], json!("invalid_request"));
    assert_eq!(read_json(&out_truncated)?["code"], json!("invalid_request"));
    assert_eq!(read_json(&out_resp_big)?["code"], json!("limit_exceeded"));
    assert_eq!(read_json(&out_ok)?["ok"], json!(true));
    assert_eq!(handler.read_calls.load(Ordering::SeqCst), 1);

    server.shutdown();
    Ok(())
}

#[test]
fn concurrent_clients_in_one_bash_call_have_strictly_serialized_writes() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let layout = SessionLayout::prepare(dir.path(), "broker_serial")?;
    let rt = dir.path().join("rt");
    fs::create_dir(&rt)?;

    let tracker = ActivePgidTracker::new();
    let handler = Arc::new(PolicyHandler::new(Duration::from_millis(15)));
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
    let worker_count = 6usize;
    let mut script = String::from("set -e\npids=()\n");
    let mut out_files = Vec::with_capacity(worker_count);
    for idx in 0..worker_count {
        let out_path = dir.path().join(format!("worker_{idx}.json"));
        let line = helper_call_cmd(&bin, &out_path, "write", &format!("{{\"worker\":{idx}}}"));
        script.push_str(&line);
        script.push_str(" &\npids+=(\"$!\")\n");
        out_files.push(out_path);
    }
    script.push_str("for p in \"${pids[@]}\"; do wait \"$p\"; done\n");

    run_bash(&runner, &layout, "out/0001_concurrent.txt", &script)?;

    assert!(
        !handler.overlap_detected.load(Ordering::SeqCst),
        "broker handler executed concurrently instead of strictly serially"
    );
    assert_eq!(handler.write_calls.load(Ordering::SeqCst), worker_count);
    let mut worker_ids: Vec<usize> = handler
        .write_log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(|v| v.get("worker").and_then(Value::as_u64))
        .map(|id| id as usize)
        .collect();
    worker_ids.sort_unstable();
    assert_eq!(worker_ids, (0..worker_count).collect::<Vec<_>>());
    for out_path in &out_files {
        assert_eq!(read_json(out_path)?["ok"], json!(true));
    }

    server.shutdown();
    Ok(())
}
