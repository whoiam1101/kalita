/*!
 * Terminal lifecycle driver for `kalita-tui`: lock-free idempotent TTY teardown
 * (exact DEC 2026 -> Kitty -> mouse -> Bracketed Paste -> Alternate Screen ->
 * raw mode order), DEC 2026 single-`write_all` frame flush, write-only `OSC 52`
 * emission, environment detection (`TuiEnv`), and panic hook restoration.
 */
pub mod panic;
#[cfg(test)]
mod tests;

pub use panic::{
    MAX_PANIC_PAYLOAD_BYTES, PanicHookGuard, format_panic_info, format_panic_message,
    sanitize_and_redact_panic,
};

use ratatui::{
    Frame, Terminal,
    backend::{Backend, ClearType, CrosstermBackend},
    crossterm::{
        Command as CrosstermCommand,
        event::{KeyboardEnhancementFlags, PushKeyboardEnhancementFlags},
        terminal::{disable_raw_mode, enable_raw_mode, size, supports_keyboard_enhancement},
    },
};
use rustix::io::Errno;
use std::{
    cell::RefCell,
    env,
    io::{self, Write},
    os::fd::{AsFd, BorrowedFd},
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
};

/// DEC 2026 Begin Synchronized Update (`CSI ? 2026 h`).
pub const DEC_2026_BEGIN: &[u8] = b"\x1b[?2026h";
/// DEC 2026 End Synchronized Update (`CSI ? 2026 l`).
pub const DEC_2026_END: &[u8] = b"\x1b[?2026l";
/// Kitty keyboard protocol pop (`CSI < u`).
pub const KITTY_POP: &[u8] = b"\x1b[<u";
/// Normal button/wheel + SGR extended mouse reporting (intentionally omits `?1003h` all-motion hover).
pub const MOUSE_ENABLE: &[u8] = b"\x1b[?1000h\x1b[?1006h";
/// Disable SGR extended + normal button/wheel mouse reporting.
pub const MOUSE_DISABLE: &[u8] = b"\x1b[?1006l\x1b[?1000l";
/// Enable Bracketed Paste (`CSI ? 2004 h`).
pub const BRACKETED_PASTE_ENABLE: &[u8] = b"\x1b[?2004h";
/// Disable Bracketed Paste (`CSI ? 2004 l`).
pub const BRACKETED_PASTE_DISABLE: &[u8] = b"\x1b[?2004l";
/// Enter Alternate Screen (`CSI ? 1049 h`).
pub const ALT_SCREEN_ENTER: &[u8] = b"\x1b[?1049h";
/// Leave Alternate Screen (`CSI ? 1049 l`) and show cursor (`CSI ? 25 h`).
pub const ALT_SCREEN_LEAVE_SHOW_CURSOR: &[u8] = b"\x1b[?1049l\x1b[?25h";

static TTY_ACTIVE: AtomicBool = AtomicBool::new(false);
static KITTY_ENABLED: AtomicBool = AtomicBool::new(false);
static MOUSE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Environment capability flags read once at TUI startup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TuiEnv {
    pub no_color: bool,
    pub truecolor: bool,
    pub in_tmux: bool,
    pub is_apple_terminal: bool,
}

impl TuiEnv {
    /// Detect terminal environment flags from the current process environment.
    #[must_use]
    pub fn from_env() -> Self {
        let no_color = env::var("NO_COLOR").ok();
        let colorterm = env::var("COLORTERM").ok();
        let tmux = env::var("TMUX").ok();
        let term_program = env::var("TERM_PROGRAM").ok();
        Self::from_values(
            no_color.as_deref(),
            colorterm.as_deref(),
            tmux.as_deref(),
            term_program.as_deref(),
        )
    }

    /// Pure parser for environment flags (`NO_COLOR`, `COLORTERM`, `TMUX`, `TERM_PROGRAM`).
    #[must_use]
    pub fn from_values(
        no_color: Option<&str>,
        colorterm: Option<&str>,
        tmux: Option<&str>,
        term_program: Option<&str>,
    ) -> Self {
        let no_color = no_color.is_some_and(|v| !v.is_empty());
        let truecolor = colorterm.is_some_and(|v| {
            let trimmed = v.trim();
            trimmed.eq_ignore_ascii_case("truecolor") || trimmed.eq_ignore_ascii_case("24bit")
        });
        let in_tmux = tmux.is_some_and(|v| !v.is_empty());
        let is_apple_terminal = term_program == Some("Apple_Terminal");
        Self {
            no_color,
            truecolor,
            in_tmux,
            is_apple_terminal,
        }
    }
}

