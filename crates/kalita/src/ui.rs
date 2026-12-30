/*!
 * Stream separation, terminal sanitization, deterministic exit codes, event
 * observation, poll-bounded cancellable line reading, and interactive TTY
 * prompts for trust and manual approval.
 */
use kalita_core::{
    Record, RunStatus, Stop,
    ports::{Cancel, Event},
    sanitize::{HIDDEN_CHARS_WARNING, sanitize_multi_line, sanitize_single_line},
};
use kalita_host::{ApprovalDecision, ApprovalRequest, Approver, TrustDecision, UnfamiliarKalita};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::{AsFd, BorrowedFd},
    io::{Errno, read as fd_read},
};
use std::{
    io::{self, Write},
    sync::atomic::{AtomicBool, Ordering},
};

pub const EXIT_OK: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_REFUSED: u8 = 2;
pub const EXIT_LIMIT: u8 = 3;
pub const EXIT_CRASH: u8 = 4;
pub const EXIT_INTERRUPTED: u8 = 130;

/// Maximum input line size accepted by interactive trust/approval prompts (4 KiB).
pub const MAX_PROMPT_LINE_BYTES: usize = 4096;

const POLL_SLICE: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 50_000_000,
};

/// Result of reading one bounded line via [`read_line_bounded`].
#[derive(Debug)]
pub enum LineRead {
    Line(String),
    Eof,
    Cancelled,
    TooLong,
    InvalidUtf8,
    Io(io::Error),
}

/// Read one `\n`-terminated UTF-8 line up to `max_bytes` from `fd`, polling in
/// short slices so `cancel` unblocks immediately without losing bytes past `\n`.
pub fn read_line_bounded(
    fd: BorrowedFd<'_>,
    max_bytes: usize,
    cancel: Option<&AtomicBool>,
) -> LineRead {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];

    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return LineRead::Cancelled;
        }
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, Some(&POLL_SLICE)) {
            Ok(0) | Err(Errno::INTR) => continue,
            Ok(_) => {
                let revents = fds[0].revents();
                if revents.contains(PollFlags::NVAL) {
                    return LineRead::Io(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid input descriptor",
                    ));
                }
                if !revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                    continue;
                }
            }
            Err(err) => return LineRead::Io(err.into()),
        }

        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return LineRead::Cancelled;
        }

        match fd_read(fd, &mut byte) {
            Ok(0) => {
                if buf.is_empty() {
                    return LineRead::Eof;
                }
                return decode_line(buf);
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    return decode_line(buf);
                }
                if buf.len() >= max_bytes {
                    return LineRead::TooLong;
                }
                buf.push(byte[0]);
            }
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(err) => return LineRead::Io(err.into()),
        }
    }
}

fn decode_line(buf: Vec<u8>) -> LineRead {
    match String::from_utf8(buf) {
        Ok(text) => LineRead::Line(text),
        Err(_) => LineRead::InvalidUtf8,
    }
}

/// Write a single-line sanitized error message to `stderr`.
pub fn write_error(msg: &str) {
    let safe = sanitize_single_line(msg);
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "error: {safe}");
    let _ = stderr.flush();
}

/// Write a single-line sanitized status message to `stderr`.
pub fn write_status(msg: &str) {
    let safe = sanitize_single_line(msg);
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{safe}");
    let _ = stderr.flush();
}

/// Write a multi-line sanitized problem notice to `stderr`.
pub fn write_problem(msg: &str) {
    let safe = sanitize_multi_line(msg);
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "problem: {safe}");
    let _ = stderr.flush();
}

/// Emit the final completing agent answer to `stdout`.
///
/// Sanitizes multi-line output when `stdout` is a TTY and writes raw text
/// verbatim when piped, appending a trailing newline if non-empty and missing.
pub fn write_answer(answer: &str, stdout_is_tty: bool) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    write_answer_to(&mut stdout, answer, stdout_is_tty)
}

