/*!
 * Safe-Rust interactive PTY test harness (`rustix::pty` + `ProcessSession` +
 * `vt100::Parser`) for Tier-2 `kalita-tui` tests: pins `TERM=xterm-256color`,
 * retains the `O_NOCTTY | O_CLOEXEC` slave FD for macOS-portable `tcgetattr`,
 * auto-responds to DA1/Kitty capability probes, fails fast on premature child
 * exit, and guarantees RAII process-group killing and child reaping on drop.
 */
use super::pty_io::{
    duration_to_timespec, find_subslice, open_pty_pair, set_nonblocking, spawn_in_session,
    try_wait_retry_intr, winsize, write_nonblocking_retry,
};
use process_wrap::std::ChildWrapper;
use rustix::{
    event::{PollFd, PollFlags, poll},
    fd::OwnedFd,
    io::{Errno, read as fd_read, write as fd_write},
    process::{Pid, Signal, kill_process, kill_process_group},
    termios::{LocalModes, tcgetattr, tcsetwinsize},
};
use std::{
    env, io,
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const DA1_QUERY: &[u8] = b"\x1b[?u\x1b[c";
const DA1_RESPONSE_NO_KITTY: &[u8] = b"\x1b[?62;22c";
const DA1_RESPONSE_WITH_KITTY: &[u8] = b"\x1b[?0u\x1b[?62;22c";

/// Where the child's `stderr` stream is routed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StderrMode {
    /// Route `stderr` to the same PTY slave as `stdout` (serializes exact ordering).
    Pty,
    /// Route `stderr` to an independent non-blocking pipe for telemetry or panic inspection.
    Piped,
}

/// Spawn parameters for a Tier-2 PTY child scenario.
pub struct PtyConfig<'a> {
    pub scenario: &'a str,
    pub cols: u16,
    pub rows: u16,
    pub stderr_mode: StderrMode,
    pub kitty_supported: bool,
}

/// Live PTY-backed child process wrapped in its own `ProcessSession` and paired
/// with a `vt100::Parser` terminal emulator.
pub struct PtyChild {
    master: OwnedFd,
    slave: OwnedFd,
    child: Option<Box<dyn ChildWrapper>>,
    pid: Pid,
    extra_pgid: Option<Pid>,
    parser: vt100::Parser,
    raw_output: Vec<u8>,
    da1_scan_pos: usize,
    kitty_supported: bool,
    stderr_pipe: Option<OwnedFd>,
    stderr_buf: Vec<u8>,
    exited: Option<ExitStatus>,
}

impl PtyChild {
    /// Spawn the current test binary's ignored `pty_child_entrypoint` inside a
    /// fresh `ProcessSession` attached to a real POSIX PTY.
    pub fn spawn(cfg: &PtyConfig<'_>) -> io::Result<Self> {
        let (master, slave) = open_pty_pair(cfg.cols, cfg.rows)?;

        let mut cmd = Command::new(env::current_exe()?);
        cmd.args([
            "--exact",
            "pty_child_entrypoint",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("TERM", "xterm-256color")
        .env("KALITA_TUI_PTY_SCENARIO", cfg.scenario)
        .env_remove("NO_COLOR")
        .env_remove("TMUX")
        .env_remove("TERM_PROGRAM")
        .env_remove("COLORTERM");

        cmd.stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?));
        match cfg.stderr_mode {
            StderrMode::Pty => {
                cmd.stderr(Stdio::from(slave.try_clone()?));
            }
            StderrMode::Piped => {
                cmd.stderr(Stdio::piped());
            }
        }

        let mut child = spawn_in_session(cmd)?;
        let Some(raw_pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("spawned PTY child had invalid PID"));
        };

        let stderr_pipe = match cfg.stderr_mode {
            StderrMode::Pty => None,
            StderrMode::Piped => child.stderr().take().map(OwnedFd::from),
        };

        // Construct the RAII guard immediately before fallible post-spawn setup
        // so the child process group is always killed and reaped on error.
        let pty = Self {
            master,
            slave,
            child: Some(child.into_inner()),
            pid: raw_pid,
            extra_pgid: None,
            parser: vt100::Parser::new(cfg.rows, cfg.cols, 0),
            raw_output: Vec::with_capacity(32 * 1024),
            da1_scan_pos: 0,
            kitty_supported: cfg.kitty_supported,
            stderr_pipe,
            stderr_buf: Vec::new(),
            exited: None,
        };

