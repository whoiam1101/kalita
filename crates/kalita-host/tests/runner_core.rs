/*!
 * Integration tests for `BashRunner` core execution semantics: exit codes,
 * signal termination, leading-dash commands, fresh-shell isolation, closed
 * stdin / detached TTY, pipe EOF handling, exact `OutputLimit` accounting,
 * 120 KB command limits, timeouts, `Cancel`, and write-error cleanup.
 */
use kalita_core::ports::{Cancel, Executor, Exit};
use kalita_host::{BashRunner, DEFAULT_MAX_COMMAND_BYTES, RunnerConfig, SessionLayout};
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

fn read_all(file: &mut fs::File) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

fn read_pid(path: &Path) -> io::Result<Pid> {
    let raw = fs::read_to_string(path)?;
    let num: i32 = raw
        .trim()
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Pid::from_raw(num).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid pid"))
}

#[test]
fn exit_codes_signals_leading_dash_and_fresh_shell_isolation() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "core_basic")?;
    let runner = BashRunner::new(layout.clone(), RunnerConfig::default());
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    // Exit 0 with combined stdout + stderr.
    let mut out0 = layout.create_out_file("out/0001_ok.txt")?;
    let exit0 = runner.run(
        "echo out_line; echo err_line >&2",
        Duration::from_secs(5),
        out0.try_clone()?,
        &cancel,
    )?;
    assert_eq!(exit0, Exit::Code(0));
    let text0 = String::from_utf8_lossy(&read_all(&mut out0)?).into_owned();
    assert!(text0.contains("out_line\n"));
    assert!(text0.contains("err_line\n"));

    // Non-zero exit code.
    let out1 = layout.create_out_file("out/0002_rc.txt")?;
    assert_eq!(
        runner.run("exit 42", Duration::from_secs(5), out1, &cancel)?,
        Exit::Code(42)
    );

    // Signal termination of bash itself (`kill -9 $$`).
    let out2 = layout.create_out_file("out/0003_sig.txt")?;
    assert_eq!(
        runner.run("kill -KILL $$", Duration::from_secs(5), out2, &cancel)?,
        Exit::Signal(9)
    );

    // Command starting with `--version`: `--` prevents bash from parsing it as a flag.
    let out3 = layout.create_out_file("out/0004_dash.txt")?;
    assert_eq!(
        runner.run("--version", Duration::from_secs(5), out3, &cancel)?,
        Exit::Code(127)
    );

    // Fresh shell per call: `export` and `cd` do not leak to the next command.
    let out4 = layout.create_out_file("out/0005_mutate.txt")?;
    assert_eq!(
        runner.run(
            "export KALITA_EPHEMERAL=leaked; cd /",
            Duration::from_secs(5),
            out4,
            &cancel,
        )?,
        Exit::Code(0)
    );
    let mut out5 = layout.create_out_file("out/0006_clean.txt")?;
    assert_eq!(
        runner.run(
            "printf '%s\\n%s\\n' \"${KALITA_EPHEMERAL:-unset}\" \"$PWD\"",
            Duration::from_secs(5),
            out5.try_clone()?,
            &cancel,
        )?,
        Exit::Code(0)
    );
    let text5 = String::from_utf8_lossy(&read_all(&mut out5)?).into_owned();
    let lines: Vec<&str> = text5.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], "unset");
    assert_eq!(
        fs::canonicalize(lines[1])?,
        fs::canonicalize(layout.project_root())?
    );
    Ok(())
}

#[test]
fn stdin_is_closed_no_controlling_tty_and_pipe_eof_is_observed() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "core_tty")?;
    let runner = BashRunner::new(layout.clone(), RunnerConfig::default());
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    // `cat` reads EOF immediately from /dev/null stdin.
    let mut out_stdin = layout.create_out_file("out/0001_stdin.txt")?;
    let start = Instant::now();
    let exit = runner.run(
        "cat; if read -r _; then echo got_input; else echo eof; fi",
        Duration::from_secs(5),
        out_stdin.try_clone()?,
        &cancel,
    )?;
    assert_eq!(exit, Exit::Code(0));
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(read_all(&mut out_stdin)?, b"eof\n");

    // Opening `/dev/tty` must fail because `setsid` detaches the controlling terminal.
    let mut out_tty = layout.create_out_file("out/0002_tty.txt")?;
    let exit_tty = runner.run(
        "if (exec </dev/tty) 2>/dev/null; then echo has_tty; else echo no_tty; fi",
        Duration::from_secs(5),
        out_tty.try_clone()?,
        &cancel,
    )?;
    assert_eq!(exit_tty, Exit::Code(0));
    assert_eq!(read_all(&mut out_tty)?, b"no_tty\n");

    // Closing stdout/stderr inside bash yields prompt pipe EOF while bash finishes cleanly.
    let mut out_eof = layout.create_out_file("out/0003_eof.txt")?;
    let start_eof = Instant::now();
    let exit_eof = runner.run(
        "echo before_close; exec >/dev/null 2>&1; echo ignored; sleep 0.05",
        Duration::from_secs(5),
        out_eof.try_clone()?,
        &cancel,
    )?;
    assert_eq!(exit_eof, Exit::Code(0));
    assert!(start_eof.elapsed() < Duration::from_secs(2));
    assert_eq!(read_all(&mut out_eof)?, b"before_close\n");
    Ok(())
}