/// Build the exact TTY teardown byte sequence specified in `docs/tui.md` §8.2:
/// 1. `CSI ? 2026 l`
/// 2. `PopKeyboardEnhancementFlags` (`CSI < u`) only if `kitty` is `true`
/// 3. Disable mouse capture (`CSI ? 1006 l` + `CSI ? 1000 l`) only if `mouse` is `true`
/// 4. Disable Bracketed Paste (`CSI ? 2004 l`)
/// 5. Leave Alternate Screen (`CSI ? 1049 l`) + show cursor (`CSI ? 25 h`)
#[must_use]
pub fn build_teardown_sequence(kitty: bool, mouse: bool) -> Vec<u8> {
    let mut seq = Vec::with_capacity(64);
    seq.extend_from_slice(DEC_2026_END);
    if kitty {
        seq.extend_from_slice(KITTY_POP);
    }
    if mouse {
        seq.extend_from_slice(MOUSE_DISABLE);
    }
    seq.extend_from_slice(BRACKETED_PASTE_DISABLE);
    seq.extend_from_slice(ALT_SCREEN_LEAVE_SHOW_CURSOR);
    seq
}

/// Lock-free, idempotent TTY teardown safe to invoke from `Drop`, panic hooks,
/// `SIGTERM`/`SIGHUP` handlers, and `Ctrl+Z` suspend.
///
/// Writes directly to `stdout` file descriptor without acquiring any mutex and
/// ignores write errors so restoration never deadlocks or panics.
pub fn teardown_tty_once() {
    if let Some(seq) = take_teardown_sequence(&TTY_ACTIVE, &KITTY_ENABLED, &MOUSE_ENABLED) {
        write_fd_best_effort(io::stdout().as_fd(), &seq);
        let _ = disable_raw_mode();
    }
}

pub(crate) fn take_teardown_sequence(
    active: &AtomicBool,
    kitty: &AtomicBool,
    mouse: &AtomicBool,
) -> Option<Vec<u8>> {
    if !active.swap(false, Ordering::AcqRel) {
        return None;
    }
    let pop_kitty = kitty.swap(false, Ordering::AcqRel);
    let disable_mouse = mouse.swap(false, Ordering::AcqRel);
    Some(build_teardown_sequence(pop_kitty, disable_mouse))
}

/// Write a write-only `OSC 52` clipboard escape sequence to `stdout` and flush.
/// No-op if the TTY session is no longer active (e.g., after panic/exit teardown).
pub fn write_osc52(seq: &str) -> io::Result<()> {
    if !TTY_ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    if !TTY_ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    stdout.write_all(seq.as_bytes())?;
    stdout.flush()
}

#[derive(Clone)]
struct SharedFrameBuf(Rc<RefCell<Vec<u8>>>);

impl SharedFrameBuf {
    fn with_capacity(cap: usize) -> Self {
        Self(Rc::new(RefCell::new(Vec::with_capacity(cap))))
    }
}

