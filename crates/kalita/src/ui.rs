/*!
 * Stream separation, terminal sanitization, deterministic exit codes, event
 * observation, poll-bounded cancellable line reading, and interactive TTY
 * trust confirmation for CLI subcommands.
 */
use kalita_core::{
    Record, RunStatus, Stop,
    ports::Event,
    sanitize::{sanitize_multi_line, sanitize_single_line},
};
use kalita_host::{TrustDecision, UnfamiliarKalita};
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
    Io,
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
                    return LineRead::Io;
                }
                if !revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                    continue;
                }
            }
            Err(_) => return LineRead::Io,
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
            Err(_) => return LineRead::Io,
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
        | LineRead::Io => TrustDecision::Abort,
    }
}

/// Tracks journal events for one run or turn and renders sanitized `stderr` progress.
#[derive(Debug, Default)]
pub struct RunObserver {
    last_reply_text: Option<String>,
    last_stop: Option<Stop>,
    saw_denied: bool,
    saw_unknown_command: bool,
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

    #[must_use]
    pub const fn saw_unknown_command(&self) -> bool {
        self.saw_unknown_command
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
                if status == RunStatus::Unknown {
                    self.saw_unknown_command = true;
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

pub(crate) const fn stop_label(why: Stop) -> &'static str {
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
mod tests;
