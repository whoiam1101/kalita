/*!
 * End-to-end integration tests for `BashRunner` + `BrokerServer` peer UID and
 * active `bash` PGID authentication: verifies authorized read/write RPCs from
 * inside `bash`, rejection of same-UID external processes before/during/after
 * `bash`, and revocation of the old PGID once `bash` exits.
 */
use kalita_core::ports::{Cancel, Executor, Exit};
use kalita_host::{
    ActivePgidTracker, BashRunner, BrokerClient, BrokerClientError, BrokerConfig, BrokerHandler,
    BrokerRequest, BrokerRpcError, BrokerServer, RunnerConfig, RuntimeDirConfig, SessionLayout,
};
use serde_json::{Value, json};
use std::{
    env,
    error::Error,
    fs,
    io::{self, Read, Seek, SeekFrom},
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

const HELPER_ENV: &str = "KALITA_BROKER_AUTH_HELPER";

struct CountingHandler {
    reads: AtomicUsize,
    writes: AtomicUsize,
}

impl CountingHandler {
    fn new() -> Self {
        Self {
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        }
    }
}

impl BrokerHandler for CountingHandler {
    fn is_write_method(&self, method: &str) -> bool {
        method == "write"
    }

    fn handle(&self, req: BrokerRequest) -> Result<Value, BrokerRpcError> {
        match req.method.as_str() {
            "read" => {
                let n = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({ "kind": "read", "count": n, "params": req.params }))
            }
            "write" => {
                let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(json!({ "kind": "write", "count": n, "params": req.params }))
            }
            other => Err(BrokerRpcError::not_found(format!("unknown method {other}"))),
        }
    }
}

struct RunnerThreadGuard {
    cancel: Cancel,
    release_file: Option<PathBuf>,
    handle: Option<thread::JoinHandle<io::Result<Exit>>>,
}

impl RunnerThreadGuard {
    fn join(mut self) -> Result<Exit, Box<dyn Error>> {
        let handle = self.handle.take().ok_or("runner thread already joined")?;
        let exit = handle.join().map_err(|_| "runner thread panicked")??;
        Ok(exit)
    }
}

impl Drop for RunnerThreadGuard {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(ref path) = self.release_file {
            let _ = fs::write(path, b"cleanup");
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_all(file: &mut fs::File) -> io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    Ok(buf)
}

fn wait_for_pgid(path: &Path) -> Result<i32, Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(path)
            && let Some(line) = raw.strip_suffix('\n')
            && let Ok(pgid) = line.parse::<i32>()
        {
            return Ok(pgid);
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(format!("timed out waiting for pgid file {}", path.display()).into())
}

/// Child helper re-executed inside `BashRunner` to exercise `BrokerClient::call`
/// from within the active `bash` process group. No-op when invoked directly by
/// `cargo test`.
#[test]
fn broker_auth_subproc_helper() -> TestResult {
    let Ok(mode) = env::var(HELPER_ENV) else {
        return Ok(());
    };
    let sock = PathBuf::from(env::var("KALITA_MEM_SOCK")?);
    let out_file = PathBuf::from(env::var("KALITA_HELPER_OUT")?);
    let params: Value = match env::var("KALITA_HELPER_PARAMS") {
        Ok(raw) => serde_json::from_str(&raw)?,
        Err(_) => json!({}),
    };

    let payload = match BrokerClient::call(&sock, &mode, params) {
        Ok(result) => json!({ "ok": true, "result": result }),
        Err(BrokerClientError::Rpc(err)) => {
            json!({ "ok": false, "kind": "rpc", "code": err.code, "error": err.message })
        }
        Err(BrokerClientError::ConnectionClosed) => {
            json!({ "ok": false, "kind": "closed" })
        }
        Err(err) => {
            json!({ "ok": false, "kind": "other", "error": err.to_string() })
        }
    };
    fs::write(out_file, serde_json::to_vec(&payload)?)?;
    Ok(())
}

#[test]
fn bash_child_is_authorized_external_process_is_rejected_and_exit_revokes_pgid() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let layout = SessionLayout::prepare(dir.path(), "broker_auth")?;
    let runtime_fb = dir.path().join("rt");
    fs::create_dir(&runtime_fb)?;