pub fn write_answer_to(
    writer: &mut impl Write,
    answer: &str,
    stdout_is_tty: bool,
) -> io::Result<()> {
    if stdout_is_tty {
        let safe = sanitize_multi_line(answer);
        writer.write_all(safe.as_bytes())?;
        if !safe.is_empty() && !safe.ends_with('\n') {
            writer.write_all(b"\n")?;
        }
    } else {
        writer.write_all(answer.as_bytes())?;
        if !answer.is_empty() && !answer.ends_with('\n') {
            writer.write_all(b"\n")?;
        }
    }
    writer.flush()
}

/// Interactive trust confirmation prompt rendered on `stderr` and read from `stdin`.
pub fn prompt_trust(info: &UnfamiliarKalita) -> TrustDecision {
    let mut stderr = io::stderr().lock();
    let stdin = io::stdin();
    prompt_trust_with_io(info, stdin.as_fd(), &mut stderr, None)
}

fn prompt_trust_with_io(
    info: &UnfamiliarKalita,
    in_fd: BorrowedFd<'_>,
    err: &mut impl Write,
    cancel: Option<&AtomicBool>,
) -> TrustDecision {
    let safe_info = sanitize_single_line(&info.to_string());
    let _ = writeln!(err, "{safe_info}");
    let _ = write!(
        err,
        "Trust this .kalita/ directory? (once/persist/abort) [o/p/A]: "
    );
    let _ = err.flush();

    match read_line_bounded(in_fd, MAX_PROMPT_LINE_BYTES, cancel) {
        LineRead::Line(line) => match line.trim().to_ascii_lowercase().as_str() {
            "o" | "once" => TrustDecision::TrustOnce,
            "p" | "persist" | "always" => TrustDecision::TrustPersist,
            _ => TrustDecision::Abort,
        },
        LineRead::Eof
        | LineRead::Cancelled
        | LineRead::TooLong
        | LineRead::InvalidUtf8
        | LineRead::Io(_) => TrustDecision::Abort,
    }
}

/// Interactive TTY manual command approver implementing [`Approver`].
#[derive(Clone, Copy, Debug, Default)]
pub struct TtyApprover;

impl TtyApprover {
    fn approve_with_io(
        req: &ApprovalRequest,
        cancel: &Cancel,
        in_fd: BorrowedFd<'_>,
        err: &mut impl Write,
    ) -> ApprovalDecision {
        if cancel.load(Ordering::Acquire) {
            return ApprovalDecision::Deny("interrupted".to_owned());
        }

        if req.hidden_chars {
            let _ = writeln!(
                err,
                "[manual approval] {HIDDEN_CHARS_WARNING} command (timeout {}s):",
                req.timeout.as_secs()
            );
        } else {
            let _ = writeln!(
                err,
                "[manual approval] command (timeout {}s):",
                req.timeout.as_secs()
            );
        }
        let _ = writeln!(err, "{}", req.display_command);
        let _ = write!(err, "Allow command? [y/N]: ");
        let _ = err.flush();

        match read_line_bounded(in_fd, MAX_PROMPT_LINE_BYTES, Some(cancel.as_ref())) {
            LineRead::Line(line) => {
                if cancel.load(Ordering::Acquire) {
                    return ApprovalDecision::Deny("interrupted".to_owned());
                }
                match line.trim().to_ascii_lowercase().as_str() {
                    "y" | "yes" => ApprovalDecision::Allow,
                    _ => ApprovalDecision::Deny("denied by operator".to_owned()),
                }
            }
            LineRead::Cancelled => ApprovalDecision::Deny("interrupted".to_owned()),
            LineRead::TooLong => {
                ApprovalDecision::Deny("approval input exceeded maximum length".to_owned())
            }
            LineRead::Eof | LineRead::InvalidUtf8 | LineRead::Io(_) => {
                ApprovalDecision::Deny("denied by operator".to_owned())
            }
        }
    }
}

impl Approver for TtyApprover {
    fn approve(&self, req: &ApprovalRequest, cancel: &Cancel) -> ApprovalDecision {
        let mut stderr = io::stderr().lock();
        let stdin = io::stdin();
        Self::approve_with_io(req, cancel, stdin.as_fd(), &mut stderr)
    }
}

