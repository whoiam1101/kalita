/*!
 * Session execution pipeline for `kalita`: headless detection, repository
 * trust gating, provider/host/executor/memory-broker wiring, single-shot and
 * interactive REPL loops, and deterministic exit-code reporting.
 */
mod setup;

use crate::{
    cli::{RunOptions, SessionArg},
    mem_cmd::enforce_trust,
    mem_session::SessionMemory,
    session_fs::{ensure_resume_session_exists, resolve_project_root},
    signal::SigintGuard,
    ui::{
        self, EXIT_CRASH, EXIT_ERROR, EXIT_INTERRUPTED, EXIT_OK, LineRead, RunObserver,
        TtyApprover, read_line_bounded,
    },
};
use kalita_core::{Session, Stop, VERSION};
use kalita_host::{ApprovalMode, BashRunner, Host, ManualGate, SessionLayout, TrustOutcome};
use kalita_provider::{DEFAULT_SYSTEM_PROMPT, Format, FormatWire, Transport, bash_tool_schema};
use rustix::fd::AsFd;
use setup::{
    EffectiveConfig, MAX_STDIN_PROMPT_BYTES, build_endpoint, build_format, establish_fresh_kalita,
    load_and_resolve_config, reserve_session_id, resolve_initial_prompt,
};
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::Path,
    sync::Arc,
};

type ActiveHost = Host<FormatWire, Transport, ManualGate<BashRunner>>;

struct OpenedRun {
    host: ActiveHost,
    format: Arc<dyn Format>,
    memory: Option<SessionMemory>,
}

/// Execute a `kalita` session run and return the deterministic process exit code.
#[must_use]
pub fn execute(mut opts: RunOptions) -> u8 {
    let stdin_is_tty = io::stdin().is_terminal();
    let stdout_is_tty = io::stdout().is_terminal();
    let stderr_is_tty = io::stderr().is_terminal();
    let term_is_dumb = env::var("TERM").ok().as_deref() == Some("dumb");
    let is_headless = opts.non_interactive || !stdin_is_tty || !stdout_is_tty || term_is_dumb;
    let can_prompt = !is_headless && stderr_is_tty;

    let project_root = match resolve_project_root(opts.cwd.as_deref()) {
        Ok(root) => root,
        Err(msg) => {
            ui::write_error(&msg);
            return EXIT_ERROR;
        }
    };

    let (trust_store, trust_outcome) = match enforce_trust(&project_root, can_prompt) {
        Ok(pair) => pair,
        Err(code) => return code,
    };

    let allow_project_cfg = trust_outcome != TrustOutcome::Fresh;
    let mut cfg = match load_and_resolve_config(&project_root, &opts, allow_project_cfg) {
        Ok(cfg) => cfg,
        Err(msg) => {
            ui::write_error(&msg);
            return EXIT_ERROR;
        }
    };

    // Read stdin before installing `SigintGuard` so default SIGINT interrupts slow pipes cleanly.
    let is_resume = matches!(opts.session, SessionArg::Resume(_));
    let initial_prompt = match resolve_initial_prompt(opts.prompt.take(), stdin_is_tty) {
        Ok(prompt) => prompt,
        Err(msg) => {
            ui::write_error(&msg);
            return EXIT_ERROR;
        }
    };

    if is_headless && initial_prompt.is_none() && !is_resume {
        ui::write_error("no prompt provided");
        return EXIT_ERROR;
    }

    if let SessionArg::Resume(ref id) = opts.session
        && let Err(msg) = ensure_resume_session_exists(&project_root, id)
    {
        ui::write_error(&msg);
        return EXIT_ERROR;
    }

    if trust_outcome == TrustOutcome::Fresh
        && let Err(code) =
            establish_fresh_kalita(&project_root, &trust_store, can_prompt, &opts, &mut cfg)
    {
        return code;
    }

    let session_id = match reserve_session_id(&project_root, opts.session) {
        Ok(id) => id,
        Err(msg) => {
            ui::write_error(&msg);
            return EXIT_ERROR;
        }
    };

    // Install `SigintGuard` only after stdin reading and trust prompts complete so
    // default OS SIGINT terminates those early stages cleanly.
    let sigint = match SigintGuard::install() {
        Ok(guard) => guard,
        Err(err) => {
            ui::write_error(&format!("failed to install SIGINT handler: {err}"));
            return EXIT_ERROR;
        }
    };

    let mut observer = RunObserver::default();
    let mut opened = match open_host(
        &project_root,
        &session_id,
        &cfg,
        can_prompt,
        opts.no_memory,
        &mut observer,
    ) {
        Ok(opened) => opened,
        Err(msg) => {
            ui::write_error(&msg);
            return EXIT_ERROR;
        }
    };

    // Doctrine #10: report crash recovery instead of continuing with a new turn automatically.
    if observer.crash_recovered() {
        let msg = if observer.saw_unknown_command() {
            "session recovered from crash; last command status is unknown"
        } else {
            "session recovered from crash"
        };
        ui::write_status(msg);
        return EXIT_CRASH;
    }

    if let Some(prompt) = initial_prompt {
        return run_single_prompt(&mut opened, &prompt, &mut observer, &sigint, stdout_is_tty);
    }
    if is_headless {
        ui::write_error("no prompt provided");
        return EXIT_ERROR;
    }
    run_interactive_loop(&mut opened, &mut observer, &sigint, stdout_is_tty)
}

