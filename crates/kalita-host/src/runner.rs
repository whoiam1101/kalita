/*!
 * Portable Unix `bash` command runner implementing `kalita_core::ports::Executor`
 * with session isolation (`setsid`), combined host pipe capture, exact output-limit
 * accounting, command size/timeout caps, and full process-group teardown.
 */
pub(crate) mod guard;

pub use guard::ActivePgidTracker;

use crate::{env::scrub_key_env, layout::SessionLayout};
use guard::{ChildGuard, child_has_exited};
use kalita_core::ports::{Cancel, Executor, Exit};
use process_wrap::std::{ChildWrapper, CommandWrap, ProcessSession};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::{AsFd, OwnedFd},
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::{Errno, read},
};
use std::{
    fs::File,
    io::{self, Write},
    os::unix::process::ExitStatusExt,
    process::{Command, ExitStatus, Stdio},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

#[cfg(not(target_os = "linux"))]
static PIPE_SPAWN_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Default maximum command size in bytes (120 KB).
pub const DEFAULT_MAX_COMMAND_BYTES: usize = 120 * 1024;
/// Default maximum captured output size in bytes (1 MiB).
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// Default command timeout when the caller supplies `Duration::ZERO`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// Default upper bound clamping any caller-supplied timeout.
pub const DEFAULT_MAX_TIMEOUT: Duration = Duration::from_secs(600);

const POLL_SLICE: Duration = Duration::from_millis(10);
const PIPE_BUF_SIZE: usize = 8192;
/// Maximum bytes drained per poll turn so output floods cannot starve cancel,
/// timeout, or direct-child exit checks.
const TURN_DRAIN_CAP: usize = 64 * 1024;

/// Configuration for [`BashRunner`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerConfig {
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    pub max_command_bytes: usize,
    pub max_output_bytes: usize,
    pub key_env: Vec<String>,
    pub active_pgids: Option<ActivePgidTracker>,
    pub extra_env: Vec<(String, String)>,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            default_timeout: DEFAULT_TIMEOUT,
            max_timeout: DEFAULT_MAX_TIMEOUT,
            max_command_bytes: DEFAULT_MAX_COMMAND_BYTES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            key_env: Vec::new(),
            active_pgids: None,
            extra_env: Vec::new(),
        }
    }
}

/// Runs each command in a fresh `bash -c -- <command>` process detached into its
/// own POSIX session (`setsid`) with no controlling TTY and closed `stdin`.
#[derive(Clone, Debug)]
pub struct BashRunner {
    layout: SessionLayout,
    config: RunnerConfig,
}

impl BashRunner {
    #[must_use]
    pub fn new(layout: SessionLayout, config: RunnerConfig) -> Self {
        Self { layout, config }
    }

    fn effective_timeout(&self, requested: Duration) -> Duration {
        if requested.is_zero() {
            self.config.default_timeout.min(self.config.max_timeout)
        } else {
            requested.min(self.config.max_timeout)
        }
    }

    fn validate_command(&self, command: &str) -> Option<Exit> {
        if command.len() > self.config.max_command_bytes {
            return Some(Exit::Denied(format!(
                "command exceeds maximum size of {} bytes (got {} bytes)",
                self.config.max_command_bytes,
                command.len()
            )));
        }
        if command.as_bytes().contains(&0) {
            return Some(Exit::Denied("command contains NUL byte".to_owned()));
        }
        None
    }

    fn build_bash_command(&self, command: &str, write_fd: OwnedFd, stderr_fd: OwnedFd) -> Command {
        let mut cmd = Command::new("bash");
        cmd.arg("-c")
            .arg("--")
            .arg(command)
            .current_dir(self.layout.project_root())
            .stdin(Stdio::null())
            .stdout(Stdio::from(write_fd))
            .stderr(Stdio::from(stderr_fd));
        scrub_key_env(&mut cmd, &self.config.key_env);
        apply_extra_env(&mut cmd, &self.config.extra_env, &self.config.key_env);
        cmd.env("HOME", self.layout.home_dir())
            .env("KALITA_WORK", self.layout.work_dir());
        cmd
    }
}

