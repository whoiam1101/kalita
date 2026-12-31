/*!
 * Safe-Rust `rustix::pty` + `ProcessSession` + `vt100::Parser` child driver
 * for end-to-end `kalita` binary PTY smoke tests: retains the `O_NOCTTY |
 * O_CLOEXEC` slave FD for macOS-portable `tcgetattr`, isolates runtime socket
 * env vars, fails fast on premature exit, and guarantees RAII reaping on drop.
 */
use super::PtyTestEnv;
use process_wrap::std::{ChildWrapper, CommandWrap, ProcessSession};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::{AsFd, OwnedFd},
    fs::{Mode, OFlags, fcntl_getfl, fcntl_setfl, open},
    io::{Errno, read as fd_read, write as fd_write},
    process::{Pid, Signal, kill_process, kill_process_group},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{LocalModes, OptionalActions, Winsize, tcgetattr, tcsetattr, tcsetwinsize},
};
use std::{
    io,
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const DA1_QUERY: &[u8] = b"\x1b[?u\x1b[c";
const DA1_RESPONSE_NO_KITTY: &[u8] = b"\x1b[?62;22c";

#[cfg(not(target_os = "linux"))]
static SPAWN_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(target_os = "linux")]
fn open_pty_master() -> io::Result<OwnedFd> {
    openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).map_err(io::Error::from)
}

#[cfg(not(target_os = "linux"))]
fn open_pty_master() -> io::Result<OwnedFd> {
    use rustix::io::{FdFlags, fcntl_setfd};
    let _guard = SPAWN_LOCK
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    fcntl_setfd(&master, FdFlags::CLOEXEC)?;
    Ok(master)
}

fn spawn_in_session(cmd: Command) -> io::Result<Box<dyn ChildWrapper>> {
    #[cfg(not(target_os = "linux"))]
    let _guard = SPAWN_LOCK
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut wrapped = CommandWrap::from(cmd);
    wrapped.wrap(ProcessSession);
    wrapped.spawn()
}

/// Live PTY-backed `kalita` binary process wrapped in `ProcessSession` + `vt100`.
pub struct KalitaPty {
    master: OwnedFd,
    slave: OwnedFd,
    child: Option<Box<dyn ChildWrapper>>,
    pid: Pid,
    parser: vt100::Parser,
    raw_output: Vec<u8>,
    da1_scan_pos: usize,
    exited: Option<ExitStatus>,
}

