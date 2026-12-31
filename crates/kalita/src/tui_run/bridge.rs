/*!
 * Generic TUI-to-Host orchestrator bridge: replays sessions via
 * `Host::open_with_replay`, routes `UiAction`s concurrently without blocking
 * during turns (supporting mid-turn `State.inbox` queueing, `Interrupt`,
 * `manual` approval resolution, and clean shutdown), streams `work/out/` via
 * `OutputTailer`, and refreshes git branch metadata after turns.
 */
#[cfg(test)]
#[path = "bridge_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "bridge_tests_extra.rs"]
mod tests_extra;

use super::{approver::TuiApprover, forwarder::EventForwarder};
use crate::mem_session::SessionMemory;
use kalita_core::{
    Record, Session, Stop,
    ports::{Event, Executor, Model},
};
use kalita_host::{Host, HostConfig, HostController, SessionLayout, git_current_branch};
use kalita_provider::{Format, FormatWire};
use kalita_tui::{SessionMetaDto, UiAction, UiEvent};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

/// Static configuration passed into [`SessionBridge::start`].
pub struct BridgeConfig {
    pub project_root: PathBuf,
    pub meta: SessionMetaDto,
    pub key_envs: Vec<String>,
    pub initial_prompt: Option<String>,
}

/// Dependencies needed to open and drive a session in TUI mode.
pub struct BridgeParams<M: Model + 'static, E: Executor + 'static> {
    pub layout: SessionLayout,
    pub session: Session,
    pub format: Arc<dyn Format>,
    pub model: Arc<M>,
    pub executor: Arc<E>,
    pub host_cfg: HostConfig,
    pub memory: Option<SessionMemory>,
    pub approver: Arc<TuiApprover>,
    pub active_ticket: Arc<AtomicU64>,
    pub config: BridgeConfig,
    pub ui_tx: mpsc::Sender<UiEvent>,
    pub actions_tx: mpsc::Sender<UiAction>,
    pub actions_rx: mpsc::Receiver<UiAction>,
}

#[derive(Debug, Default)]
struct TurnState {
    busy: bool,
    controller_dirty: bool,
}

enum HostTask {
    RunTurn(String),
    Shutdown,
}

/// Owns the running host worker and action router threads for an interactive TUI session.
pub struct SessionBridge {
    controller: HostController,
    approver: Arc<TuiApprover>,
    actions_tx: mpsc::Sender<UiAction>,
    task_tx: mpsc::Sender<HostTask>,
    shutdown_flag: Arc<AtomicBool>,
    router_thread: Option<JoinHandle<()>>,
    host_thread: Option<JoinHandle<()>>,
}

impl SessionBridge {
    /// Open the session via `Host::open_with_replay`, emit `SessionLoaded` and
    /// open-time `Problem` events, submit any non-crash initial prompt, and spawn
    /// the concurrent host worker and action router threads.
    pub fn start<M: Model + 'static, E: Executor + 'static>(
        mut params: BridgeParams<M, E>,
    ) -> Result<Self, String> {
        let mut open_events: Vec<Event> = Vec::new();
        let (host, pre_replay) = Host::open_with_replay(
            params.layout.clone(),
            params.session,
            FormatWire::new(Arc::clone(&params.format)),
            params.model,
            params.executor,
            params.host_cfg,
            |ev| open_events.push(ev),
        )
        .map_err(|err| err.to_string())?;

        if let Some(mem) = params.memory.as_mut() {
            mem.install_shim()?;
            mem.seed_surfaced_from_context(&host.state().context);
        }

        let (full_replay, post_open_events, crash_recovered) =
            collect_open_replay(pre_replay, open_events);
        let ui_alive = emit_session_loaded(
            &params.ui_tx,
            &params.config.meta,
            full_replay,
            post_open_events,
        );

        let controller = host.controller();
        let turn_state = Arc::new(Mutex::new(TurnState::default()));
        let shutdown_flag = Arc::new(AtomicBool::new(!ui_alive));
        let (task_tx, task_rx) = mpsc::channel();

        if ui_alive
            && !crash_recovered
            && let Some(prompt) = params.config.initial_prompt.take()
        {
            let mut st = turn_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.busy = true;
            drop(st);
            let _ = task_tx.send(HostTask::RunTurn(prompt));
        } else if !ui_alive {
            params.approver.shutdown();
            let _ = params.actions_tx.send(UiAction::Quit);
            let _ = task_tx.send(HostTask::Shutdown);
        }

        let host_ctx = HostWorkerCtx {
            host,
            format: Arc::clone(&params.format),
            memory: params.memory,
            layout: params.layout,
            active_ticket: params.active_ticket,
            ui_tx: params.ui_tx,
            turn_state: Arc::clone(&turn_state),
            task_rx,
            project_root: params.config.project_root,
            meta: params.config.meta,
            key_envs: params.config.key_envs,
            shutdown_flag: Arc::clone(&shutdown_flag),
        };
        let host_guard = HostWorkerGuard {
            shutdown_flag: Arc::clone(&shutdown_flag),
            approver: Arc::clone(&params.approver),
            actions_tx: params.actions_tx.clone(),
        };
        let host_thread = thread::Builder::new()
            .name("kalita-tui-host".to_owned())
            .spawn(move || run_host_worker(host_ctx, host_guard))
            .map_err(|err| format!("failed to spawn host worker thread: {err}"))?;

        let router_ctx = RouterCtx {
            actions_rx: params.actions_rx,
            controller: controller.clone(),
            format: params.format,
            approver: Arc::clone(&params.approver),
            turn_state,
            task_tx: task_tx.clone(),
            shutdown_flag: Arc::clone(&shutdown_flag),
        };
        let router_thread = thread::Builder::new()
            .name("kalita-tui-router".to_owned())
            .spawn(move || run_action_router(&router_ctx))
            .map_err(|err| format!("failed to spawn action router thread: {err}"))?;

        Ok(Self {
            controller,
            approver: params.approver,
            actions_tx: params.actions_tx,
            task_tx,
            shutdown_flag,
            router_thread: Some(router_thread),
            host_thread: Some(host_thread),
        })
    }

