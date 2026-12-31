/*!
 * Low-level macOS/Linux-portable POSIX PTY opening, `ProcessSession` spawning,
 * non-blocking descriptor helpers, and raw-stream/terminal-mode assertions for
 * the Tier-2 `kalita-tui` PTY suite.
 */
use kalita_tui::{DEC_2026_BEGIN, DEC_2026_END};
use process_wrap::std::{ChildWrapper, CommandWrap, ProcessSession};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::{AsFd, OwnedFd},
    fs::{Mode, OFlags, fcntl_getfl, fcntl_setfl, open},
    io::{Errno, write as fd_write},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{LocalModes, OptionalActions, Winsize, tcgetattr, tcsetattr, tcsetwinsize},
};
use std::{
    io,
    process::{Command, ExitStatus},
    time::{Duration, Instant},
};

#[cfg(not(target_os = "linux"))]
static SPAWN_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(target_os = "linux")]
fn open_pty_master() -> io::Result<OwnedFd> {
    openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC).map_err(io::Error::from)
}

#[cfg(not(target_os = "linux"))]
fn open_pty_master() -> io::Result<OwnedFd> {
    use rustix::io::{FdFlags, fcntl_setfd};
    // Serialize `openpt` + `FD_CLOEXEC` against concurrent `spawn_in_session`
    // calls on platforms lacking `O_CLOEXEC` in `posix_openpt`.
    let _guard = SPAWN_LOCK
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    fcntl_setfd(&master, FdFlags::CLOEXEC)?;
    Ok(master)
}

/// Open a configured `(master, slave)` PTY pair with cooked `ICANON | ECHO`
/// termios, explicit `Winsize`, `FD_CLOEXEC` on both FDs, and non-blocking master.
pub fn open_pty_pair(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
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
    tcsetwinsize(&slave, winsize(cols, rows))?;
    set_nonblocking(&master)?;
    Ok((master, slave))
}

/// Spawn `cmd` inside its own `ProcessSession`, synchronized with non-Linux
/// `openpt` -> `CLOEXEC` setup so no master FD can leak across `fork`/`exec`.
pub fn spawn_in_session(cmd: Command) -> io::Result<Box<dyn ChildWrapper>> {
    #[cfg(not(target_os = "linux"))]
    let _guard = SPAWN_LOCK
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut wrapped = CommandWrap::from(cmd);
    wrapped.wrap(ProcessSession);
    wrapped.spawn()
}

/// Write a short response to a non-blocking FD, retrying `EINTR` and bounded `EAGAIN`.
pub fn write_nonblocking_retry(fd: &OwnedFd, mut bytes: &[u8]) {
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

pub const fn winsize(cols: u16, rows: u16) -> Winsize {
    Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

pub fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    let flags = fcntl_getfl(fd.as_fd()).map_err(io::Error::from)?;
    fcntl_setfl(fd.as_fd(), flags | OFlags::NONBLOCK).map_err(io::Error::from)
}

pub fn duration_to_timespec(d: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(d.subsec_nanos()),
    }
}

pub fn try_wait_retry_intr(child: &mut dyn ChildWrapper) -> io::Result<Option<ExitStatus>> {
    loop {
        match child.try_wait() {
            Ok(status) => return Ok(status),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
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

/// Count non-overlapping occurrences of `needle` inside `haystack`.
#[must_use]
pub fn count_subslice(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let (mut count, mut pos) = (0, 0);
    while pos + needle.len() <= haystack.len() {
        if let Some(rel) = find_subslice(&haystack[pos..], needle) {
            count += 1;
            pos += rel + needle.len();
        } else {
            break;
        }
    }
    count
}

/// Assert every DEC 2026 synchronized update frame (`\x1b[?2026h`..`\x1b[?2026l`)
/// is strictly balanced and non-nested across the entire raw PTY byte stream.
pub fn assert_dec_2026_balanced(raw: &[u8]) {
    let (mut open, mut begins, mut i) = (false, 0usize, 0usize);
    while i < raw.len() {
        if raw[i..].starts_with(DEC_2026_BEGIN) {
            assert!(!open, "nested DEC 2026 begin at byte offset {i}");
            open = true;
            begins += 1;
            i += DEC_2026_BEGIN.len();
        } else if raw[i..].starts_with(DEC_2026_END) {
            open = false;
            i += DEC_2026_END.len();
        } else {
            i += 1;
        }
    }
    assert!(begins > 0, "expected at least one DEC 2026 framed draw");
    assert!(!open, "unclosed DEC 2026 synchronized update block");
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
