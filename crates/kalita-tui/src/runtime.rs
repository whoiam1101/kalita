/*!
 * Synchronous 0-FPS terminal UI event loop for `kalita-tui`: wires the
 * parkable `tty_reader`, `signal-hook` signal listener, `UiEvent` forwarder,
 * 30–60 FPS coalescing (`FRAME_BUDGET = 20 ms`), `Ctrl+Z` (`SIGTSTP`/`SIGCONT`)
 * suspend/resume, and guaranteed thread + TTY teardown with zero `tokio`.
 */
mod csi;
mod input_parser;
#[cfg(test)]
mod parser_tests;
mod signals;
#[cfg(test)]
mod tests;
mod tty_reader;

pub use signals::TermSignal;

use crate::{
    events::{TuiOptions, UiAction, UiEvent},
    render::render,
    state::{UiEffects, UiState},
    terminal::{PanicHookGuard, TtySession, TuiEnv, write_osc52},
};
use kalita_core::{
    Millis,
    ports::{Event as CoreEvent, Live},
};
use ratatui::crossterm::event::{Event as CrosstermEvent, KeyEventKind, MouseEventKind};
use signals::{SignalListener, raise_sigtstp};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tty_reader::TtyReader;

/// Render coalescing budget (50 FPS) for streaming bursts and resize floods.
pub const FRAME_BUDGET: Duration = Duration::from_millis(20);

const MAX_DRAIN_BATCH: usize = 64;
const FORWARDER_JOIN_GRACE: Duration = Duration::from_millis(100);

/// Reason [`run_tui`] exited cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiExit {
    Quit,
    ChannelClosed,
    Terminated(i32),
}

pub(crate) enum LoopMsg {
    Input(CrosstermEvent),
    Ui(UiEvent),
    UiClosed,
    StdinClosed,
    Signal(TermSignal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepOutcome {
    Continue,
    Suspended,
    Exit(TuiExit),
}

struct LoopFlags {
    dirty: bool,
    critical_pending: bool,
    force_clear: bool,
    suspended: bool,
    ui_closed: bool,
}

struct LoopCtx<'a> {
    tty: &'a mut TtySession,
    state: &'a mut UiState,
    tty_reader: &'a TtyReader,
    loop_rx: &'a mpsc::Receiver<LoopMsg>,
    actions_tx: &'a mpsc::Sender<UiAction>,
    start: Instant,
    last_render: Instant,
    flags: LoopFlags,
}

/// Run the interactive Alternate Screen TUI until operator quit, channel close,
/// or `SIGTERM`/`SIGHUP`.
pub fn run_tui(
    mut options: TuiOptions,
    events_rx: mpsc::Receiver<UiEvent>,
    actions_tx: mpsc::Sender<UiAction>,
) -> io::Result<TuiExit> {
    let _panic_guard = PanicHookGuard::install();

    let env = TuiEnv::from_env();
    options.no_color |= env.no_color;
    options.subtle_tint &= env.truecolor;

    let mut tty = TtySession::enter(options.mouse_capture)?;
    let (init_w, init_h) = tty.size()?;

    let mut state = UiState::with_env(options, env.in_tmux, env.is_apple_terminal);
    let _ = state.handle_resize(init_w, init_h);

    let terminating = Arc::new(AtomicBool::new(false));
    let term_signal = Arc::new(AtomicI32::new(0));
    let (loop_tx, loop_rx) = mpsc::channel();
    let forwarder = spawn_event_forwarder(events_rx, loop_tx.clone())?;
    let mut signals = SignalListener::spawn(
        loop_tx.clone(),
        Arc::clone(&terminating),
        Arc::clone(&term_signal),
    )?;
    let mut tty_reader = TtyReader::spawn(loop_tx)?;

    let start = Instant::now();
    if !terminating.load(Ordering::Acquire) {
        tty.draw(false, |frame| render(frame, &mut state))?;
    }
    let (exit, ui_closed) = {
        let mut ctx = LoopCtx {
            tty: &mut tty,
            state: &mut state,
            tty_reader: &tty_reader,
            loop_rx: &loop_rx,
            actions_tx: &actions_tx,
            start,
            last_render: Instant::now(),
            flags: LoopFlags {
                dirty: false,
                critical_pending: false,
                force_clear: false,
                suspended: false,
                ui_closed: false,
            },
        };
        let exit = run_event_loop(&mut ctx, &terminating, &term_signal)?;
        (exit, ctx.flags.ui_closed)
    };

    // Tear down TTY and background input/signal threads immediately before any
    // bounded wait on the event forwarder so the terminal restores with zero lag.
    drop(actions_tx);
    drop(loop_rx);
    tty_reader.shutdown();
    signals.shutdown();
    drop(tty);
    join_forwarder_bounded(forwarder, ui_closed);

    Ok(exit)
}

fn check_terminating(terminating: &AtomicBool, term_signal: &AtomicI32) -> Option<TuiExit> {
    if terminating.load(Ordering::Acquire) {
        Some(TuiExit::Terminated(term_signal.load(Ordering::Relaxed)))
    } else {
        None
    }
}

fn run_event_loop(
    ctx: &mut LoopCtx<'_>,
    terminating: &AtomicBool,
    term_signal: &AtomicI32,
) -> io::Result<TuiExit> {
    loop {
        if let Some(exit) = check_terminating(terminating, term_signal) {
            return Ok(exit);
        }

        if ctx.flags.suspended {
            match ctx.loop_rx.recv() {
                Ok(msg) => {
                    if let Some(exit) = handle_suspended_msg(msg, ctx)? {
                        return Ok(exit);
                    }
                }
                Err(_) => return Ok(TuiExit::ChannelClosed),
            }
            continue;
        }

        if let Some(exit) = check_terminating(terminating, term_signal) {
            return Ok(exit);
        }

        let animating = ctx.state.needs_animation();
        let should_render = ctx.flags.force_clear
            || (ctx.flags.dirty
                && (ctx.flags.critical_pending || ctx.last_render.elapsed() >= FRAME_BUDGET))
            || (animating && ctx.last_render.elapsed() >= FRAME_BUDGET);

        if should_render {
            let now = elapsed_millis(ctx.start);
            let _ = ctx.state.tick(now);
            let force_clear = ctx.flags.force_clear;
            ctx.tty
                .draw(force_clear, |frame| render(frame, ctx.state))?;
            ctx.last_render = Instant::now();
            ctx.flags.dirty = false;
            ctx.flags.critical_pending = false;
            ctx.flags.force_clear = false;
            continue;
        }

        // True 0-FPS idle: block indefinitely when no dirty frame or animation is active.
        let first_msg = if !ctx.flags.dirty && !ctx.state.needs_animation() {
            match ctx.loop_rx.recv() {
                Ok(msg) => Some(msg),
                Err(_) => return Ok(TuiExit::ChannelClosed),
            }
        } else {
            let remaining = FRAME_BUDGET.saturating_sub(ctx.last_render.elapsed());
            if remaining.is_zero() {
                None
            } else {
                match ctx.loop_rx.recv_timeout(remaining) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return Ok(TuiExit::ChannelClosed),
                }
            }
        };

        if let Some(exit) = check_terminating(terminating, term_signal) {
            return Ok(exit);
        }

        let Some(msg) = first_msg else {
            let _ = ctx.state.tick(elapsed_millis(ctx.start));
            ctx.flags.dirty = true;
            continue;
        };

        match process_msg(msg, ctx) {
            StepOutcome::Continue => {}
            StepOutcome::Suspended => continue,
            StepOutcome::Exit(exit) => return Ok(exit),
        }

        // Coalesce immediately available events in the same wakeup without stalling.
        for _ in 0..MAX_DRAIN_BATCH {
            if let Some(exit) = check_terminating(terminating, term_signal) {
                return Ok(exit);
            }
            let Ok(next) = ctx.loop_rx.try_recv() else {
                break;
            };
            match process_msg(next, ctx) {
                StepOutcome::Continue => {}
                StepOutcome::Suspended => break,
                StepOutcome::Exit(exit) => return Ok(exit),
            }
        }
    }
}