impl Write for SharedFrameBuf {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Owns the active Alternate Screen `ratatui::Terminal` backed by an in-memory
/// frame buffer for atomic DEC 2026 single-`write_all` flushing.
pub struct TtySession {
    terminal: Terminal<CrosstermBackend<SharedFrameBuf>>,
    frame_buf: SharedFrameBuf,
}

impl TtySession {
    /// Enter raw mode, Alternate Screen, Bracketed Paste, optional mouse capture,
    /// and Kitty keyboard enhancement (only when supported), arming idempotent teardown.
    pub fn enter(mouse_capture: bool) -> io::Result<Self> {
        enter_tty_modes(mouse_capture)?;
        let frame_buf = SharedFrameBuf::with_capacity(16 * 1024);
        let backend = CrosstermBackend::new(frame_buf.clone());
        let terminal = match Terminal::new(backend) {
            Ok(term) => term,
            Err(err) => {
                teardown_tty_once();
                return Err(err);
            }
        };
        Ok(Self {
            terminal,
            frame_buf,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_fixed_viewport(width: u16, height: u16) -> io::Result<Self> {
        use ratatui::{TerminalOptions, Viewport, layout::Rect};
        let frame_buf = SharedFrameBuf::with_capacity(4096);
        let backend = CrosstermBackend::new(frame_buf.clone());
        let terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
            },
        )?;
        Ok(Self {
            terminal,
            frame_buf,
        })
    }

    /// Query current terminal dimensions `(columns, rows)`.
    pub fn size(&self) -> io::Result<(u16, u16)> {
        size()
    }

    /// Render one frame into the in-memory buffer wrapped in DEC 2026 markers and
    /// emit the entire frame in a single buffered `stdout.write_all` + `flush`.
    /// No-op once `TTY_ACTIVE` has been cleared by teardown.
    pub fn draw(
        &mut self,
        force_clear: bool,
        render_fn: impl FnOnce(&mut Frame<'_>),
    ) -> io::Result<()> {
        if !TTY_ACTIVE.load(Ordering::Acquire) {
            return Ok(());
        }
        self.render_into_frame_buf(force_clear, render_fn)?;
        let mut stdout = io::stdout().lock();
        if !TTY_ACTIVE.load(Ordering::Acquire) {
            return Ok(());
        }
        let buf = self.frame_buf.0.borrow();
        stdout.write_all(&buf)?;
        stdout.flush()
    }

    /// Render one DEC 2026-framed update into an explicit writer (also used by tests).
    pub fn draw_to_writer(
        &mut self,
        writer: &mut impl Write,
        force_clear: bool,
        render_fn: impl FnOnce(&mut Frame<'_>),
    ) -> io::Result<()> {
        self.render_into_frame_buf(force_clear, render_fn)?;
        let buf = self.frame_buf.0.borrow();
        writer.write_all(&buf)?;
        writer.flush()
    }

    fn render_into_frame_buf(
        &mut self,
        force_clear: bool,
        render_fn: impl FnOnce(&mut Frame<'_>),
    ) -> io::Result<()> {
        {
            let mut buf = self.frame_buf.0.borrow_mut();
            buf.clear();
            buf.extend_from_slice(DEC_2026_BEGIN);
        }
        if force_clear {
            self.terminal.backend_mut().clear_region(ClearType::All)?;
            self.terminal.swap_buffers();
            self.terminal.current_buffer_mut().reset();
            self.terminal.swap_buffers();
        }
        self.terminal.draw(render_fn)?;
        self.frame_buf
            .0
            .borrow_mut()
            .extend_from_slice(DEC_2026_END);
        Ok(())
    }

    /// Tear down active TTY modes before `SIGTSTP` suspend.
    pub fn suspend_teardown(&mut self) {
        teardown_tty_once();
    }

    /// Restore raw mode, Alternate Screen, Bracketed Paste, active `mouse_capture`,
    /// Kitty flags (when supported), re-arm teardown, and query dimensions.
    ///
    /// If already active (e.g., an external `SIGCONT` without prior `Ctrl+Z`),
    /// runs `teardown_tty_once()` first so any active Kitty stack entry is popped
    /// once and `disable_raw_mode()` clears cached termios before re-entering.
    /// Does not emit a blank intermediate frame; callers follow with `draw(true, ...)`.
    pub fn resume_from_suspend(&mut self, mouse_capture: bool) -> io::Result<(u16, u16)> {
        if TTY_ACTIVE.load(Ordering::Acquire) {
            teardown_tty_once();
        }
        enter_tty_modes(mouse_capture)?;
        size()
    }

    /// Toggle mouse capture live and keep the atomic teardown flag synchronized.
    /// No-op once `TTY_ACTIVE` has been cleared by teardown.
    pub fn set_mouse_capture(&mut self, enabled: bool) -> io::Result<()> {
        if !TTY_ACTIVE.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        if !TTY_ACTIVE.load(Ordering::Acquire) {
            return Ok(());
        }
        if enabled {
            MOUSE_ENABLED.store(true, Ordering::Release);
        }
        let seq = if enabled { MOUSE_ENABLE } else { MOUSE_DISABLE };
        stdout.write_all(seq)?;
        stdout.flush()?;
        if !enabled {
            MOUSE_ENABLED.store(false, Ordering::Release);
        }
        Ok(())
    }
}

impl Drop for TtySession {
    fn drop(&mut self) {
        teardown_tty_once();
    }
}

fn enter_tty_modes(mouse_capture: bool) -> io::Result<()> {
    enable_raw_mode()?;
    // Arm teardown immediately after entering raw mode so any partial-init failure
    // or panic restores the terminal cleanly.
    TTY_ACTIVE.store(true, Ordering::Release);
    KITTY_ENABLED.store(false, Ordering::Release);
    // Set MOUSE_ENABLED before emitting mouse-enable escapes so partial-write
    // rollback always emits MOUSE_DISABLE.
    MOUSE_ENABLED.store(mouse_capture, Ordering::Release);

    let result = (|| -> io::Result<()> {
        let mut enter_seq = Vec::with_capacity(64);
        enter_seq.extend_from_slice(ALT_SCREEN_ENTER);
        enter_seq.extend_from_slice(BRACKETED_PASTE_ENABLE);
        if mouse_capture {
            enter_seq.extend_from_slice(MOUSE_ENABLE);
        }
        {
            let mut stdout = io::stdout().lock();
            stdout.write_all(&enter_seq)?;
            stdout.flush()?;
        }

        if matches!(supports_keyboard_enhancement(), Ok(true)) {
            let mut kitty_seq = Vec::with_capacity(32);
            append_command(
                &mut kitty_seq,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
            );
            let mut stdout = io::stdout().lock();
            if stdout.write_all(&kitty_seq).is_ok() && stdout.flush().is_ok() {
                KITTY_ENABLED.store(true, Ordering::Release);
            }
        }
        Ok(())
    })();

    if result.is_err() {
        teardown_tty_once();
    }
    result
}

fn append_command(buf: &mut Vec<u8>, cmd: impl CrosstermCommand) {
    let mut s = String::new();
    if cmd.write_ansi(&mut s).is_ok() {
        buf.extend_from_slice(s.as_bytes());
    }
}

pub(crate) fn write_fd_best_effort(fd: BorrowedFd<'_>, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        match rustix::io::write(fd, bytes) {
            Ok(0) => break,
            Ok(n) => bytes = &bytes[n..],
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
}