    /// Wait until the UI action channel closes or sends `Quit`, then ensure the
    /// host worker thread has also shut down cleanly. Returns `Err` if either
    /// background worker thread panicked.
    pub fn wait(&mut self) -> Result<(), String> {
        let mut panicked = false;
        if let Some(handle) = self.router_thread.take()
            && handle.join().is_err()
        {
            panicked = true;
        }
        let shutdown_res = self.shutdown();
        if panicked {
            return Err("TUI action router thread panicked".to_owned());
        }
        shutdown_res
    }

    /// Signal cancellation/shutdown and join the router and host worker threads.
    /// Returns `Err` if either background worker thread panicked.
    pub fn shutdown(&mut self) -> Result<(), String> {
        self.shutdown_flag.store(true, Ordering::Release);
        self.approver.shutdown();
        let _ = self.controller.interrupt();
        let _ = self.actions_tx.send(UiAction::Quit);
        let _ = self.task_tx.send(HostTask::Shutdown);

        let mut err = None;
        if let Some(handle) = self.router_thread.take()
            && handle.join().is_err()
        {
            err = Some("TUI action router thread panicked".to_owned());
        }
        if let Some(handle) = self.host_thread.take()
            && handle.join().is_err()
            && err.is_none()
        {
            err = Some("TUI host worker thread panicked".to_owned());
        }
        match err {
            Some(msg) => Err(msg),
            None => Ok(()),
        }
    }
}