fn handle_suspended_msg(msg: LoopMsg, ctx: &mut LoopCtx<'_>) -> io::Result<Option<TuiExit>> {
    match msg {
        LoopMsg::Signal(TermSignal::Terminate(sig)) => Ok(Some(TuiExit::Terminated(sig))),
        LoopMsg::UiClosed => {
            ctx.flags.ui_closed = true;
            Ok(Some(TuiExit::ChannelClosed))
        }
        LoopMsg::StdinClosed => Ok(Some(TuiExit::ChannelClosed)),
        LoopMsg::Signal(TermSignal::Cont) | LoopMsg::Ui(UiEvent::ResumedFromSuspend) => {
            let resume_res = ctx
                .tty
                .resume_from_suspend(ctx.state.options().mouse_capture);
            ctx.tty_reader.unpark();
            let (w, h) = resume_res?;
            let _ = ctx.state.handle_resize(w, h);
            let _ = ctx
                .state
                .handle_event(UiEvent::ResumedFromSuspend, elapsed_millis(ctx.start));
            ctx.flags.suspended = false;
            ctx.flags.force_clear = true;
            ctx.flags.dirty = true;
            ctx.flags.critical_pending = true;
            Ok(None)
        }
        LoopMsg::Ui(ev) => {
            let _ = ctx.state.handle_event(ev, elapsed_millis(ctx.start));
            ctx.flags.dirty = true;
            Ok(None)
        }
        LoopMsg::Input(_) | LoopMsg::Signal(TermSignal::Resize) => Ok(None),
    }
}

