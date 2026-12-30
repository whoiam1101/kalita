/*!
 * Background worker management for `Host`: thread spawning for blocking
 * `Model::ask` and `Executor::run` calls, panic detection via RAII drop guards,
 * UTF-8-safe bounded inline output preview reading, and `transcript.json` edit
 * validation.
 */
use crate::{
    host::types::{HostConfig, HostError},
    layout::SessionLayout,
    transcript::TranscriptMirror,
};
use kalita_core::{
    Call, Fault, Illegal, Json, Reply, RunStatus, State, Ticket,
    ports::{Cancel, Executor, Exit, Live, Model, Request},
};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// External control commands that may arrive while a turn is active or idle.
#[derive(Clone, Debug)]
pub(super) enum HostCommand {
    User {
        text: String,
        item: Json,
        human: bool,
    },
    Interrupt,
}

/// Completed command execution outcome sent back from a runner worker thread.
pub(super) struct RunOutcome {
    pub(super) status: RunStatus,
    pub(super) text: String,
    pub(super) edit: Option<Vec<Json>>,
    pub(super) problem: Option<String>,
}

/// Unified message type delivered to the host event loop.
pub(super) enum LoopMsg {
    Command(HostCommand),
    Live(Ticket, Live),
    AskDone(Ticket, Result<Reply, Fault>),
    RunDone(Ticket, RunOutcome),
    WorkerPanicked(Ticket),
}

/// Active worker thread and its shared cancellation flag.
pub(super) struct WorkerHandle {
    cancel: Cancel,
    join: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub(super) fn join(mut self) -> Result<(), HostError> {
        if let Some(handle) = self.join.take()
            && handle.join().is_err()
        {
            return Err(HostError::WorkerPanicked);
        }
        Ok(())
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

struct PanicGuard {
    tx: mpsc::Sender<LoopMsg>,
    ticket: Ticket,
    armed: bool,
}

impl PanicGuard {
    fn new(tx: mpsc::Sender<LoopMsg>, ticket: Ticket) -> Self {
        Self {
            tx,
            ticket,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.tx.send(LoopMsg::WorkerPanicked(self.ticket));
        }
    }
}

struct RunJob {
    command: String,
    timeout: Duration,
    out_rel: String,
    out_file: File,
    read_file: File,
    old_context: Vec<Json>,
    transcript: TranscriptMirror,
    read_transcript: bool,
    auto_mode: bool,
    max_inline_bytes: usize,
}

pub(super) struct RunSpec<'a> {
    pub(super) ticket: Ticket,
    pub(super) call: Call,
    pub(super) out_rel: String,
    pub(super) layout: &'a SessionLayout,
    pub(super) transcript: &'a TranscriptMirror,
    pub(super) old_context: Vec<Json>,
    pub(super) read_transcript: bool,
    pub(super) config: &'a HostConfig,
}

pub(super) fn spawn_ask<M: Model + 'static>(
    ticket: Ticket,
    model: Arc<M>,
    state: &State,
    tx: mpsc::Sender<LoopMsg>,
) -> Result<WorkerHandle, HostError> {
    let session = state
        .session
        .clone()
        .ok_or_else(|| HostError::Illegal(Illegal("Ask effect without open session".to_owned())))?;
    let context = state.context.clone();
    let edited = state.edited;
    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    let join = thread::Builder::new()
        .name(format!("kalita-ask-{ticket}"))
        .spawn(move || {
            let mut guard = PanicGuard::new(tx.clone(), ticket);
            let live_tx = tx.clone();
            let live_cb = move |live: Live| {
                let _ = live_tx.send(LoopMsg::Live(ticket, live));
            };
            let request = Request {
                session: &session,
                context: &context,
                edited,
            };
            let result = model.ask(&request, &worker_cancel, &live_cb);
            guard.disarm();
            let _ = tx.send(LoopMsg::AskDone(ticket, result));
        })?;

    Ok(WorkerHandle {
        cancel,
        join: Some(join),
    })
}

/// Start one `Effect::Run` worker thread.
///
/// If output-file creation fails after `Record::Begin` has already been persisted,
/// sends a synthetic `LoopMsg::RunDone` error outcome instead of returning `Err`
/// so `Phase::Running` is cleanly closed with `Record::End`.
pub(super) fn spawn_run<E: Executor + 'static>(
    spec: RunSpec<'_>,
    executor: Arc<E>,
    tx: mpsc::Sender<LoopMsg>,
) -> Result<Option<WorkerHandle>, HostError> {
    let Ok(command) = spec.call.command else {
        return Err(HostError::Illegal(Illegal(
            "Run effect with unparsed command".to_owned(),
        )));
    };
    let ticket = spec.ticket;
    let (out_file, read_file) = match spec
        .layout
        .create_out_file(&spec.out_rel)
        .and_then(|f| f.try_clone().map(|r| (f, r)))
    {
        Ok(pair) => pair,
        Err(err) => {
            let msg = format!(
                "failed to create output file $KALITA_WORK/{}: {err}",
                spec.out_rel
            );
            let _ = tx.send(LoopMsg::RunDone(
                ticket,
                RunOutcome {
                    status: RunStatus::Error,
                    text: format!("[harness] {msg}"),
                    edit: None,
                    problem: Some(msg),
                },
            ));
            return Ok(None);
        }
    };

    let timeout = spec
        .call
        .timeout_s
        .filter(|&s| s > 0)
        .map_or(spec.config.default_timeout, |s| {
            Duration::from_secs(u64::from(s))
        });
    let job = RunJob {
        command,
        timeout,
        out_rel: spec.out_rel,
        out_file,
        read_file,
        old_context: spec.old_context,
        transcript: spec.transcript.clone(),
        read_transcript: spec.read_transcript,
        auto_mode: spec.config.auto_mode,
        max_inline_bytes: spec.config.max_inline_output_bytes,
    };

    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    let join = thread::Builder::new()
        .name(format!("kalita-run-{ticket}"))
        .spawn(move || {
            let mut guard = PanicGuard::new(tx.clone(), ticket);
            let outcome = execute_run_job(&*executor, job, &worker_cancel);
            guard.disarm();
            let _ = tx.send(LoopMsg::RunDone(ticket, outcome));
        })?;

    Ok(Some(WorkerHandle {
        cancel,
        join: Some(join),
    }))
}