#[test]
fn output_limit_exact_boundary_multichunk_and_unlinked_out_file() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "core_outlim")?;
    let limit = 64usize;
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            max_output_bytes: limit,
            ..RunnerConfig::default()
        },
    );
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    // Exact boundary (`== limit`) succeeds.
    let mut out_exact = layout.create_out_file("out/0001_exact.txt")?;
    assert_eq!(
        runner.run(
            "printf '%064d' 0",
            Duration::from_secs(5),
            out_exact.try_clone()?,
            &cancel,
        )?,
        Exit::Code(0)
    );
    assert_eq!(read_all(&mut out_exact)?.len(), limit);

    // `limit + 1` writes at most `limit` bytes and returns `Exit::OutputLimit`.
    let mut out_over = layout.create_out_file("out/0002_over.txt")?;
    assert_eq!(
        runner.run(
            "printf '%065d' 0",
            Duration::from_secs(5),
            out_over.try_clone()?,
            &cancel,
        )?,
        Exit::OutputLimit
    );
    assert_eq!(read_all(&mut out_over)?.len(), limit);

    // Unlinked `out` file still captures bytes via the open FD and enforces `OutputLimit`.
    let mut out_unlinked = layout.create_out_file("out/0003_unlinked.txt")?;
    let unlinked_path = layout.out_dir().join("0003_unlinked.txt");
    fs::remove_file(&unlinked_path)?;
    assert!(!unlinked_path.exists());
    assert_eq!(
        runner.run(
            "printf '%0100d' 0",
            Duration::from_secs(5),
            out_unlinked.try_clone()?,
            &cancel,
        )?,
        Exit::OutputLimit
    );
    assert_eq!(read_all(&mut out_unlinked)?.len(), limit);

    // Multi-chunk limit larger than PIPE_BUF_SIZE (8192): 20_000 limit with 30_000 bytes output.
    let multi_limit = 20_000usize;
    let multi_runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            max_output_bytes: multi_limit,
            ..RunnerConfig::default()
        },
    );
    let mut out_multi = layout.create_out_file("out/0004_multi.txt")?;
    assert_eq!(
        multi_runner.run(
            "head -c 30000 /dev/zero | tr '\\0' 'x'",
            Duration::from_secs(5),
            out_multi.try_clone()?,
            &cancel,
        )?,
        Exit::OutputLimit
    );
    assert_eq!(read_all(&mut out_multi)?.len(), multi_limit);

    // Zero output limit allows silent commands and rejects a single byte.
    let zero_runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            max_output_bytes: 0,
            ..RunnerConfig::default()
        },
    );
    let out_z0 = layout.create_out_file("out/0005_z0.txt")?;
    assert_eq!(
        zero_runner.run("true", Duration::from_secs(5), out_z0, &cancel)?,
        Exit::Code(0)
    );
    let mut out_z1 = layout.create_out_file("out/0006_z1.txt")?;
    assert_eq!(
        zero_runner.run(
            "printf x",
            Duration::from_secs(5),
            out_z1.try_clone()?,
            &cancel,
        )?,
        Exit::OutputLimit
    );
    assert_eq!(read_all(&mut out_z1)?, b"");
    Ok(())
}

#[test]
fn command_size_limit_120kb_and_nul_rejection() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "core_cmdlim")?;
    let runner = BashRunner::new(layout.clone(), RunnerConfig::default());
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    // Exact 120 KB succeeds.
    let suffix = "\ntrue";
    let mut exact_cmd = "#".to_owned();
    exact_cmd.push_str(&"a".repeat(DEFAULT_MAX_COMMAND_BYTES - 1 - suffix.len()));
    exact_cmd.push_str(suffix);
    assert_eq!(exact_cmd.len(), DEFAULT_MAX_COMMAND_BYTES);

    let out_exact = layout.create_out_file("out/0001_120kb.txt")?;
    assert_eq!(
        runner.run(&exact_cmd, Duration::from_secs(5), out_exact, &cancel)?,
        Exit::Code(0)
    );

    // 120 KB + 1 byte is denied before spawning bash.
    let marker = dir.path().join("should_not_exist");
    let prefix = format!("touch '{}';#", marker.display());
    let mut over_cmd = prefix.clone();
    over_cmd.push_str(&"a".repeat(DEFAULT_MAX_COMMAND_BYTES + 1 - prefix.len()));
    assert_eq!(over_cmd.len(), DEFAULT_MAX_COMMAND_BYTES + 1);

    let out_over = layout.create_out_file("out/0002_over.txt")?;
    let exit_over = runner.run(&over_cmd, Duration::from_secs(5), out_over, &cancel)?;
    assert!(matches!(exit_over, Exit::Denied(_)));
    assert!(!marker.exists());

    // Embedded NUL byte is denied before spawning bash.
    let out_nul = layout.create_out_file("out/0003_nul.txt")?;
    let nul_cmd = format!("touch '{}'\0echo hi", marker.display());
    let exit_nul = runner.run(&nul_cmd, Duration::from_secs(5), out_nul, &cancel)?;
    assert!(matches!(exit_nul, Exit::Denied(_)));
    assert!(!marker.exists());
    Ok(())
}