fn process_msg(msg: LoopMsg, ctx: &mut LoopCtx<'_>) -> StepOutcome {
    if is_noop_msg(&msg) {
        return StepOutcome::Continue;
    }

    let critical = is_critical_msg(&msg);
    let now = elapsed_millis(ctx.start);

    let effects = match msg {
        LoopMsg::Input(ev) => match ev {
            CrosstermEvent::Key(key) => ctx.state.handle_key(key, now),
            CrosstermEvent::Paste(raw) => ctx.state.handle_paste(&raw, now),
            CrosstermEvent::Mouse(mouse) => ctx.state.handle_mouse(mouse, now),
            CrosstermEvent::Resize(w, h) => ctx.state.handle_resize(w, h),
            CrosstermEvent::FocusGained | CrosstermEvent::FocusLost => UiEffects::default(),
        },
        LoopMsg::Ui(ev) => ctx.state.handle_event(ev, now),
        LoopMsg::UiClosed => {
            ctx.flags.ui_closed = true;
            return StepOutcome::Exit(TuiExit::ChannelClosed);
        }
        LoopMsg::StdinClosed => return StepOutcome::Exit(TuiExit::ChannelClosed),
        LoopMsg::Signal(TermSignal::Terminate(sig)) => {
            return StepOutcome::Exit(TuiExit::Terminated(sig));
        }
        LoopMsg::Signal(TermSignal::Resize) => {
            if let Ok((w, h)) = ctx.tty.size() {
                ctx.state.handle_resize(w, h)
            } else {
                UiEffects::default()
            }
        }
        LoopMsg::Signal(TermSignal::Cont) => {
            // Park `tty_reader` before Kitty probing in `resume_from_suspend` even when
            // `SIGCONT` arrived without a prior `Ctrl+Z`, and always unpark afterward.
            ctx.tty_reader.park();
            let resume_res = ctx
                .tty
                .resume_from_suspend(ctx.state.options().mouse_capture);
            ctx.tty_reader.unpark();
            if let Ok((w, h)) = resume_res {
                let _ = ctx.state.handle_resize(w, h);
            }
            ctx.state.handle_event(UiEvent::ResumedFromSuspend, now)
        }
    };

    ctx.flags.dirty = true;
    ctx.flags.critical_pending |= critical;
    apply_effects(effects, ctx)
}

fn apply_effects(effects: UiEffects, ctx: &mut LoopCtx<'_>) -> StepOutcome {
    if effects.force_clear {
        ctx.flags.force_clear = true;
        ctx.flags.critical_pending = true;
    }
    if let Some(enabled) = effects.mouse_capture_changed {
        let _ = ctx.tty.set_mouse_capture(enabled);
    }
    if let Some(seq) = effects.osc52 {
        let _ = write_osc52(&seq);
    }

    for action in effects.actions {
        if action == UiAction::Suspend {
            ctx.tty_reader.park();
            ctx.tty.suspend_teardown();
            let _ = ctx.actions_tx.send(UiAction::Suspend);
            raise_sigtstp();
            ctx.flags.suspended = true;
            return StepOutcome::Suspended;
        }
        let _ = ctx.actions_tx.send(action);
    }

    if effects.quit {
        StepOutcome::Exit(TuiExit::Quit)
    } else {
        StepOutcome::Continue
    }
}

pub(crate) const fn is_noop_msg(msg: &LoopMsg) -> bool {
    matches!(
        msg,
        LoopMsg::Input(
            CrosstermEvent::FocusGained
                | CrosstermEvent::FocusLost
                | CrosstermEvent::Key(ratatui::crossterm::event::KeyEvent {
                    kind: KeyEventKind::Release,
                    ..
                })
                | CrosstermEvent::Mouse(ratatui::crossterm::event::MouseEvent {
                    kind: MouseEventKind::Moved | MouseEventKind::Drag(_) | MouseEventKind::Up(_),
                    ..
                })
        )
    )
}

pub(crate) const fn is_critical_msg(msg: &LoopMsg) -> bool {
    if is_noop_msg(msg) {
        return false;
    }
    match msg {
        LoopMsg::Input(CrosstermEvent::Resize(..))
        | LoopMsg::Signal(TermSignal::Resize)
        | LoopMsg::Ui(
            UiEvent::CommandOutput { .. } | UiEvent::Core(CoreEvent::Live(_, Live::Text(_))),
        ) => false,
        LoopMsg::Input(_)
        | LoopMsg::Ui(_)
        | LoopMsg::UiClosed
        | LoopMsg::StdinClosed
        | LoopMsg::Signal(TermSignal::Cont | TermSignal::Terminate(_)) => true,
    }
}

fn spawn_event_forwarder(
    events_rx: mpsc::Receiver<UiEvent>,
    loop_tx: mpsc::Sender<LoopMsg>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("kalita-tui-events".to_owned())
        .spawn(move || {
            while let Ok(ev) = events_rx.recv() {
                if loop_tx.send(LoopMsg::Ui(ev)).is_err() {
                    return;
                }
            }
            let _ = loop_tx.send(LoopMsg::UiClosed);
        })
}

fn join_forwarder_bounded(handle: JoinHandle<()>, ui_closed: bool) {
    if ui_closed {
        let _ = handle.join();
        return;
    }
    let deadline = Instant::now() + FORWARDER_JOIN_GRACE;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

fn elapsed_millis(start: Instant) -> Millis {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}