/// Tracks journal events for one run or turn and renders sanitized `stderr` progress.
#[derive(Debug, Default)]
pub struct RunObserver {
    last_reply_text: Option<String>,
    last_stop: Option<Stop>,
    saw_denied: bool,
    crash_recovered: bool,
}

impl RunObserver {
    /// Reset per-turn state before starting a new turn in interactive mode.
    pub fn reset_turn(&mut self) {
        self.last_reply_text = None;
        self.last_stop = None;
        self.saw_denied = false;
    }

    #[must_use]
    pub fn last_reply_text(&self) -> Option<&str> {
        self.last_reply_text.as_deref()
    }

    #[must_use]
    pub const fn last_stop(&self) -> Option<Stop> {
        self.last_stop
    }

    #[must_use]
    pub const fn crash_recovered(&self) -> bool {
        self.crash_recovered
    }

    /// Observe one [`Event`] from `Host::open` or `Host::run_user`.
    pub fn on_event(&mut self, event: Event) {
        match event {
            Event::Saved(records) => {
                for record in records {
                    self.observe_record(record);
                }
            }
            Event::Live(_, _) => {}
            Event::Unload { plan, applied } => {
                let verb = if applied { "unloaded" } else { "would unload" };
                write_status(&format!(
                    "[unload] {verb} from item {} (~{} tokens)",
                    plan.from, plan.freed
                ));
            }
            Event::Problem(msg) => write_problem(&msg),
        }
    }

    fn observe_record(&mut self, record: Record) {
        match record {
            Record::Reply(reply) => {
                self.last_reply_text = Some(reply.text);
            }
            Record::Begin { ticket, out } => {
                write_status(&format!("[run #{ticket}] {}", sanitize_single_line(&out)));
            }
            Record::End { status, .. } => {
                if status == RunStatus::Denied {
                    self.saw_denied = true;
                }
                write_status(&format!("[end] {}", run_status_label(status)));
            }
            Record::Revert { .. } => {
                write_status("[revert] context edit reverted");
            }
            Record::Stop { why, detail } => {
                if why == Stop::Crash {
                    self.crash_recovered = true;
                }
                self.last_stop = Some(why);
                let label = stop_label(why);
                if detail.is_empty() {
                    write_status(&format!("[stop] {label}"));
                } else {
                    write_status(&format!(
                        "[stop] {label}: {}",
                        sanitize_single_line(&detail)
                    ));
                }
            }
            Record::Open(_)
            | Record::User { .. }
            | Record::Ask { .. }
            | Record::Edit { .. }
            | Record::Cancel => {}
        }
    }

    /// Map observed stop/denial/interrupt state to the deterministic CLI exit code.
    #[must_use]
    pub const fn exit_code(&self, interrupted: bool) -> u8 {
        match self.last_stop {
            Some(Stop::Interrupted) => EXIT_INTERRUPTED,
            Some(Stop::Crash) => EXIT_CRASH,
            Some(Stop::Refused) => EXIT_REFUSED,
            Some(Stop::Done) if self.saw_denied => EXIT_REFUSED,
            Some(Stop::Done) => EXIT_OK,
            Some(Stop::Limit | Stop::Truncated | Stop::Overflow) => EXIT_LIMIT,
            Some(Stop::Fault) | None => {
                if interrupted {
                    EXIT_INTERRUPTED
                } else {
                    EXIT_ERROR
                }
            }
        }
    }
}

const fn run_status_label(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Ok => "ok",
        RunStatus::Error => "error",
        RunStatus::Interrupted => "interrupted",
        RunStatus::Denied => "denied",
        RunStatus::NotRun => "not_run",
        RunStatus::Unknown => "unknown",
    }
}