impl Executor for BashRunner {
    fn run(
        &self,
        command: &str,
        timeout: Duration,
        mut out: File,
        cancel: &Cancel,
    ) -> io::Result<Exit> {
        if let Some(denied) = self.validate_command(command) {
            return Ok(denied);
        }
        if cancel.load(Ordering::Acquire) {
            return Ok(Exit::Cancelled);
        }

        let effective = self.effective_timeout(timeout);
        if effective.is_zero() {
            return Ok(Exit::Timeout);
        }

        let (read_fd, write_fd) = create_cloexec_pipe()?;
        set_nonblocking(&read_fd)?;
        let stderr_fd = write_fd.try_clone()?;

        let mut wrapped = CommandWrap::from(self.build_bash_command(command, write_fd, stderr_fd));
        wrapped.wrap(ProcessSession);
        let spawn_guard = self
            .config
            .active_pgids
            .as_ref()
            .map(ActivePgidTracker::begin_spawn);
        let child = spawn_wrapped(&mut wrapped)?;
        let mut guard = ChildGuard::new(child, spawn_guard)?;
        // Drop `wrapped` immediately so the parent releases both pipe write ends
        // (`stdout` and `stderr`) and can observe EOF once all child writers close them.
        drop(wrapped);

        let deadline = Instant::now().checked_add(effective);
        let mut pipe_fd = Some(read_fd);
        let mut written = 0usize;
        let mut buf = [0u8; PIPE_BUF_SIZE];

        loop {
            if cancel.load(Ordering::Acquire) {
                drop(pipe_fd.take());
                guard.teardown_and_reap(false)?;
                return Ok(Exit::Cancelled);
            }

            if child_has_exited(guard.pgid)? {
                // Tear down the process group before the final drain while keeping
                // `pipe_fd` open: bytes `bash` already wrote remain buffered in the
                // kernel pipe, while noisy lingering descendants (e.g. `yes &`) are
                // stopped before they can flood the pipe past `max_output_bytes`.
                let status = guard.teardown_and_reap(true)?;
                if let Some(fd) = pipe_fd.take() {
                    match drain_pipe(
                        &fd,
                        &mut out,
                        &mut buf,
                        &mut written,
                        self.config.max_output_bytes,
                        None,
                    ) {
                        Ok(Drain::Exceeded) => return Ok(Exit::OutputLimit),
                        Ok(Drain::Pending | Drain::Eof) => {}
                        Err(err) => return Err(err),
                    }
                }
                return Ok(exit_from_status(status));
            }

            let slice = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        drop(pipe_fd.take());
                        guard.teardown_and_reap(false)?;
                        return Ok(Exit::Timeout);
                    }
                    dl.saturating_duration_since(now).min(POLL_SLICE)
                }
                None => POLL_SLICE,
            };

            if let Some(fd) = pipe_fd.as_ref() {
                if poll_readable(fd, slice)? {
                    match drain_pipe(
                        fd,
                        &mut out,
                        &mut buf,
                        &mut written,
                        self.config.max_output_bytes,
                        Some(TURN_DRAIN_CAP),
                    ) {
                        Ok(Drain::Pending) => {}
                        Ok(Drain::Eof) => {
                            pipe_fd = None;
                        }
                        Ok(Drain::Exceeded) => {
                            drop(pipe_fd.take());
                            guard.teardown_and_reap(false)?;
                            return Ok(Exit::OutputLimit);
                        }
                        Err(err) => {
                            drop(pipe_fd.take());
                            let _ = guard.teardown_and_reap(false);
                            return Err(err);
                        }
                    }
                }
            } else {
                thread::sleep(slice);
            }
        }
    }
}

enum Drain {
    Pending,
    Eof,
    Exceeded,
}

fn drain_pipe(
    fd: &OwnedFd,
    out: &mut File,
    buf: &mut [u8],
    written: &mut usize,
    limit: usize,
    max_turn_bytes: Option<usize>,
) -> io::Result<Drain> {
    let mut turn_read = 0usize;
    loop {
        let to_read = match max_turn_bytes {
            Some(cap) if turn_read >= cap => return Ok(Drain::Pending),
            Some(cap) => buf.len().min(cap.saturating_sub(turn_read)),
            None => buf.len(),
        };
        match read(fd, &mut buf[..to_read]) {
            Ok(0) => return Ok(Drain::Eof),
            Ok(n) => {
                let remaining = limit.saturating_sub(*written);
                if n > remaining {
                    if remaining > 0 {
                        out.write_all(&buf[..remaining])?;
                        *written += remaining;
                    }
                    return Ok(Drain::Exceeded);
                }
                out.write_all(&buf[..n])?;
                *written += n;
                turn_read += n;
            }
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => return Ok(Drain::Pending),
            Err(err) => return Err(err.into()),
        }
    }
}

fn poll_readable(fd: &OwnedFd, timeout: Duration) -> io::Result<bool> {
    let ts = Timespec::try_from(timeout).unwrap_or(Timespec {
        tv_sec: 0,
        tv_nsec: 10_000_000,
    });
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    match poll(&mut fds, Some(&ts)) {
        Ok(0) | Err(Errno::INTR) => Ok(false),
        Ok(_) => {
            let revents = fds[0].revents();
            if revents.contains(PollFlags::NVAL) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "poll reported invalid pipe descriptor (POLLNVAL)",
                ));
            }
            Ok(revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR))
        }
        Err(err) => Err(err.into()),
    }
}

fn apply_extra_env(cmd: &mut Command, extra_env: &[(String, String)], key_env: &[String]) {
    for (key, value) in extra_env {
        if key.is_empty()
            || key.contains('=')
            || key.contains('\0')
            || value.contains('\0')
            || key_env.iter().any(|secret| secret == key)
        {
            continue;
        }
        cmd.env(key, value);
    }
}