impl KalitaPty {
    pub fn spawn(
        env: &PtyTestEnv,
        args: &[&str],
        term: &str,
        cols: u16,
        rows: u16,
    ) -> io::Result<Self> {
        let master = open_pty_master()?;
        grantpt(&master)?;
        unlockpt(&master)?;

        let slave_name = ptsname(&master, Vec::new())?;
        let slave = open(
            slave_name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;

        let mut termios = tcgetattr(&slave)?;
        termios.local_modes |= LocalModes::ICANON | LocalModes::ECHO;
        tcsetattr(&slave, OptionalActions::Now, &termios)?;

        let ws = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&slave, ws)?;
        set_nonblocking(&master)?;

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kalita"));
        cmd.args(args)
            .current_dir(&env.project)
            .env("HOME", &env.home)
            .env("XDG_CONFIG_HOME", &env.xdg_config)
            .env("XDG_STATE_HOME", &env.xdg_state)
            .env("TMPDIR", &env.tmpdir)
            .env("TERM", term)
            .env_remove("KALITA_MEM_SOCK")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("NO_COLOR")
            .env_remove("TMUX")
            .env_remove("TERM_PROGRAM")
            .env_remove("COLORTERM");

        cmd.stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave.try_clone()?));

        let mut child = spawn_in_session(cmd)?;
        let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("spawned kalita PTY child had invalid PID"));
        };

        Ok(Self {
            master,
            slave,
            child: Some(child.into_inner()),
            pid,
            parser: vt100::Parser::new(rows, cols, 0),
            raw_output: Vec::with_capacity(16 * 1024),
            da1_scan_pos: 0,
            exited: None,
        })
    }

    #[must_use]
    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    #[must_use]
    pub fn raw_output(&self) -> &[u8] {
        &self.raw_output
    }

    /// Check whether the PTY slave line discipline has cooked mode (`ICANON | ECHO`).
    pub fn is_cooked_termios(&self) -> io::Result<bool> {
        let termios = tcgetattr(&self.slave)?;
        Ok(termios
            .local_modes
            .contains(LocalModes::ICANON | LocalModes::ECHO))
    }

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
                    "kalita PTY exited prematurely ({status}) while waiting for '{label}'\n--- vt100 screen ---\n{}\n--- raw_output_len={} ---",
                    self.screen().contents(),
                    self.raw_output.len()
                )));
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for '{label}'\n--- vt100 screen ---\n{}\n--- raw_output_len={} ---",
                        self.screen().contents(),
                        self.raw_output.len()
                    ),
                ));
            }
            let ts = duration_to_timespec(rem.min(Duration::from_millis(25)));
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&ts));
        }
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> io::Result<ExitStatus> {
        if let Some(status) = self.exited {
            return Ok(status);
        }
        let deadline = Instant::now() + timeout;
        loop {
            self.drain_available();
            let Some(child) = self.child.as_mut() else {
                return Err(io::Error::other("kalita PTY child handle missing"));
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
                        "timed out waiting for kalita PTY exit\n--- vt100 screen ---\n{}",
                        self.screen().contents()
                    ),
                ));
            }
            let ts = duration_to_timespec(rem.min(Duration::from_millis(15)));
            let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
            let _ = poll(&mut fds, Some(&ts));
        }
    }

    fn drain_available(&mut self) {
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
        while self.da1_scan_pos < self.raw_output.len() {
            let slice = &self.raw_output[self.da1_scan_pos..];
            if let Some(rel) = find_subslice(slice, DA1_QUERY) {
                self.da1_scan_pos += rel + DA1_QUERY.len();
                write_nonblocking_retry(&self.master, DA1_RESPONSE_NO_KITTY);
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

    fn drain_after_exit(&mut self) {
        let settle = Instant::now() + Duration::from_millis(50);
        loop {
            let before = self.raw_output.len();
            self.drain_available();
            if self.raw_output.len() == before {
                let rem = settle.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let ts = duration_to_timespec(rem.min(Duration::from_millis(5)));
                let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
                match poll(&mut fds, Some(&ts)) {
                    Ok(n) if n > 0 => {
                        let rev = fds[0].revents();
                        if !rev.contains(PollFlags::IN) || rev.contains(PollFlags::HUP) {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
        self.drain_available();
    }
}

impl Drop for KalitaPty {
    fn drop(&mut self) {
        if self.exited.is_some() {
            return;
        }
        let _ = kill_process_group(self.pid, Signal::CONT);
        let _ = kill_process_group(self.pid, Signal::KILL);
        let _ = kill_process(self.pid, Signal::KILL);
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

/// Find the first byte offset of `needle` inside `haystack`.
#[must_use]
pub fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Assert `vt100::Screen` reflects full terminal mode restoration after teardown.
pub fn assert_vt100_restored(screen: &vt100::Screen) {
    assert!(!screen.alternate_screen(), "still in Alternate Screen");
    assert!(!screen.hide_cursor(), "cursor remained hidden");
    assert!(!screen.bracketed_paste(), "Bracketed Paste remained active");
    assert_eq!(
        screen.mouse_protocol_mode(),
        vt100::MouseProtocolMode::None,
        "mouse protocol remained active"
    );
}

fn write_nonblocking_retry(fd: &OwnedFd, mut bytes: &[u8]) {
    let deadline = Instant::now() + Duration::from_millis(50);
    while !bytes.is_empty() {
        match fd_write(fd, bytes) {
            Ok(0) => break,
            Ok(n) => bytes = &bytes[n..],
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let ts = duration_to_timespec(rem.min(Duration::from_millis(5)));
                let mut fds = [PollFd::new(fd, PollFlags::OUT)];
                let _ = poll(&mut fds, Some(&ts));
            }
            Err(_) => break,
        }
    }
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    let flags = fcntl_getfl(fd.as_fd()).map_err(io::Error::from)?;
    fcntl_setfl(fd.as_fd(), flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

fn duration_to_timespec(d: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(d.subsec_nanos()),
    }
}

fn try_wait_retry_intr(child: &mut dyn ChildWrapper) -> io::Result<Option<ExitStatus>> {
    loop {
        match child.try_wait() {
            Ok(status) => return Ok(status),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}