fn open_host(
    project_root: &Path,
    session_id: &str,
    cfg: &EffectiveConfig,
    can_prompt: bool,
    no_memory: bool,
    observer: &mut RunObserver,
) -> Result<OpenedRun, String> {
    let layout = SessionLayout::prepare(project_root, session_id)
        .map_err(|err| format!("failed to prepare session layout: {err}"))?;

    let format = build_format(cfg.resolved.endpoint().format);
    let endpoint = build_endpoint(cfg.resolved.endpoint(), Arc::clone(&format));
    let transport = Transport::new(endpoint)
        .map(Arc::new)
        .map_err(|err| format!("failed to initialize provider transport: {err}"))?;

    let mut runner_cfg = cfg.resolved.to_runner_config();
    let mut memory = if no_memory {
        None
    } else {
        Some(SessionMemory::start(
            &layout,
            &cfg.resolved,
            &mut runner_cfg,
        )?)
    };

    let runner = BashRunner::new(layout.clone(), runner_cfg);
    let gate = if can_prompt {
        ManualGate::new(runner, cfg.mode, Arc::new(TtyApprover))
    } else {
        ManualGate::non_interactive(runner, cfg.mode)
    };

    let mut host_cfg = cfg.resolved.to_host_config();
    host_cfg.auto_mode = cfg.mode == ApprovalMode::Auto;

    let session = Session {
        version: VERSION,
        format: format.name().to_owned(),
        model: cfg.resolved.endpoint().model.clone(),
        root: project_root.to_string_lossy().into_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    };

    let host = Host::open(
        layout,
        session,
        FormatWire::new(Arc::clone(&format)),
        transport,
        Arc::new(gate),
        host_cfg,
        |event| observer.on_event(event),
    )
    .map_err(|err| err.to_string())?;

    if let Some(mem) = memory.as_mut() {
        mem.install_shim()?;
        mem.seed_surfaced_from_context(&host.state().context);
    }

    Ok(OpenedRun {
        host,
        format,
        memory,
    })
}

fn emit_done_answer(observer: &RunObserver, stdout_is_tty: bool) -> Result<(), u8> {
    if observer.last_stop() == Some(Stop::Done)
        && let Some(answer) = observer.last_reply_text()
        && let Err(err) = ui::write_answer(answer, stdout_is_tty)
    {
        ui::write_error(&format!("failed to write answer to stdout: {err}"));
        return Err(EXIT_ERROR);
    }
    Ok(())
}

fn submit_human_turn(
    host: &mut ActiveHost,
    format: &dyn Format,
    prompt: String,
    note: Option<String>,
    observer: &mut RunObserver,
) -> Result<(), kalita_host::HostError> {
    let item = format.user(&prompt);
    if let Some(note_text) = note {
        let note_item = format.note(&note_text);
        host.run_user_with_note(prompt, item, note_text, note_item, |event| {
            observer.on_event(event);
        })
    } else {
        host.run_user(prompt, item, true, |event| observer.on_event(event))
    }
}

