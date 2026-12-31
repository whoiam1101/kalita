/*!
 * Integration tests verifying full process-group teardown (`SIGTERM`, 500 ms
 * grace, then `SIGKILL`) and child reaping across every `Executor::run` exit
 * path: normal exit with lingering/noisy background jobs, output floods,
 * timeout, cancel, and `OutputLimit`.
 */
use kalita_core::ports::{Cancel, Executor, Exit};
use kalita_host::{BashRunner, RunnerConfig, SessionLayout};
use rustix::{
    io::Errno,
    process::{Pid, test_kill_process},
};
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

fn read_pid(path: &Path) -> io::Result<Pid> {
    let raw = fs::read_to_string(path)?;
    let num: i32 = raw
        .trim()
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Pid::from_raw(num).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid pid"))
}

/// Direct `bash` child must be completely reaped (never left as a zombie).
fn assert_direct_child_reaped(pid: Pid) {
    assert_eq!(
        test_kill_process(pid),
        Err(Errno::SRCH),
        "expected direct child {pid:?} to be reaped (ESRCH)"
    );
}

/// Background descendant must no longer be executing.
///
/// Reparented grandchildren killed by `SIGKILL` may briefly remain as zombies
/// while PID 1 (`launchd` on macOS or container init on Linux) reaps them.
fn assert_descendant_terminated(pid: Pid) {
    let settle_deadline = Instant::now() + Duration::from_millis(500);
    loop {
        if matches!(test_kill_process(pid), Err(Errno::SRCH)) {
            return;
        }
        if is_reparented_zombie(pid) {
            return;
        }
        if Instant::now() >= settle_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("expected descendant {pid:?} to be terminated after Executor::run returned");
}

#[cfg(target_os = "linux")]
fn is_reparented_zombie(pid: Pid) -> bool {
    let status_path = format!("/proc/{}/status", pid.as_raw_nonzero());
    let Ok(status) = fs::read_to_string(status_path) else {
        return false;
    };
    let is_zombie = status
        .lines()
        .any(|line| line.starts_with("State:") && line.contains("\tZ"));
    let my_pid = std::process::id().to_string();
    let owned_by_us = status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .is_some_and(|ppid| ppid.trim() == my_pid);
    is_zombie && !owned_by_us
}

#[cfg(not(target_os = "linux"))]
fn is_reparented_zombie(pid: Pid) -> bool {
    let Ok(out) = std::process::Command::new("ps")
        .args([
            "-o",
            "state=,ppid=",
            "-p",
            &pid.as_raw_nonzero().to_string(),
        ])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parts = text.split_whitespace();
    let Some(state) = parts.next() else {
        return false;
    };
    let Some(parent_pid) = parts.next() else {
        return false;
    };
    state.starts_with('Z') && parent_pid != std::process::id().to_string()
}

#[test]
fn normal_exit_with_lingering_bg_holding_pipe_exits_promptly_and_kills_bg() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "td_normal_bg")?;
    let runner = BashRunner::new(layout.clone(), RunnerConfig::default());
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let pid_file = dir.path().join("bg.pid");
    let ready = dir.path().join("bg.ready");

    let mut out = layout.create_out_file("out/0001_bg.txt")?;
    let start = Instant::now();
    let exit = runner.run(
        &format!(
            "(: > '{ready}'; exec sleep 30) & \
             echo $! > '{pid}'; \
             while [ ! -e '{ready}' ]; do sleep 0.01; done; \
             echo before_exit",
            ready = ready.display(),
            pid = pid_file.display()
        ),
        Duration::from_secs(10),
        out.try_clone()?,
        &cancel,
    )?;
    let elapsed = start.elapsed();

    assert_eq!(exit, Exit::Code(0));
    assert!(
        elapsed < Duration::from_secs(2),
        "normal exit hung waiting on lingering bg pipe: {elapsed:?}"
    );

    out.seek(SeekFrom::Start(0))?;
    let mut text = String::new();
    out.read_to_string(&mut text)?;
    assert_eq!(text, "before_exit\n");

    let bg_pid = read_pid(&pid_file)?;
    assert_descendant_terminated(bg_pid);
    Ok(())
}