        if cfg.stderr_mode == StderrMode::Piped {
            let fd = pty
                .stderr_pipe
                .as_ref()
                .ok_or_else(|| io::Error::other("missing piped stderr handle"))?;
            set_nonblocking(fd)?;
        }
        Ok(pty)
    }

    /// Register a secondary worker PGID (for supervised `SIGTSTP` tests) so
    /// signals and `Drop` cleanup cover both process groups.
    pub fn set_extra_pgid(&mut self, pgid: Pid) {
        self.extra_pgid = Some(pgid);
    }

    #[must_use]
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    #[must_use]
    pub fn raw_output(&self) -> &[u8] {
        &self.raw_output
    }

    #[must_use]
    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr_buf).into_owned()
    }

    #[must_use]
    pub fn stderr_bytes(&self) -> &[u8] {
        &self.stderr_buf
    }

    /// Check whether the PTY slave line discipline has cooked mode (`ICANON | ECHO`).
    pub fn is_cooked_termios(&self) -> io::Result<bool> {
        let termios = tcgetattr(&self.slave)?;
        Ok(termios
            .local_modes
            .contains(LocalModes::ICANON | LocalModes::ECHO))
    }

    /// Send a POSIX signal to the session leader child process.
    pub fn send_signal(&self, sig: Signal) -> io::Result<()> {
        kill_process(self.pid, sig).map_err(io::Error::from)
    }

    /// Send a POSIX signal to an explicit process group (with PID fallback).
    pub fn send_signal_group(pgid: Pid, sig: Signal) -> io::Result<()> {
        kill_process_group(pgid, sig)
            .or_else(|_| kill_process(pgid, sig))
            .map_err(io::Error::from)
    }

    /// Resize the PTY via `tcsetwinsize`, update `vt100`, and deliver `SIGWINCH`.
    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        tcsetwinsize(&self.slave, winsize(cols, rows))?;
        self.parser.screen_mut().set_size(rows, cols);
        Self::send_signal_group(self.extra_pgid.unwrap_or(self.pid), Signal::WINCH)
    }

    /// Write raw bytes to the PTY master without deadlocking on concurrent output.
    pub fn write_all(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !bytes.is_empty() {
            match fd_write(&self.master, bytes) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "PTY master wrote 0 bytes",
                    ));
                }
                Ok(n) => bytes = &bytes[n..],
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => {
                    self.drain_available();
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "PTY master write timed out",
                        ));
                    }
                    let ts = duration_to_timespec(rem.min(Duration::from_millis(25)));
                    let mut fds = [PollFd::new(&self.master, PollFlags::OUT | PollFlags::IN)];
                    let _ = poll(&mut fds, Some(&ts));
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    /// Poll PTY master and optional `stderr` pipe until `predicate(self)` holds,
    /// failing fast if the child exits prematurely or `timeout` elapses.
    pub fn wait_until(
        &mut self,
        mut predicate: impl FnMut(&Self) -> bool,
        timeout: Duration,
        label: &str,
    ) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            self.drain_available();
            if predicate(self) {
                return Ok(());
            }
            if self.exited.is_none()
                && let Some(child) = self.child.as_mut()
                && let Some(status) = try_wait_retry_intr(child.as_mut())?
            {
                self.exited = Some(status);
                self.drain_after_exit();
                if predicate(self) {
                    return Ok(());
                }
                return Err(io::Error::other(format!(
                    "PTY child exited prematurely ({status}) while waiting for '{label}'\n--- vt100 screen ({:?}) ---\n{}\n--- stderr ---\n{}",
                    self.screen().size(),
                    self.screen().contents(),
                    self.stderr_str()
                )));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for '{label}'\n--- vt100 screen ({:?}) ---\n{}\n--- stderr ---\n{}\n--- raw_output_len={} ---",
                        self.screen().size(),
                        self.screen().contents(),
                        self.stderr_str(),
                        self.raw_output.len()
                    ),
                ));
            }
            self.pump_once(rem.min(Duration::from_millis(25)));
        }
    }

    /// Wait for the child to exit while continuously draining PTY output and `stderr`.
    pub fn wait_exit(&mut self, timeout: Duration) -> io::Result<ExitStatus> {
        if let Some(status) = self.exited {
            return Ok(status);
        }
        let deadline = Instant::now() + timeout;
        loop {
            self.drain_available();
            let Some(child) = self.child.as_mut() else {
                return Err(io::Error::other("PTY child handle missing"));
            };
            if let Some(status) = try_wait_retry_intr(child.as_mut())? {
                self.exited = Some(status);
                self.drain_after_exit();
                return Ok(status);
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for PTY child exit\n--- vt100 screen ---\n{}\n--- stderr ---\n{}",
                        self.screen().contents(),
                        self.stderr_str()
                    ),
                ));
            }
            self.pump_once(rem.min(Duration::from_millis(15)));
        }
    }

    /// Drain currently readable bytes from master and `stderr` without blocking.
    pub fn drain_available(&mut self) {
        let mut buf = [0u8; 8192];
        loop {
            match fd_read(&self.master, &mut buf) {
                Ok(0) | Err(Errno::AGAIN | Errno::IO) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    self.raw_output.extend_from_slice(chunk);
                    self.parser.process(chunk);
                }
                Err(Errno::INTR) => {}
                Err(_) => break,
            }
        }
        self.respond_to_da1_queries();

        let mut close_stderr = false;
        if let Some(stderr_fd) = &self.stderr_pipe {
            loop {
                match fd_read(stderr_fd, &mut buf) {
                    Ok(0) => {
                        close_stderr = true;
                        break;
                    }
                    Ok(n) => self.stderr_buf.extend_from_slice(&buf[..n]),
                    Err(Errno::INTR) => {}
                    Err(Errno::AGAIN) => break,
                    Err(_) => {
                        close_stderr = true;
                        break;
                    }
                }
            }
        }
        if close_stderr {
            self.stderr_pipe = None;
        }
    }

    fn drain_after_exit(&mut self) {
        let settle = Instant::now() + Duration::from_millis(50);
        loop {
            let (before_out, before_err) = (self.raw_output.len(), self.stderr_buf.len());
            self.drain_available();
            if self.raw_output.len() == before_out && self.stderr_buf.len() == before_err {
                let rem = settle.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let ts = duration_to_timespec(rem.min(Duration::from_millis(5)));
                let ready = if let Some(stderr_fd) = &self.stderr_pipe {
                    let mut fds = [
                        PollFd::new(&self.master, PollFlags::IN),
                        PollFd::new(stderr_fd, PollFlags::IN),
                    ];
                    match poll(&mut fds, Some(&ts)) {
                        Ok(n) if n > 0 => {
                            let m_in = fds[0].revents().contains(PollFlags::IN);
                            let e_in = fds[1].revents().contains(PollFlags::IN);
                            let e_hup =
                                fds[1].revents().intersects(PollFlags::HUP | PollFlags::ERR);
                            if e_hup && !e_in {
                                self.stderr_pipe = None;
                            }
                            m_in || e_in
                        }
                        _ => false,
                    }
                } else {
                    let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
                    match poll(&mut fds, Some(&ts)) {
                        Ok(n) if n > 0 => {
                            let rev = fds[0].revents();
                            rev.contains(PollFlags::IN) && !rev.contains(PollFlags::HUP)
                        }
                        _ => false,
                    }
                };
                if !ready {
                    break;
                }
            }
        }
        self.drain_available();
    }

    fn pump_once(&mut self, timeout: Duration) {
        let ts = duration_to_timespec(timeout);
        if let Some(stderr_fd) = &self.stderr_pipe {
            let mut fds = [
                PollFd::new(&self.master, PollFlags::IN),
                PollFd::new(stderr_fd, PollFlags::IN),
            ];
            let _ = poll(&mut fds, Some(&ts));
        } else {
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&ts));
        }
        self.drain_available();
    }

    fn respond_to_da1_queries(&mut self) {
        let reply = if self.kitty_supported {
            DA1_RESPONSE_WITH_KITTY
        } else {
            DA1_RESPONSE_NO_KITTY
        };
        while self.da1_scan_pos < self.raw_output.len() {
            let slice = &self.raw_output[self.da1_scan_pos..];
            if let Some(rel) = find_subslice(slice, DA1_QUERY) {
                self.da1_scan_pos += rel + DA1_QUERY.len();
                write_nonblocking_retry(&self.master, reply);
            } else {
                let tail_start = self
                    .raw_output
                    .len()
                    .saturating_sub(DA1_QUERY.len().saturating_sub(1));
                self.da1_scan_pos = self.da1_scan_pos.max(tail_start);
                break;
            }
        }
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        if self.exited.is_some() {
            return;
        }
        if let Some(worker) = self.extra_pgid {
            let _ = Self::send_signal_group(worker, Signal::CONT);
            let _ = Self::send_signal_group(worker, Signal::KILL);
        }
        let _ = Self::send_signal_group(self.pid, Signal::CONT);
        let _ = Self::send_signal_group(self.pid, Signal::KILL);
        if let Some(mut child) = self.child.take() {
            loop {
                match child.wait() {
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Ok(_) | Err(_) => break,
                }
            }
        }
    }
}