pub(crate) fn create_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "linux")]
    {
        use rustix::pipe::{PipeFlags, pipe_with};
        pipe_with(PipeFlags::CLOEXEC).map_err(io::Error::from)
    }
    #[cfg(not(target_os = "linux"))]
    {
        use rustix::io::{FdFlags, fcntl_setfd};
        let _guard = PIPE_SPAWN_LOCK
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (r, w) = rustix::pipe::pipe().map_err(io::Error::from)?;
        fcntl_setfd(&r, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        fcntl_setfd(&w, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        Ok((r, w))
    }
}

pub(crate) fn spawn_wrapped(wrapped: &mut CommandWrap) -> io::Result<Box<dyn ChildWrapper>> {
    #[cfg(not(target_os = "linux"))]
    let _guard = PIPE_SPAWN_LOCK
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    wrapped.spawn()
}

pub(crate) fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    let flags = fcntl_getfl(fd.as_fd()).map_err(io::Error::from)?;
    fcntl_setfl(fd.as_fd(), flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

fn exit_from_status(status: ExitStatus) -> Exit {
    if let Some(code) = status.code() {
        Exit::Code(code)
    } else if let Some(sig) = status.signal() {
        Exit::Signal(sig)
    } else {
        Exit::Code(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn effective_timeout_clamps_default_and_requested() -> io::Result<()> {
        let dir = tempdir()?;
        let layout = SessionLayout::prepare(dir.path(), "unit_timeout")?;

        let normal = BashRunner::new(
            layout.clone(),
            RunnerConfig {
                default_timeout: Duration::from_secs(30),
                max_timeout: Duration::from_secs(120),
                ..RunnerConfig::default()
            },
        );
        assert_eq!(
            normal.effective_timeout(Duration::ZERO),
            Duration::from_secs(30)
        );
        assert_eq!(
            normal.effective_timeout(Duration::from_secs(45)),
            Duration::from_secs(45)
        );
        assert_eq!(
            normal.effective_timeout(Duration::from_secs(300)),
            Duration::from_secs(120)
        );

        let clamped_default = BashRunner::new(
            layout,
            RunnerConfig {
                default_timeout: Duration::from_secs(120),
                max_timeout: Duration::from_secs(10),
                ..RunnerConfig::default()
            },
        );
        assert_eq!(
            clamped_default.effective_timeout(Duration::ZERO),
            Duration::from_secs(10)
        );
        Ok(())
    }

    #[test]
    fn active_pgid_tracker_waits_for_spawn_guard_and_revokes_before_teardown_finishes()
    -> io::Result<()> {
        // 1a. `contains()` blocks while a spawn is in flight and returns `false` on dropped spawn.
        let tracker = ActivePgidTracker::new();
        let dropped_spawn = tracker.begin_spawn();
        let t_drop = tracker.clone();
        let drop_waiter = thread::spawn(move || t_drop.contains(42_424));
        thread::sleep(Duration::from_millis(20));
        assert!(!drop_waiter.is_finished());
        drop(dropped_spawn);
        assert!(!drop_waiter.join().expect("drop waiter thread panicked"));

        // 1b. `contains()` blocks while a spawn is in flight and returns `true` on `commit()`.
        let committed_spawn = tracker.begin_spawn();
        let t_commit = tracker.clone();
        let commit_waiter = thread::spawn(move || t_commit.contains(42_425));
        thread::sleep(Duration::from_millis(20));
        assert!(!commit_waiter.is_finished());
        let _ = committed_spawn.commit(42_425);
        assert!(commit_waiter.join().expect("commit waiter thread panicked"));
        tracker.remove(42_425);

        // 2. Synchronize `bash` until `trap '' TERM` is installed, then verify
        // `teardown_and_reap` revokes PGID at entry while the 500 ms grace is still running.
        let dir = tempdir()?;
        let ready_tmp = dir.path().join("trap.ready.tmp");
        let ready_file = dir.path().join("trap.ready");
        let script = format!(
            "trap '' TERM; : > '{}' && mv '{}' '{}'; sleep 10",
            ready_tmp.display(),
            ready_tmp.display(),
            ready_file.display(),
        );
        let spawn2 = tracker.begin_spawn();
        let mut cmd = Command::new("bash");
        cmd.args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut wrapped = CommandWrap::from(cmd);
        wrapped.wrap(ProcessSession);
        let child = spawn_wrapped(&mut wrapped)?;
        let mut guard = ChildGuard::new(child, Some(spawn2))?;
        let pgid = guard.pgid.as_raw_nonzero().get();
        drop(wrapped);

        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while !ready_file.exists() && Instant::now() < ready_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ready_file.exists(), "timed out waiting for SIGTERM trap");

        assert!(tracker.contains(pgid));
        let t2 = tracker.clone();
        let teardown = thread::spawn(move || guard.teardown_and_reap(false));
        let deadline = Instant::now() + Duration::from_millis(250);
        while t2.contains(pgid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!t2.contains(pgid), "PGID not revoked at start of teardown");
        assert!(
            !teardown.is_finished(),
            "PGID should be revoked before SIGTERM grace period completes"
        );
        let _ = teardown.join().expect("teardown thread panicked")?;
        assert!(tracker.is_empty());
        Ok(())
    }
}
