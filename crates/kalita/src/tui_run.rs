/*!
 * Interactive Alternate Screen TUI orchestrator for `kalita`: builds
 * `TuiOptions` strictly from user config and environment, enforces unfamiliar
 * `.kalita/` trust via `TrustPrompt` before loading project state or git
 * branch, bootstraps `Host` / `SessionMemory` / `TuiApprover` / `OutputTailer`,
 * runs `kalita_tui::run_tui`, and returns deterministic exit codes.
 */
pub mod approver;
pub mod bridge;
mod forwarder;
pub mod tailer;
#[cfg(test)]
mod tests;
mod trust;

use crate::{
    cli::{RunOptions, SessionArg},
    mem_session::SessionMemory,
    run::setup::{
        EffectiveConfig, build_endpoint, build_format, load_and_resolve_config, reserve_session_id,
    },
    session_fs::ensure_resume_session_exists,
    ui::{self, EXIT_ERROR, EXIT_OK, EXIT_REFUSED},
};
use approver::TuiApprover;
use bridge::{BridgeConfig, BridgeParams, SessionBridge};
use kalita_core::{Session, VERSION};
use kalita_host::{
    ApprovalMode, Approver, BashRunner, ManualGate, SessionLayout, TrustOutcome, TrustStatus,
    TrustStore, TuiConfig, git_current_branch, load_user_config, user_config_path,
};
use kalita_provider::{DEFAULT_SYSTEM_PROMPT, Transport, bash_tool_schema};
use kalita_tui::{SessionMetaDto, TuiEnv, TuiExit, TuiOptions, UiAction, UiEvent, run_tui};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicU64, mpsc},
    thread,
};
use trust::{TrustFlowAbort, establish_fresh_kalita_tui, resolve_trust_in_tui};

struct OrchOutcome {
    exit_code: Option<u8>,
    error: Option<String>,
}

/// Run `kalita` in interactive Alternate Screen TUI mode and return the exit code.
#[must_use]
pub fn execute_tui(mut opts: RunOptions, project_root: PathBuf) -> u8 {
    let initial_prompt = match opts.prompt.take() {
        Some(p) if p.trim().is_empty() => {
            ui::write_error("prompt must not be empty");
            return EXIT_ERROR;
        }
        other => other,
    };

    let trust_store = match TrustStore::default_location() {
        Ok(store) => store,
        Err(err) => {
            ui::write_error(&err.to_string());
            return EXIT_ERROR;
        }
    };

    // Check repository trust BEFORE loading project config, sessions, memory, or git branch.
    let initial_trust = match trust_store.check(&project_root) {
        Ok(status) => status,
        Err(err) => {
            ui::write_error(&err.to_string());
            return EXIT_ERROR;
        }
    };

    let tui_options = load_startup_tui_options();
    let (ui_tx, ui_rx) = mpsc::channel();
    let (actions_tx, actions_rx) = mpsc::channel();
    let actions_tx_shutdown = actions_tx.clone();
    let outcome = Arc::new(Mutex::new(OrchOutcome {
        exit_code: None,
        error: None,
    }));

    let start = OrchStart {
        opts,
        project_root,
        initial_prompt,
        trust_store,
        initial_trust,
        ui_tx,
        actions_tx: actions_tx.clone(),
        actions_rx,
    };
    let outcome_bg = Arc::clone(&outcome);
    let orch = thread::Builder::new()
        .name("kalita-tui-orch".to_owned())
        .spawn(move || run_orchestrator(start, &outcome_bg));

    let orch_handle = match orch {
        Ok(handle) => handle,
        Err(err) => {
            ui::write_error(&format!("failed to start TUI orchestrator: {err}"));
            return EXIT_ERROR;
        }
    };

    let tui_result = run_tui(tui_options, ui_rx, actions_tx);
    let _ = actions_tx_shutdown.send(UiAction::Quit);
    drop(actions_tx_shutdown);
    let orch_panicked = orch_handle.join().is_err();

    let final_outcome = outcome
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (code, err_msg) = resolve_final_exit_code(
        &tui_result,
        final_outcome.exit_code,
        final_outcome.error.as_deref(),
        orch_panicked,
    );
    drop(final_outcome);
    if let Some(msg) = err_msg {
        ui::write_error(&msg);
    }
    code
}

