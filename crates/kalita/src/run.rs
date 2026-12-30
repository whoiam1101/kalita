/*!
 * Session execution pipeline for `kalita`: headless detection, repository
 * trust gating, user/project config resolution, provider/host/executor wiring,
 * bounded stdin prompt reading, single-shot and interactive REPL loops, and
 * deterministic exit-code reporting.
 */
use crate::{
    cli::{RunOptions, SessionArg},
    session_fs::{
        FreshKalitaOutcome, create_fresh_kalita_dir, ensure_resume_session_exists,
        remove_empty_kalita_dir, reserve_generated_session_dir, reserve_new_session_dir,
        resolve_project_root,
    },
    signal::SigintGuard,
    ui::{
        self, EXIT_CRASH, EXIT_ERROR, EXIT_INTERRUPTED, EXIT_OK, EXIT_REFUSED, LineRead,
        RunObserver, TtyApprover, read_line_bounded,
    },
};
use kalita_core::{Price, Session, Stop, VERSION};
use kalita_host::{
    ApprovalMode, BashRunner, ConfigError, EndpointConfig, FormatKind, Host, ManualGate,
    ResolvedConfig, SessionLayout, TrustError, TrustOutcome, TrustStore, load_project_config,
    load_user_config, resolve_config, user_config_path,
};
use kalita_provider::{
    AnthropicFormat, ChatFormat, DEFAULT_SYSTEM_PROMPT, Endpoint, Format, FormatWire,
    ResponsesFormat, Transport, bash_tool_schema,
};
use rustix::fd::AsFd;
use std::{
    env,
    io::{self, IsTerminal, Read, Write},
    path::Path,
    sync::Arc,
};

/// Maximum stdin prompt size read in headless or interactive REPL mode (16 MiB).
const MAX_STDIN_PROMPT_BYTES: usize = 16 * 1024 * 1024;

type ActiveHost = Host<FormatWire, Transport, ManualGate<BashRunner>>;

struct EffectiveConfig {
    resolved: ResolvedConfig,
    mode: ApprovalMode,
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
    let (mut host, format) =
        match open_host(&project_root, &session_id, &cfg, can_prompt, &mut observer) {
            Ok(pair) => pair,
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
        return run_single_prompt(
            &mut host,
            &*format,
            prompt,
            &mut observer,
            &sigint,
            stdout_is_tty,
        );
    }

    if is_headless {
        ui::write_error("no prompt provided");
        return EXIT_ERROR;
    }

    run_interactive_loop(&mut host, &*format, &mut observer, &sigint, stdout_is_tty)
}

fn establish_fresh_kalita(
    project_root: &Path,
    trust_store: &TrustStore,
    can_prompt: bool,
    opts: &RunOptions,
    cfg: &mut EffectiveConfig,
) -> Result<(), u8> {
    match create_fresh_kalita_dir(project_root) {
        Ok(FreshKalitaOutcome::Created) => {
            if let Err(err) = trust_store.record(project_root) {
                remove_empty_kalita_dir(project_root);
                ui::write_error(&format!("failed to record repository trust: {err}"));
                return Err(EXIT_ERROR);
            }
            Ok(())
        }
        Ok(FreshKalitaOutcome::AlreadyExists) => {
            // Concurrent `.kalita/` creation race: re-run trust gate and reload project config.
            let (_, rechecked) = enforce_trust(project_root, can_prompt)?;
            if rechecked == TrustOutcome::Fresh {
                ui::write_error("project '.kalita/' directory changed concurrently during startup");
                return Err(EXIT_ERROR);
            }
            *cfg = load_and_resolve_config(project_root, opts, true).map_err(|msg| {
                ui::write_error(&msg);
                EXIT_ERROR
            })?;
            Ok(())
        }
        Err(msg) => {
            ui::write_error(&msg);
            Err(EXIT_ERROR)
        }
    }
}

fn open_host(
    project_root: &Path,
    session_id: &str,
    cfg: &EffectiveConfig,
    can_prompt: bool,
    observer: &mut RunObserver,
) -> Result<(ActiveHost, Arc<dyn Format>), String> {
    let layout = SessionLayout::prepare(project_root, session_id)
        .map_err(|err| format!("failed to prepare session layout: {err}"))?;

    let format = build_format(cfg.resolved.endpoint().format);
    let endpoint = build_endpoint(cfg.resolved.endpoint(), Arc::clone(&format));
    let transport = Transport::new(endpoint)
        .map(Arc::new)
        .map_err(|err| format!("failed to initialize provider transport: {err}"))?;

    let runner = BashRunner::new(layout.clone(), cfg.resolved.to_runner_config());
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

    Ok((host, format))
}

fn enforce_trust(project_root: &Path, can_prompt: bool) -> Result<(TrustStore, TrustOutcome), u8> {
    let trust_store = match TrustStore::default_location() {
        Ok(store) => store,
        Err(err) => {
            ui::write_error(&err.to_string());
            return Err(EXIT_ERROR);
        }
    };
    match trust_store.enforce(project_root, can_prompt, ui::prompt_trust) {
        Ok(outcome) => Ok((trust_store, outcome)),
        Err(err @ (TrustError::UntrustedNonInteractive(_) | TrustError::Rejected(_))) => {
            ui::write_error(&err.to_string());
            Err(EXIT_REFUSED)
        }
        Err(err) => {
            ui::write_error(&err.to_string());
            Err(EXIT_ERROR)
        }
    }
}