#[test]
fn normal_exit_with_noisy_lingering_bg_completes_and_kills_bg() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "td_noisy_bg")?;
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            max_output_bytes: 4 * 1024 * 1024,
            ..RunnerConfig::default()
        },
    );
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let pid_file = dir.path().join("noisy.pid");

    let out = layout.create_out_file("out/0001_noisy.txt")?;
    let start = Instant::now();
    let exit = runner.run(
        &format!("yes & echo $! > '{}'", pid_file.display()),
        Duration::from_secs(10),
        out,
        &cancel,
    )?;
    let elapsed = start.elapsed();

    assert_eq!(exit, Exit::Code(0));
    assert!(
        elapsed < Duration::from_secs(2),
        "noisy bg teardown took too long: {elapsed:?}"
    );

    let bg_pid = read_pid(&pid_file)?;
    assert_descendant_terminated(bg_pid);
    Ok(())
}

#[test]
fn continuous_output_flood_cancels_promptly_before_filling_large_limit() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "td_flood_cancel")?;
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            max_output_bytes: 16 * 1024 * 1024,
            ..RunnerConfig::default()
        },
    );
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let pid_file = dir.path().join("flood.pid");
    let out_path = layout.out_dir().join("0001_flood.txt");

    let trigger = Arc::clone(&cancel);
    let out_watch = out_path.clone();
    let handle = thread::spawn(move || {
        let wait_limit = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_limit {
            if fs::metadata(&out_watch).is_ok_and(|m| m.len() >= 128 * 1024) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        trigger.store(true, Ordering::Release);
    });

    let out = layout.create_out_file("out/0001_flood.txt")?;
    let start = Instant::now();
    let exit = runner.run(
        &format!("echo $$ > '{}'; exec yes", pid_file.display()),
        Duration::from_secs(10),
        out,
        &cancel,
    )?;
    let elapsed = start.elapsed();
    let _ = handle.join();

    assert_eq!(exit, Exit::Cancelled);
    assert!(
        elapsed < Duration::from_secs(2),
        "cancel starved during output flood: {elapsed:?}"
    );
    assert!(
        fs::metadata(&out_path)?.len() < 16 * 1024 * 1024,
        "output flood filled the entire limit before cancel took effect"
    );

    let pid = read_pid(&pid_file)?;
    assert_direct_child_reaped(pid);
    Ok(())
}

#[test]
fn normal_exit_escalates_sigterm_trapping_bg_to_sigkill() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "td_normal_trap")?;
    let runner = BashRunner::new(layout.clone(), RunnerConfig::default());
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let pid_file = dir.path().join("trap.pid");
    let ready = dir.path().join("trap.ready");
    let term_log = dir.path().join("normal.term");

    let out = layout.create_out_file("out/0001_trap.txt")?;
    let start = Instant::now();
    let exit = runner.run(
        &format!(
            "(trap 'echo got_term > '\''{log}'\''' TERM; \
              : > '{ready}'; \
              while true; do sleep 0.2 & wait $!; done) & \
             echo $! > '{pid}'; \
             while [ ! -e '{ready}' ]; do sleep 0.01; done",
            log = term_log.display(),
            ready = ready.display(),
            pid = pid_file.display()
        ),
        Duration::from_secs(10),
        out,
        &cancel,
    )?;
    let elapsed = start.elapsed();

    assert_eq!(exit, Exit::Code(0));
    assert_eq!(fs::read_to_string(&term_log)?, "got_term\n");
    assert!(
        elapsed >= Duration::from_millis(450),
        "expected ~500 ms SIGTERM grace before SIGKILL, got {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "teardown took too long: {elapsed:?}"
    );

    let bg_pid = read_pid(&pid_file)?;
    assert_descendant_terminated(bg_pid);
    Ok(())
}

#[test]
fn timeout_escalates_sigterm_trapping_process_and_grandchild_to_sigkill() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "td_timeout_trap")?;
    let runner = BashRunner::new(layout.clone(), RunnerConfig::default());
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let bash_pid_file = dir.path().join("timeout_bash.pid");
    let bg_pid_file = dir.path().join("timeout_bg.pid");
    let term_log = dir.path().join("timeout.term");

    let out = layout.create_out_file("out/0001_timeout.txt")?;
    let start = Instant::now();
    let exit = runner.run(
        &format!(
            "trap 'echo got_term > '\''{log}'\''' TERM; \
             sleep 30 & echo $! > '{bg}'; \
             echo $$ > '{bash}'; \
             while true; do sleep 0.2 & wait $!; done",
            log = term_log.display(),
            bg = bg_pid_file.display(),
            bash = bash_pid_file.display()
        ),
        Duration::from_millis(300),
        out,
        &cancel,
    )?;
    let elapsed = start.elapsed();

    assert_eq!(exit, Exit::Timeout);
    assert_eq!(fs::read_to_string(&term_log)?, "got_term\n");
    assert!(
        elapsed >= Duration::from_millis(700),
        "expected 300 ms timeout + ~500 ms grace, got {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "teardown took too long: {elapsed:?}"
    );

    assert_direct_child_reaped(read_pid(&bash_pid_file)?);
    assert_descendant_terminated(read_pid(&bg_pid_file)?);
    Ok(())
}