fn execute_run_job<E: Executor>(executor: &E, mut job: RunJob, cancel: &Cancel) -> RunOutcome {
    let exit = match executor.run(&job.command, job.timeout, job.out_file, cancel) {
        Ok(exit) => exit,
        Err(err) => {
            let msg = format!("command execution failed: {err}");
            return RunOutcome {
                status: RunStatus::Error,
                text: format!("[harness] {msg}"),
                edit: None,
                problem: Some(msg),
            };
        }
    };

    let (preview, truncated) = match read_inline_preview(&mut job.read_file, job.max_inline_bytes) {
        Ok(res) => res,
        Err(err) => {
            let msg = format!("failed to read command output: {err}");
            return RunOutcome {
                status: RunStatus::Error,
                text: format!("[harness] {msg}"),
                edit: None,
                problem: Some(msg),
            };
        }
    };

    let denied = matches!(exit, Exit::Denied(_));
    let (status, mut text) = format_run_result(
        exit,
        &preview,
        truncated,
        job.max_inline_bytes,
        &job.out_rel,
    );

    let (context_edit, problem) = if denied || !job.read_transcript {
        (None, None)
    } else {
        match job.transcript.read(&job.old_context, job.auto_mode) {
            Ok(items) => (Some(items), None),
            Err(err) => {
                let msg = format!("transcript.json edit rejected: {err}");
                append_line(&mut text, &format!("[harness] {msg}"));
                (None, Some(msg))
            }
        }
    };

    RunOutcome {
        status,
        text,
        edit: context_edit,
        problem,
    }
}

fn read_inline_preview(file: &mut File, max_bytes: usize) -> io::Result<(String, bool)> {
    file.seek(SeekFrom::Start(0))?;
    let cap = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    file.take(cap).read_to_end(&mut buf)?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
        trim_incomplete_utf8_tail(&mut buf);
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

/// Back off up to 3 trailing bytes of a split multi-byte UTF-8 sequence so
/// truncation never introduces a synthetic replacement character (`\u{FFFD}`).
fn trim_incomplete_utf8_tail(buf: &mut Vec<u8>) {
    let len = buf.len();
    let max_back = len.min(3);
    for back in 1..=max_back {
        let idx = len - back;
        let byte = buf[idx];
        if (byte & 0b1100_0000) == 0b1000_0000 {
            continue;
        }
        let expected = if byte < 0x80 {
            1
        } else if (byte & 0b1110_0000) == 0b1100_0000 {
            2
        } else if (byte & 0b1111_0000) == 0b1110_0000 {
            3
        } else if (byte & 0b1111_1000) == 0b1111_0000 {
            4
        } else {
            return;
        };
        if back < expected {
            buf.truncate(idx);
        }
        return;
    }
}

fn format_run_result(
    exit: Exit,
    preview: &str,
    truncated: bool,
    max_inline_bytes: usize,
    out: &str,
) -> (RunStatus, String) {
    let mut text = preview.to_owned();
    if truncated {
        append_line(
            &mut text,
            &format!(
                "[output truncated to {max_inline_bytes} bytes; full output in $KALITA_WORK/{out}]"
            ),
        );
    }
    let (status, note) = match exit {
        Exit::Code(0) => (RunStatus::Ok, None),
        Exit::Code(code) => (RunStatus::Error, Some(format!("[exit code {code}]"))),
        Exit::Signal(sig) => (RunStatus::Error, Some(format!("[killed by signal {sig}]"))),
        Exit::Timeout => (RunStatus::Error, Some("[timed out]".to_owned())),
        Exit::Cancelled => (RunStatus::Interrupted, Some("[interrupted]".to_owned())),
        Exit::OutputLimit => (
            RunStatus::Error,
            Some(format!(
                "[output limit exceeded; partial output in $KALITA_WORK/{out}]"
            )),
        ),
        Exit::Denied(why) => (RunStatus::Denied, Some(format!("[denied: {why}]"))),
    };
    if let Some(note) = note {
        append_line(&mut text, &note);
    }
    (status, text)
}

fn append_line(buf: &mut String, line: &str) {
    if !buf.is_empty() && !buf.ends_with('\n') {
        buf.push('\n');
    }
    buf.push_str(line);
}