    let tracker = ActivePgidTracker::new();
    let handler = Arc::new(CountingHandler::new());
    let server = BrokerServer::start(
        tracker.clone(),
        BrokerConfig {
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: None,
                fallback_temp_dir: Some(runtime_fb),
            },
            ..BrokerConfig::default()
        },
        Arc::clone(&handler) as Arc<dyn BrokerHandler>,
    )?;

    // 1. Before any `bash` call runs: same-UID external test process is rejected.
    let before = BrokerClient::call(server.socket_path(), "read", json!({}));
    assert!(
        matches!(before, Err(BrokerClientError::ConnectionClosed)),
        "expected ConnectionClosed before bash starts, got {before:?}"
    );
    assert_eq!(handler.reads.load(Ordering::SeqCst), 0);

    // 2. Inside `bash`: both read and write RPCs succeed via KALITA_MEM_SOCK,
    // while an external same-UID process connecting concurrently is still rejected.
    let helper_bin = env::current_exe()?;
    let read_out = dir.path().join("read_out.json");
    let write_out = dir.path().join("write_out.json");
    let pgid_tmp = dir.path().join("bash.pgid.tmp");
    let pgid_file = dir.path().join("bash.pgid");
    let release_file = dir.path().join("release.flag");

    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            active_pgids: Some(tracker.clone()),
            extra_env: vec![(
                "KALITA_MEM_SOCK".to_owned(),
                server.socket_path().to_string_lossy().into_owned(),
            )],
            ..RunnerConfig::default()
        },
    );

    let cmd = format!(
        "set -e\n\
         {HELPER_ENV}=read KALITA_HELPER_OUT='{}' KALITA_HELPER_PARAMS='{{\"q\":\"alpha\"}}' '{}' --exact broker_auth_subproc_helper --test-threads=1\n\
         {HELPER_ENV}=write KALITA_HELPER_OUT='{}' KALITA_HELPER_PARAMS='{{\"title\":\"note\"}}' '{}' --exact broker_auth_subproc_helper --test-threads=1\n\
         printf '%s\\n' \"$$\" > '{}' && mv '{}' '{}'\n\
         while [ ! -f '{}' ]; do sleep 0.01; done",
        read_out.display(),
        helper_bin.display(),
        write_out.display(),
        helper_bin.display(),
        pgid_tmp.display(),
        pgid_tmp.display(),
        pgid_file.display(),
        release_file.display(),
    );

    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let mut out = layout.create_out_file("out/0001_auth.txt")?;
    let out_clone = out.try_clone()?;
    let guard = RunnerThreadGuard {
        cancel,
        release_file: Some(release_file.clone()),
        handle: Some(thread::spawn(move || {
            runner.run(&cmd, Duration::from_secs(10), out_clone, &worker_cancel)
        })),
    };

    let active_pgid = wait_for_pgid(&pgid_file)?;
    assert!(tracker.contains(active_pgid));

    // Even while `bash` is live and authorized, the external test process (same
    // UID, different PGID) MUST still be rejected without invoking the handler.
    let during = BrokerClient::call(server.socket_path(), "read", json!({}));
    assert!(
        matches!(during, Err(BrokerClientError::ConnectionClosed)),
        "expected ConnectionClosed from external PGID while bash runs, got {during:?}"
    );

    fs::write(&release_file, b"go")?;
    let exit = guard.join()?;
    let bash_log = read_all(&mut out)?;
    assert_eq!(exit, Exit::Code(0), "bash output:\n{bash_log}");

    let read_res: Value = serde_json::from_slice(&fs::read(&read_out)?)?;
    assert_eq!(
        read_res,
        json!({ "ok": true, "result": { "kind": "read", "count": 1, "params": { "q": "alpha" } } })
    );
    let write_res: Value = serde_json::from_slice(&fs::read(&write_out)?)?;
    assert_eq!(
        write_res,
        json!({ "ok": true, "result": { "kind": "write", "count": 1, "params": { "title": "note" } } })
    );
    assert_eq!(handler.reads.load(Ordering::SeqCst), 1);
    assert_eq!(handler.writes.load(Ordering::SeqCst), 1);

    // 3. After `bash` exits: its old PGID is immediately revoked and external
    // calls continue to be rejected.
    assert!(!tracker.contains(active_pgid));
    assert!(tracker.is_empty());
    let after = BrokerClient::call(server.socket_path(), "read", json!({}));
    assert!(
        matches!(after, Err(BrokerClientError::ConnectionClosed)),
        "expected ConnectionClosed after bash exits, got {after:?}"
    );
    assert_eq!(handler.reads.load(Ordering::SeqCst), 1);

    server.shutdown();
    Ok(())
}