fn load_and_resolve_config(
    project_root: &Path,
    opts: &RunOptions,
    allow_project_config: bool,
) -> Result<EffectiveConfig, String> {
    let user_path = user_config_path().map_err(|err| err.to_string())?;
    let user_cfg = load_user_config(&user_path).map_err(|err| err.to_string())?;
    let project_cfg = if allow_project_config {
        match load_project_config(project_root) {
            Ok(cfg) => cfg,
            Err(ConfigError::NotFound { .. }) => None,
            Err(err) => return Err(err.to_string()),
        }
    } else {
        None
    };

    let resolved = resolve_config(&user_cfg, project_cfg.as_ref(), opts.endpoint.as_deref())
        .map_err(|err| err.to_string())?;
    let project_mode = project_cfg.as_ref().and_then(|p| p.mode);
    let mode = match opts.mode {
        Some(ApprovalMode::Manual) => ApprovalMode::Manual,
        Some(ApprovalMode::Auto) if project_mode != Some(ApprovalMode::Manual) => {
            ApprovalMode::Auto
        }
        Some(ApprovalMode::Auto) | None => resolved.mode(),
    };
    Ok(EffectiveConfig { resolved, mode })
}

fn resolve_initial_prompt(
    positional: Option<String>,
    stdin_is_tty: bool,
) -> Result<Option<String>, String> {
    if let Some(prompt) = positional {
        if prompt.trim().is_empty() {
            return Err("prompt must not be empty".to_owned());
        }
        return Ok(Some(prompt));
    }
    if !stdin_is_tty {
        return read_bounded_stdin();
    }
    Ok(None)
}

fn read_bounded_stdin() -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let limit = (MAX_STDIN_PROMPT_BYTES as u64).saturating_add(1);
    io::stdin()
        .lock()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read prompt from stdin: {err}"))?;
    if buf.len() > MAX_STDIN_PROMPT_BYTES {
        return Err(format!(
            "stdin prompt exceeds maximum size of {MAX_STDIN_PROMPT_BYTES} bytes"
        ));
    }
    let text =
        String::from_utf8(buf).map_err(|err| format!("stdin prompt is not valid UTF-8: {err}"))?;
    Ok((!text.trim().is_empty()).then_some(text))
}

fn reserve_session_id(project_root: &Path, arg: SessionArg) -> Result<String, String> {
    match arg {
        SessionArg::Resume(id) => Ok(id),
        SessionArg::New(id) => {
            reserve_new_session_dir(project_root, &id)?;
            Ok(id)
        }
        SessionArg::Auto => reserve_generated_session_dir(project_root),
    }
}

fn build_format(kind: FormatKind) -> Arc<dyn Format> {
    match kind {
        FormatKind::Anthropic => Arc::new(AnthropicFormat),
        FormatKind::Responses => Arc::new(ResponsesFormat),
        FormatKind::Chat => Arc::new(ChatFormat),
    }
}

fn build_endpoint(ep: &EndpointConfig, format: Arc<dyn Format>) -> Endpoint {
    Endpoint {
        format,
        base_url: ep.base_url.clone(),
        model: ep.model.clone(),
        key_env: ep.key_env.clone(),
        window: ep.window,
        headers: ep.headers.clone().into_iter().collect(),
        extra: serde_json::Value::Object(ep.extra.clone().into_iter().collect()),
        price: ep.price.map(Price::from),
        cache_ttl_s: ep.cache_ttl_s,
    }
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

fn run_single_prompt(
    host: &mut ActiveHost,
    format: &dyn Format,
    prompt: String,
    observer: &mut RunObserver,
    sigint: &SigintGuard,
    stdout_is_tty: bool,
) -> u8 {
    observer.reset_turn();
    let item = format.user(&prompt);
    let run_res = {
        // Attach before checking `is_interrupted()` so the lock edge guarantees no missed SIGINT.
        let _attached = sigint.attach(&host.controller());
        if sigint.is_interrupted() {
            return EXIT_INTERRUPTED;
        }
        host.run_user(prompt, item, true, |event| observer.on_event(event))
    };
    if let Err(err) = run_res {
        ui::write_error(&err.to_string());
        return EXIT_ERROR;
    }
    if let Err(code) = emit_done_answer(observer, stdout_is_tty) {
        return code;
    }
    observer.exit_code(sigint.is_interrupted())
}

fn run_interactive_loop(
    host: &mut ActiveHost,
    format: &dyn Format,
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
        let item = format.user(&prompt);
        let run_res = {
            let _attached = sigint.attach(&host.controller());
            if sigint.is_interrupted() {
                Ok(false)
            } else {
                host.run_user(prompt, item, true, |event| observer.on_event(event))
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
        if let Err(err) = host.drive(|event| observer.on_event(event)) {
            ui::write_error(&err.to_string());
            return EXIT_ERROR;
        }
        sigint.clear_interrupted();
        if !ran {
            continue;
        }
        if let Err(code) = emit_done_answer(observer, stdout_is_tty) {
            return code;
        }
    }
}