#[test]
fn cancel_escalates_sigterm_trapping_process_and_grandchild_to_sigkill() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "td_cancel_trap")?;
    let runner = BashRunner::new(layout.clone(), RunnerConfig::default());
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let bash_pid_file = dir.path().join("cancel_bash.pid");
    let bg_pid_file = dir.path().join("cancel_bg.pid");
    let ready = dir.path().join("cancel.ready");
    let term_log = dir.path().join("cancel.term");

    let trigger = Arc::clone(&cancel);
    let ready_wait = ready.clone();
    let handle = thread::spawn(move || {
        let wait_limit = Instant::now() + Duration::from_secs(3);
        while !ready_wait.exists() && Instant::now() < wait_limit {
            thread::sleep(Duration::from_millis(10));
        }
        trigger.store(true, Ordering::Release);
    });

    let out = layout.create_out_file("out/0001_cancel.txt")?;
    let start = Instant::now();
    let exit = runner.run(
        &format!(
            "trap 'echo got_term > '\''{log}'\''' TERM; \
             sleep 30 & echo $! > '{bg}'; \
             echo $$ > '{bash}'; \
             : > '{ready}'; \
             while true; do sleep 0.2 & wait $!; done",
            log = term_log.display(),
            bg = bg_pid_file.display(),
            bash = bash_pid_file.display(),
            ready = ready.display()
        ),
        Duration::from_secs(10),
        out,
        &cancel,
    )?;
    let elapsed = start.elapsed();
    let _ = handle.join();

    assert_eq!(exit, Exit::Cancelled);
    assert_eq!(fs::read_to_string(&term_log)?, "got_term\n");
    assert!(
        elapsed >= Duration::from_millis(450),
        "expected ~500 ms grace after cancel, got {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "teardown took too long: {elapsed:?}"
    );

    assert_direct_child_reaped(read_pid(&bash_pid_file)?);
    assert_descendant_terminated(read_pid(&bg_pid_file)?);
    Ok(())
}

#[test]
fn output_limit_escalates_sigterm_trapping_process_and_grandchild_to_sigkill() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "td_outlim_trap")?;
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            max_output_bytes: 32,
            ..RunnerConfig::default()
        },
    );
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let bash_pid_file = dir.path().join("outlim_bash.pid");
    let bg_pid_file = dir.path().join("outlim_bg.pid");
    let term_log = dir.path().join("outlim.term");

    let mut out = layout.create_out_file("out/0001_outlim.txt")?;
    let start = Instant::now();
    let exit = runner.run(
        &format!(
            "trap 'echo got_term > '\''{log}'\''' TERM; \
             sleep 30 & echo $! > '{bg}'; \
             echo $$ > '{bash}'; \
             printf '%064d' 0; \
             while true; do sleep 0.2 & wait $!; done",
            log = term_log.display(),
            bg = bg_pid_file.display(),
            bash = bash_pid_file.display()
        ),
        Duration::from_secs(10),
        out.try_clone()?,
        &cancel,
    )?;
    let elapsed = start.elapsed();

    assert_eq!(exit, Exit::OutputLimit);
    assert_eq!(fs::read_to_string(&term_log)?, "got_term\n");
    assert!(
        elapsed >= Duration::from_millis(450),
        "expected ~500 ms grace after output limit, got {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "teardown took too long: {elapsed:?}"
    );

    out.seek(SeekFrom::Start(0))?;
    let mut data = Vec::new();
    out.read_to_end(&mut data)?;
    assert_eq!(data.len(), 32);

    assert_direct_child_reaped(read_pid(&bash_pid_file)?);
    assert_descendant_terminated(read_pid(&bg_pid_file)?);
    Ok(())
}