/// Resolve deterministic process exit code and optional `stderr` error message
/// from the TUI loop result and orchestrator outcome.
///
/// Terminal I/O errors, background panics, and `SIGTERM`/`SIGHUP` take
/// precedence over a shutdown-induced `EXIT_REFUSED` observed while waiting on
/// `TrustPrompt`, while explicit operator `Abort`/`Quit` on `TrustPrompt`
/// preserves `EXIT_REFUSED`.
pub(crate) fn resolve_final_exit_code(
    tui_result: &io::Result<TuiExit>,
    orch_exit: Option<u8>,
    orch_error: Option<&str>,
    orch_panicked: bool,
) -> (u8, Option<String>) {
    if let Err(err) = tui_result {
        return (EXIT_ERROR, Some(format!("terminal UI error: {err}")));
    }
    if let Some(msg) = orch_error {
        return (orch_exit.unwrap_or(EXIT_ERROR), Some(msg.to_owned()));
    }
    if let Ok(TuiExit::Terminated(sig)) = tui_result {
        let code = 128u8.saturating_add(u8::try_from(*sig).unwrap_or(0));
        return (code, None);
    }
    if orch_panicked {
        return (
            EXIT_ERROR,
            Some("TUI orchestrator thread panicked".to_owned()),
        );
    }
    if let Some(code) = orch_exit {
        return (code, None);
    }
    (EXIT_OK, None)
}

fn load_startup_tui_options() -> TuiOptions {
    let tui_cfg = user_config_path()
        .ok()
        .and_then(|path| load_user_config(&path).ok())
        .map_or_else(TuiConfig::default, |cfg| cfg.tui);
    build_tui_options(tui_cfg, TuiEnv::from_env())
}

#[must_use]
pub fn build_tui_options(cfg: TuiConfig, env: TuiEnv) -> TuiOptions {
    TuiOptions {
        mouse_capture: cfg.mouse_capture,
        osc52: cfg.osc52,
        subtle_tint: cfg.subtle_tint && env.truecolor,
        max_prose_width: cfg.max_prose_width,
        no_color: env.no_color,
    }
}

struct OrchStart {
    opts: RunOptions,
    project_root: PathBuf,
    initial_prompt: Option<String>,
    trust_store: TrustStore,
    initial_trust: TrustStatus,
    ui_tx: mpsc::Sender<UiEvent>,
    actions_tx: mpsc::Sender<UiAction>,
    actions_rx: mpsc::Receiver<UiAction>,
}

fn run_orchestrator(start: OrchStart, outcome: &Mutex<OrchOutcome>) {
    let OrchStart {
        opts,
        project_root,
        initial_prompt,
        trust_store,
        initial_trust,
        ui_tx,
        actions_tx,
        actions_rx,
    } = start;

    let trust_outcome = match resolve_trust_in_tui(initial_trust, &trust_store, &ui_tx, &actions_rx)
    {
        Ok(out) => out,
        Err(TrustFlowAbort::Refused) => {
            record_exit(outcome, EXIT_REFUSED, None);
            return;
        }
        Err(TrustFlowAbort::Error(msg)) => {
            record_exit(outcome, EXIT_ERROR, Some(msg));
            return;
        }
    };

    let allow_project_cfg = trust_outcome != TrustOutcome::Fresh;
    let mut cfg = match load_and_resolve_config(&project_root, &opts, allow_project_cfg) {
        Ok(cfg) => cfg,
        Err(msg) => {
            record_exit(outcome, EXIT_ERROR, Some(msg));
            return;
        }
    };

    if let SessionArg::Resume(ref id) = opts.session
        && let Err(msg) = ensure_resume_session_exists(&project_root, id)
    {
        record_exit(outcome, EXIT_ERROR, Some(msg));
        return;
    }

    if trust_outcome == TrustOutcome::Fresh {
        match establish_fresh_kalita_tui(
            &project_root,
            &trust_store,
            &opts,
            &mut cfg,
            &ui_tx,
            &actions_rx,
        ) {
            Ok(()) => {}
            Err(TrustFlowAbort::Refused) => {
                record_exit(outcome, EXIT_REFUSED, None);
                return;
            }
            Err(TrustFlowAbort::Error(msg)) => {
                record_exit(outcome, EXIT_ERROR, Some(msg));
                return;
            }
        }
    }

    let session_id = match reserve_session_id(&project_root, opts.session) {
        Ok(id) => id,
        Err(msg) => {
            record_exit(outcome, EXIT_ERROR, Some(msg));
            return;
        }
    };

    let branch = git_current_branch(&project_root, cfg.resolved.key_envs())
        .ok()
        .flatten();

    let mut bridge = match open_tui_bridge(OpenBridgeArgs {
        project_root: &project_root,
        session_id: &session_id,
        cfg: &cfg,
        no_memory: opts.no_memory,
        branch,
        initial_prompt,
        ui_tx,
        actions_tx,
        actions_rx,
    }) {
        Ok(bridge) => bridge,
        Err(msg) => {
            record_exit(outcome, EXIT_ERROR, Some(msg));
            return;
        }
    };

    if let Err(msg) = bridge.wait() {
        record_exit(outcome, EXIT_ERROR, Some(msg));
    }
}