const fn stop_label(why: Stop) -> &'static str {
    match why {
        Stop::Done => "done",
        Stop::Truncated => "truncated",
        Stop::Refused => "refused",
        Stop::Interrupted => "interrupted",
        Stop::Limit => "limit",
        Stop::Overflow => "overflow",
        Stop::Fault => "fault",
        Stop::Crash => "crash",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{error::Error, fs::File, sync::Arc, time::Duration};

    fn pipe_with(bytes: &[u8]) -> Result<rustix::fd::OwnedFd, Box<dyn Error>> {
        let (r, w) = rustix::pipe::pipe()?;
        let mut writer = File::from(w);
        writer.write_all(bytes)?;
        drop(writer);
        Ok(r)
    }

    #[test]
    fn tty_approver_renders_hidden_chars_and_handles_all_decisions() -> Result<(), Box<dyn Error>> {
        let req = ApprovalRequest::new("echo \x1b[31mhi\u{202e}", Duration::from_secs(30));
        assert!(req.hidden_chars);
        let cancel = Arc::new(AtomicBool::new(false));

        // Explicit yes -> Allow and WYSIWYG prompt rendered with warning.
        let mut err_buf = Vec::new();
        let in_yes = pipe_with(b"yes\n")?;
        let allow = TtyApprover::approve_with_io(&req, &cancel, in_yes.as_fd(), &mut err_buf);
        assert_eq!(allow, ApprovalDecision::Allow);
        let prompt = String::from_utf8(err_buf)?;
        assert!(prompt.contains(HIDDEN_CHARS_WARNING));
        assert!(prompt.contains(&req.display_command));
        assert!(!prompt.contains('\x1b'));
        assert!(!prompt.contains('\u{202e}'));

        // EOF, invalid input, oversized (>4 KiB), and pre-cancelled all deny fail-closed.
        let in_eof = pipe_with(b"")?;
        assert!(matches!(
            TtyApprover::approve_with_io(&req, &cancel, in_eof.as_fd(), &mut Vec::new()),
            ApprovalDecision::Deny(_)
        ));
        let in_bad = pipe_with(b"maybe\n")?;
        assert!(matches!(
            TtyApprover::approve_with_io(&req, &cancel, in_bad.as_fd(), &mut Vec::new()),
            ApprovalDecision::Deny(_)
        ));
        let oversized = vec![b'y'; MAX_PROMPT_LINE_BYTES + 16];
        let in_big = pipe_with(&oversized)?;
        assert!(matches!(
            TtyApprover::approve_with_io(&req, &cancel, in_big.as_fd(), &mut Vec::new()),
            ApprovalDecision::Deny(msg) if msg.contains("maximum length")
        ));

        // Unblocks promptly when cancel flag is set on an open idle pipe.
        let (r_idle, _w_idle) = rustix::pipe::pipe()?;
        let cancel_now = Arc::new(AtomicBool::new(true));
        assert!(matches!(
            TtyApprover::approve_with_io(&req, &cancel_now, r_idle.as_fd(), &mut Vec::new()),
            ApprovalDecision::Deny(msg) if msg == "interrupted"
        ));
        Ok(())
    }

    #[test]
    fn write_answer_sanitizes_tty_and_preserves_raw_piped_bytes() -> Result<(), Box<dyn Error>> {
        let raw = "\x1b[31mred\x1b[0m\t\u{202e}ok";

        let mut tty_out = Vec::new();
        write_answer_to(&mut tty_out, raw, true)?;
        assert_eq!(String::from_utf8(tty_out)?, "red    ok\n");

        let mut pipe_out = Vec::new();
        write_answer_to(&mut pipe_out, raw, false)?;
        assert_eq!(String::from_utf8(pipe_out)?, format!("{raw}\n"));
        Ok(())
    }

    #[test]
    fn prompt_trust_aborts_on_oversized_or_eof_input() -> Result<(), Box<dyn Error>> {
        let info = UnfamiliarKalita::default();
        let in_big = pipe_with(&vec![b'p'; MAX_PROMPT_LINE_BYTES + 8])?;
        assert_eq!(
            prompt_trust_with_io(&info, in_big.as_fd(), &mut Vec::new(), None),
            TrustDecision::Abort
        );
        let in_eof = pipe_with(b"")?;
        assert_eq!(
            prompt_trust_with_io(&info, in_eof.as_fd(), &mut Vec::new(), None),
            TrustDecision::Abort
        );
        Ok(())
    }
}
