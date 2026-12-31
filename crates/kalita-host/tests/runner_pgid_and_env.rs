/*!
 * Integration tests for `BashRunner` active-PGID tracking (`ActivePgidTracker`)
 * and `RunnerConfig::extra_env`: verifies PGID registration while `bash` runs,
 * cleanup on normal exit / timeout / output-limit / cancel, injection of custom
 * env vars, refusal to re-inject `key_env` secrets or NUL entries, and
 * immutability of `HOME` and `KALITA_WORK`.
 */
use kalita_core::ports::{Cancel, Executor, Exit};
use kalita_host::{ActivePgidTracker, BashRunner, RunnerConfig, SessionLayout};
use std::{
    error::Error,
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

/// RAII guard ensuring background `BashRunner::run` threads are cancelled,
/// unblocked, and joined even if an assertion fails mid-test.
struct RunnerThreadGuard {
    cancel: Cancel,
    release_file: Option<PathBuf>,
    handle: Option<thread::JoinHandle<io::Result<Exit>>>,
}

impl RunnerThreadGuard {
    fn join(mut self) -> Result<Exit, Box<dyn Error>> {
        let Some(handle) = self.handle.take() else {
            return Err("runner thread already joined".into());
        };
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

/// Wait until the atomically renamed PGID file contains a newline-terminated integer.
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

#[test]
fn active_pgid_tracker_is_live_during_bash_and_cleared_on_normal_exit() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "pgid_live")?;
    let tracker = ActivePgidTracker::new();
    assert!(tracker.is_empty());

    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            active_pgids: Some(tracker.clone()),
            ..RunnerConfig::default()
        },
    );

    let pgid_tmp = dir.path().join("bash.pgid.tmp");
    let pgid_file = dir.path().join("bash.pgid");
    let release_file = dir.path().join("release.flag");
    let cmd = format!(
        "printf '%s\\n' \"$$\" > '{}' && mv '{}' '{}' && while [ ! -f '{}' ]; do sleep 0.01; done",
        pgid_tmp.display(),
        pgid_tmp.display(),
        pgid_file.display(),
        release_file.display(),
    );

    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let out = layout.create_out_file("out/0001_pgid.txt")?;
    let guard = RunnerThreadGuard {
        cancel,
        release_file: Some(release_file.clone()),
        handle: Some(thread::spawn(move || {
            runner.run(&cmd, Duration::from_secs(5), out, &worker_cancel)
        })),
    };

    let pgid = wait_for_pgid(&pgid_file)?;
    assert!(
        tracker.contains(pgid),
        "expected active tracker to contain running bash pgid {pgid}"
    );
    assert!(!tracker.is_empty());

    fs::write(&release_file, b"go")?;
    let exit = guard.join()?;
    assert_eq!(exit, Exit::Code(0));
    assert!(!tracker.contains(pgid));
    assert!(tracker.is_empty());
    Ok(())
}

#[test]
fn active_pgid_tracker_clears_on_timeout_output_limit_and_cancel() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "pgid_cleanup")?;
    let tracker = ActivePgidTracker::new();
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    // 1. Timeout.
    let timeout_runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            active_pgids: Some(tracker.clone()),
            ..RunnerConfig::default()
        },
    );
    let out_t = layout.create_out_file("out/0001_timeout.txt")?;
    assert_eq!(
        timeout_runner.run("sleep 10", Duration::from_millis(120), out_t, &cancel)?,
        Exit::Timeout
    );
    assert!(tracker.is_empty());

    // 2. Output limit.
    let limit_runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            max_output_bytes: 32,
            active_pgids: Some(tracker.clone()),
            ..RunnerConfig::default()
        },
    );
    let out_l = layout.create_out_file("out/0002_limit.txt")?;
    assert_eq!(
        limit_runner.run("printf '%064d' 0", Duration::from_secs(5), out_l, &cancel)?,
        Exit::OutputLimit
    );
    assert!(tracker.is_empty());

    // 3. Mid-execution cancel with RAII thread cleanup guard.
    let mid_cancel: Cancel = Arc::new(AtomicBool::new(false));
    let pgid_tmp = dir.path().join("cancel.pgid.tmp");
    let pgid_file = dir.path().join("cancel.pgid");
    let cancel_cmd = format!(
        "printf '%s\\n' \"$$\" > '{}' && mv '{}' '{}' && exec sleep 10",
        pgid_tmp.display(),
        pgid_tmp.display(),
        pgid_file.display(),
    );
    let cancel_runner = timeout_runner;
    let cancel_worker = Arc::clone(&mid_cancel);
    let out_c = layout.create_out_file("out/0003_cancel.txt")?;
    let guard = RunnerThreadGuard {
        cancel: Arc::clone(&mid_cancel),
        release_file: None,
        handle: Some(thread::spawn(move || {
            cancel_runner.run(&cancel_cmd, Duration::from_secs(5), out_c, &cancel_worker)
        })),
    };

    let pgid = wait_for_pgid(&pgid_file)?;
    assert!(tracker.contains(pgid));
    mid_cancel.store(true, Ordering::Release);

    let exit = guard.join()?;
    assert_eq!(exit, Exit::Cancelled);
    assert!(!tracker.contains(pgid));
    assert!(tracker.is_empty());
    Ok(())
}

#[test]
fn extra_env_passes_broker_vars_without_reinjecting_key_env_nul_or_overriding_home() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "extra_env")?;
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            key_env: vec!["SECRET_API_KEY".to_owned()],
            extra_env: vec![
                ("KALITA_MEM_SOCK".to_owned(), "/tmp/broker.sock".to_owned()),
                ("SECRET_API_KEY".to_owned(), "should-not-leak".to_owned()),
                ("HOME".to_owned(), "/tmp/hijacked_home".to_owned()),
                ("KALITA_WORK".to_owned(), "/tmp/hijacked_work".to_owned()),
                ("BAD=KEY".to_owned(), "ignored".to_owned()),
                ("BAD\0KEY".to_owned(), "ignored".to_owned()),
                ("NUL_VAL_KEY".to_owned(), "bad\0val".to_owned()),
                (String::new(), "ignored".to_owned()),
            ],
            ..RunnerConfig::default()
        },
    );

    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let mut out = layout.create_out_file("out/0001_env.txt")?;
    let cmd = "printf '%s\\n%s\\n%s\\n%s\\n%s\\n' \
               \"${KALITA_MEM_SOCK:-unset}\" \
               \"${SECRET_API_KEY:-unset}\" \
               \"${NUL_VAL_KEY:-unset}\" \
               \"$HOME\" \
               \"$KALITA_WORK\"";
    assert_eq!(
        runner.run(cmd, Duration::from_secs(5), out.try_clone()?, &cancel)?,
        Exit::Code(0)
    );

    let text = read_all(&mut out)?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(lines[0], "/tmp/broker.sock");
    assert_eq!(lines[1], "unset");
    assert_eq!(lines[2], "unset");
    assert_eq!(Path::new(lines[3]), layout.home_dir());
    assert_eq!(Path::new(lines[4]), layout.work_dir());
    Ok(())
}