struct OpenBridgeArgs<'a> {
    project_root: &'a Path,
    session_id: &'a str,
    cfg: &'a EffectiveConfig,
    no_memory: bool,
    branch: Option<String>,
    initial_prompt: Option<String>,
    ui_tx: mpsc::Sender<UiEvent>,
    actions_tx: mpsc::Sender<UiAction>,
    actions_rx: mpsc::Receiver<UiAction>,
}

fn open_tui_bridge(args: OpenBridgeArgs<'_>) -> Result<SessionBridge, String> {
    let OpenBridgeArgs {
        project_root,
        session_id,
        cfg,
        no_memory,
        branch,
        initial_prompt,
        ui_tx,
        actions_tx,
        actions_rx,
    } = args;

    let layout = SessionLayout::prepare(project_root, session_id)
        .map_err(|err| format!("failed to prepare session layout: {err}"))?;

    let format = build_format(cfg.resolved.endpoint().format);
    let endpoint = build_endpoint(cfg.resolved.endpoint(), Arc::clone(&format));
    let transport = Transport::new(endpoint)
        .map(Arc::new)
        .map_err(|err| format!("failed to initialize provider transport: {err}"))?;

    let mut runner_cfg = cfg.resolved.to_runner_config();
    let memory = if no_memory {
        None
    } else {
        Some(SessionMemory::start(
            &layout,
            &cfg.resolved,
            &mut runner_cfg,
        )?)
    };

    let active_ticket = Arc::new(AtomicU64::new(0));
    let approver = Arc::new(TuiApprover::new(ui_tx.clone(), Arc::clone(&active_ticket)));
    let runner = BashRunner::new(layout.clone(), runner_cfg);
    let gate = Arc::new(ManualGate::new(
        runner,
        cfg.mode,
        Arc::clone(&approver) as Arc<dyn Approver>,
    ));

    let mut host_cfg = cfg.resolved.to_host_config();
    host_cfg.auto_mode = cfg.mode == ApprovalMode::Auto;

    let limits = cfg.resolved.limits();
    let meta = SessionMetaDto {
        model: cfg.resolved.endpoint().model.clone(),
        manual_mode: cfg.mode == ApprovalMode::Manual,
        branch,
        turns_limit: limits.turns,
        cost_limit: limits.cost,
        window_limit: limits.window,
        timeout_s: cfg.resolved.default_timeout().as_secs(),
    };

    let session = Session {
        version: VERSION,
        format: format.name().to_owned(),
        model: cfg.resolved.endpoint().model.clone(),
        root: project_root.to_string_lossy().into_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    };

    SessionBridge::start(BridgeParams {
        layout,
        session,
        format,
        model: transport,
        executor: gate,
        host_cfg,
        memory,
        approver,
        active_ticket,
        config: BridgeConfig {
            project_root: project_root.to_path_buf(),
            meta,
            key_envs: cfg.resolved.key_envs().to_vec(),
            initial_prompt,
        },
        ui_tx,
        actions_tx,
        actions_rx,
    })
}

fn record_exit(outcome: &Mutex<OrchOutcome>, code: u8, error: Option<String>) {
    let mut guard = outcome
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.exit_code = Some(code);
    guard.error = error;
}