#[test]
fn timeout_default_max_cap_and_zero_effective_timeout() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "core_timeout")?;
    let cancel: Cancel = Arc::new(AtomicBool::new(false));

    // Separate default_timeout (120 ms) and max_timeout (10 s) when testing Duration::ZERO.
    let default_runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            default_timeout: Duration::from_millis(120),
            max_timeout: Duration::from_secs(10),
            ..RunnerConfig::default()
        },
    );
    let out_def = layout.create_out_file("out/0001_default.txt")?;
    let start_def = Instant::now();
    assert_eq!(
        default_runner.run("sleep 10", Duration::ZERO, out_def, &cancel)?,
        Exit::Timeout
    );
    assert!(start_def.elapsed() < Duration::from_secs(2));

    // Oversized requested timeout is clamped to max_timeout (180 ms).
    let cap_runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            default_timeout: Duration::from_secs(10),
            max_timeout: Duration::from_millis(180),
            ..RunnerConfig::default()
        },
    );
    let out_cap = layout.create_out_file("out/0002_cap.txt")?;
    let start_cap = Instant::now();
    assert_eq!(
        cap_runner.run("sleep 10", Duration::from_secs(60), out_cap, &cancel)?,
        Exit::Timeout
    );
    assert!(start_cap.elapsed() < Duration::from_secs(2));

    // Effective timeout of zero returns Exit::Timeout before spawning bash.
    let zero_runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            default_timeout: Duration::ZERO,
            max_timeout: Duration::from_secs(5),
            ..RunnerConfig::default()
        },
    );
    let marker = dir.path().join("zero_timeout_marker");
    let out_zero = layout.create_out_file("out/0003_zero.txt")?;
    assert_eq!(
        zero_runner.run(
            &format!("touch '{}'", marker.display()),
            Duration::ZERO,
            out_zero,
            &cancel,
        )?,
        Exit::Timeout
    );
    assert!(!marker.exists());

    // Command that closes stdout/stderr early still respects timeout.
    let out_closed = layout.create_out_file("out/0004_closed.txt")?;
    let start_closed = Instant::now();
    assert_eq!(
        default_runner.run(
            "exec >/dev/null 2>&1; sleep 10",
            Duration::from_millis(120),
            out_closed,
            &cancel,
        )?,
        Exit::Timeout
    );
    assert!(start_closed.elapsed() < Duration::from_secs(2));
    Ok(())
}

#[test]
fn cancel_pre_set_and_mid_execution_and_write_error_cleanup() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "core_cancel")?;
    let runner = BashRunner::new(layout.clone(), RunnerConfig::default());

    // Pre-set cancel returns immediately without spawning bash.
    let marker = dir.path().join("cancel_marker");
    let pre_cancel: Cancel = Arc::new(AtomicBool::new(true));
    let out_pre = layout.create_out_file("out/0001_pre.txt")?;
    let exit_pre = runner.run(
        &format!("touch '{}'", marker.display()),
        Duration::from_secs(5),
        out_pre,
        &pre_cancel,
    )?;
    assert_eq!(exit_pre, Exit::Cancelled);
    assert!(!marker.exists());

    // Mid-execution cancel synchronized on a readiness file written by the command.
    let ready = dir.path().join("mid_cancel.ready");
    let mid_cancel: Cancel = Arc::new(AtomicBool::new(false));
    let trigger = Arc::clone(&mid_cancel);
    let ready_wait = ready.clone();
    let handle = thread::spawn(move || {
        let wait_limit = Instant::now() + Duration::from_secs(3);
        while !ready_wait.exists() && Instant::now() < wait_limit {
            thread::sleep(Duration::from_millis(10));
        }
        trigger.store(true, Ordering::Release);
    });

    let out_mid = layout.create_out_file("out/0002_mid.txt")?;
    let start = Instant::now();
    let exit_mid = runner.run(
        &format!(": > '{}'; exec sleep 10", ready.display()),
        Duration::from_secs(5),
        out_mid,
        &mid_cancel,
    )?;
    let _ = handle.join();
    assert_eq!(exit_mid, Exit::Cancelled);
    assert!(start.elapsed() < Duration::from_secs(2));

    // Write error on `out: File` (read-only FD) returns Err and still tears down & reaps child.
    let ro_path = dir.path().join("readonly.txt");
    fs::write(&ro_path, b"")?;
    let ro_file = fs::File::open(&ro_path)?;
    let err_pid = dir.path().join("err_write.pid");
    let no_cancel: Cancel = Arc::new(AtomicBool::new(false));
    let res = runner.run(
        &format!(
            "echo $$ > '{}'; echo trigger_write_error; exec sleep 10",
            err_pid.display()
        ),
        Duration::from_secs(5),
        ro_file,
        &no_cancel,
    );
    assert!(res.is_err());
    let pid = read_pid(&err_pid)?;
    assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
    Ok(())
}