impl Drop for SessionBridge {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct RouterCtx {
    actions_rx: mpsc::Receiver<UiAction>,
    controller: HostController,
    format: Arc<dyn Format>,
    approver: Arc<TuiApprover>,
    turn_state: Arc<Mutex<TurnState>>,
    task_tx: mpsc::Sender<HostTask>,
    shutdown_flag: Arc<AtomicBool>,
}

fn run_action_router(ctx: &RouterCtx) {
    while let Ok(action) = ctx.actions_rx.recv() {
        match action {
            UiAction::SubmitText { text } => {
                let mut st = ctx
                    .turn_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.busy {
                    let item = ctx.format.user(&text);
                    if ctx.controller.user(text, item, true) {
                        st.controller_dirty = true;
                    }
                } else {
                    st.busy = true;
                    if ctx.task_tx.send(HostTask::RunTurn(text)).is_err() {
                        st.busy = false;
                        break;
                    }
                }
            }
            UiAction::Interrupt => {
                let mut st = ctx
                    .turn_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.busy && ctx.controller.interrupt() {
                    st.controller_dirty = true;
                }
            }
            UiAction::Approve {
                approval_id,
                decision,
            } => {
                ctx.approver.resolve(approval_id, decision);
            }
            UiAction::Suspend | UiAction::TrustDecision(_) => {}
            UiAction::Quit => break,
        }
    }

    ctx.shutdown_flag.store(true, Ordering::Release);
    ctx.approver.shutdown();
    let _ = ctx.controller.interrupt();
    let _ = ctx.task_tx.send(HostTask::Shutdown);
}

struct HostWorkerCtx<M: Model + 'static, E: Executor + 'static> {
    host: Host<FormatWire, M, E>,
    format: Arc<dyn Format>,
    memory: Option<SessionMemory>,
    layout: SessionLayout,
    active_ticket: Arc<AtomicU64>,
    ui_tx: mpsc::Sender<UiEvent>,
    turn_state: Arc<Mutex<TurnState>>,
    task_rx: mpsc::Receiver<HostTask>,
    project_root: PathBuf,
    meta: SessionMetaDto,
    key_envs: Vec<String>,
    shutdown_flag: Arc<AtomicBool>,
}

struct HostWorkerGuard {
    shutdown_flag: Arc<AtomicBool>,
    approver: Arc<TuiApprover>,
    actions_tx: mpsc::Sender<UiAction>,
}

impl Drop for HostWorkerGuard {
    fn drop(&mut self) {
        self.shutdown_flag.store(true, Ordering::Release);
        self.approver.shutdown();
        let _ = self.actions_tx.send(UiAction::Quit);
    }
}

fn run_host_worker<M: Model + 'static, E: Executor + 'static>(
    ctx: HostWorkerCtx<M, E>,
    guard: HostWorkerGuard,
) {
    // Declare `_exit_guard` before `ctx` so `ctx` (including `ctx.ui_tx` and
    // `ctx.host`) drops first on exit/unwind, then `_exit_guard` drops
    // `TuiApprover`'s `ui_tx` and wakes `router_thread` with `UiAction::Quit`.
    let _exit_guard = guard;
    let mut ctx = ctx;
    while let Ok(task) = ctx.task_rx.recv() {
        match task {
            HostTask::Shutdown => break,
            HostTask::RunTurn(prompt) => {
                if ctx.shutdown_flag.load(Ordering::Acquire) {
                    clear_busy(&ctx.turn_state);
                    break;
                }
                execute_turn(&mut ctx, &prompt);
                if ctx.shutdown_flag.load(Ordering::Acquire) {
                    break;
                }
            }
        }
    }
}

fn execute_turn<M: Model + 'static, E: Executor + 'static>(
    ctx: &mut HostWorkerCtx<M, E>,
    prompt: &str,
) {
    let prepared = ctx.memory.as_mut().map(|m| m.prepare_turn(prompt));
    let note = prepared.as_ref().and_then(|p| p.note.clone());
    let mut forwarder = EventForwarder::new(
        ctx.layout.clone(),
        Arc::clone(&ctx.active_ticket),
        ctx.ui_tx.clone(),
    );

    let item = ctx.format.user(prompt);
    let run_res = if let Some(note_text) = note {
        let note_item = ctx.format.note(&note_text);
        ctx.host
            .run_user_with_note(prompt.to_owned(), item, note_text, note_item, |ev| {
                forwarder.on_event(ev);
            })
    } else {
        ctx.host
            .run_user(prompt.to_owned(), item, true, |ev| forwarder.on_event(ev))
    };

    forwarder.finish_active_if_any();
    if let Err(err) = run_res {
        let _ = ctx
            .ui_tx
            .send(UiEvent::Core(Event::Problem(err.to_string())));
        clear_busy(&ctx.turn_state);
        return;
    }

    if let (Some(mem), Some(prep)) = (ctx.memory.as_mut(), prepared.as_ref()) {
        mem.commit_surfaced(prep);
        if let Some(stop) = forwarder.last_stop
            && stop != Stop::Crash
        {
            mem.record_turn_episode(prompt, stop, prep);
        }
    }

    // Drain any mid-turn `Input::User` or late `Interrupt` queued right as `run_user`
    // returned to `Idle`, preventing stale commands from leaking into the next turn.
    loop {
        if ctx.shutdown_flag.load(Ordering::Acquire) {
            clear_busy(&ctx.turn_state);
            return;
        }
        let mut st = ctx
            .turn_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.controller_dirty {
            st.controller_dirty = false;
            drop(st);
            let drive_res = ctx.host.drive(|ev| forwarder.on_event(ev));
            forwarder.finish_active_if_any();
            if let Err(err) = drive_res {
                let _ = ctx
                    .ui_tx
                    .send(UiEvent::Core(Event::Problem(err.to_string())));
                clear_busy(&ctx.turn_state);
                return;
            }
        } else {
            st.busy = false;
            break;
        }
    }

    let branch = git_current_branch(&ctx.project_root, &ctx.key_envs)
        .ok()
        .flatten();
    if ctx.meta.branch != branch {
        ctx.meta.branch = branch;
        let _ = ctx.ui_tx.send(UiEvent::Meta(ctx.meta.clone()));
    }
}

fn clear_busy(turn_state: &Mutex<TurnState>) {
    let mut st = turn_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    st.busy = false;
    st.controller_dirty = false;
}

fn collect_open_replay(
    mut full_replay: Vec<Record>,
    open_events: Vec<Event>,
) -> (Vec<Record>, Vec<Event>, bool) {
    let mut post_open_events = Vec::new();
    let mut crash_recovered = false;
    for ev in open_events {
        match ev {
            Event::Saved(records) => {
                if records.iter().any(|r| {
                    matches!(
                        r,
                        Record::Stop {
                            why: Stop::Crash,
                            ..
                        }
                    )
                }) {
                    crash_recovered = true;
                }
                full_replay.extend(records);
            }
            other => post_open_events.push(other),
        }
    }
    (full_replay, post_open_events, crash_recovered)
}

fn emit_session_loaded(
    ui_tx: &mpsc::Sender<UiEvent>,
    meta: &SessionMetaDto,
    replay: Vec<Record>,
    post_open_events: Vec<Event>,
) -> bool {
    if ui_tx
        .send(UiEvent::SessionLoaded {
            meta: meta.clone(),
            replay,
        })
        .is_err()
    {
        return false;
    }
    for ev in post_open_events {
        if ui_tx.send(UiEvent::Core(ev)).is_err() {
            return false;
        }
    }
    true
}