fn run_single_prompt(
    opened: &mut OpenedRun,
    prompt: &str,
    observer: &mut RunObserver,
    sigint: &SigintGuard,
    stdout_is_tty: bool,
) -> u8 {
    observer.reset_turn();
    let prepared = opened.memory.as_mut().map(|m| m.prepare_turn(prompt));
    let note = prepared.as_ref().and_then(|p| p.note.clone());
    let run_res = {
        // Attach before checking `is_interrupted()` so the lock edge guarantees no missed SIGINT.
        let _attached = sigint.attach(&opened.host.controller());
        if sigint.is_interrupted() {
            return EXIT_INTERRUPTED;
        }
        submit_human_turn(
            &mut opened.host,
            &*opened.format,
            prompt.to_owned(),
            note,
            observer,
        )
    };
    if let Err(err) = run_res {
        ui::write_error(&err.to_string());
        return EXIT_ERROR;
    }
    if let (Some(mem), Some(prep)) = (opened.memory.as_mut(), prepared.as_ref()) {
        mem.commit_surfaced(prep);
        if let Some(stop) = observer.last_stop()
            && stop != Stop::Crash
        {
            mem.record_turn_episode(prompt, stop, prep);
        }
    }
    if let Err(code) = emit_done_answer(observer, stdout_is_tty) {
        return code;
    }
    observer.exit_code(sigint.is_interrupted())
}

fn run_interactive_loop(
    opened: &mut OpenedRun,
    observer: &mut RunObserver,
    sigint: &SigintGuard,
    stdout_is_tty: bool,
) -> u8 {
    let cancel_flag = sigint.flag();
    let stdin = io::stdin();

    loop {
        if sigint.is_interrupted() {
            return EXIT_INTERRUPTED;
        }

        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "> ");
        let _ = stderr.flush();
        drop(stderr);

        let line = match read_line_bounded(
            stdin.as_fd(),
            MAX_STDIN_PROMPT_BYTES,
            Some(cancel_flag.as_ref()),
        ) {
            LineRead::Line(line) => line,
            LineRead::Eof => return EXIT_OK,
            LineRead::Cancelled => return EXIT_INTERRUPTED,
            LineRead::TooLong => {
                ui::write_error(&format!(
                    "input line exceeds maximum size of {MAX_STDIN_PROMPT_BYTES} bytes"
                ));
                return EXIT_ERROR;
            }
            LineRead::InvalidUtf8 => {
                ui::write_error("input line is not valid UTF-8");
                return EXIT_ERROR;
            }
            LineRead::Io(err) => {
                ui::write_error(&format!("failed to read input: {err}"));
                return EXIT_ERROR;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, "/exit" | "/quit") {
            return EXIT_OK;
        }

        observer.reset_turn();
        let prompt = trimmed.to_owned();
        let prepared = opened.memory.as_mut().map(|m| m.prepare_turn(&prompt));
        let note = prepared.as_ref().and_then(|p| p.note.clone());
        let run_res = {
            let _attached = sigint.attach(&opened.host.controller());
            if sigint.is_interrupted() {
                Ok(false)
            } else {
                submit_human_turn(
                    &mut opened.host,
                    &*opened.format,
                    prompt.clone(),
                    note,
                    observer,
                )
                .map(|()| true)
            }
        };
        let ran = match run_res {
            Ok(ran) => ran,
            Err(err) => {
                ui::write_error(&err.to_string());
                return EXIT_ERROR;
            }
        };
        // Drain any idle `HostCommand::Interrupt` queued right before detach, then clear flag.
        if let Err(err) = opened.host.drive(|event| observer.on_event(event)) {
            ui::write_error(&err.to_string());
            return EXIT_ERROR;
        }
        sigint.clear_interrupted();
        if !ran {
            continue;
        }
        if let (Some(mem), Some(prep)) = (opened.memory.as_mut(), prepared.as_ref()) {
            mem.commit_surfaced(prep);
            if let Some(stop) = observer.last_stop()
                && stop != Stop::Crash
            {
                mem.record_turn_episode(&prompt, stop, prep);
            }
        }
        if let Err(code) = emit_done_answer(observer, stdout_is_tty) {
            return code;
        }
    }
}
