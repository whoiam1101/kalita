/*!
 * Session host execution loop: wires `kalita_core::Core`, `Journal`,
 * `TranscriptMirror`, `UnloadTracker`, `Model`, and `Executor` with strict
 * write-before-act persistence, fail-closed poisoning on fatal errors, crash
 * recovery, moved-root/model detection, `Stop::Overflow` fallback unloading,
 * idle/cold-cache `plan()` unloading, cache-miss alerts, and mid-turn
 * cancellation.
 */
mod open;
mod policy;
mod types;
mod workers;

pub use types::{
    DEFAULT_CACHE_MISS_THRESHOLD, DEFAULT_MAX_INLINE_OUTPUT_BYTES, HostConfig, HostController,
    HostError,
};

use crate::{
    journal::Journal, layout::SessionLayout, transcript::TranscriptMirror, unload::UnloadTracker,
};
use kalita_core::{
    Core, Finish, Input, Json, Millis, Phase, Plan, Record, Session, State, Stop, Ticket, Wire,
    ports::{Event, Executor, Model},
};
use open::open_session;
use policy::should_mirror_records;
use std::{
    collections::HashMap,
    sync::{Arc, mpsc},
};
use types::{Clock, system_millis};
use workers::{HostCommand, LoopMsg, WorkerHandle};

#[derive(Default)]
struct DriveState {
    turn_ran: bool,
    last_stop_overflow: bool,
    cold_unloaded: bool,
}

/// Orchestrates one Kalita session: durable WAL writes, context mirroring,
/// model and shell workers, overflow fallback, and idle context unloading.
pub struct Host<W: Wire, M: Model + 'static, E: Executor + 'static> {
    layout: SessionLayout,
    journal: Journal,
    transcript: TranscriptMirror,
    core: Core<W>,
    tracker: UnloadTracker,
    model: Arc<M>,
    executor: Arc<E>,
    config: HostConfig,
    clock: Clock,
    tx: mpsc::Sender<LoopMsg>,
    rx: mpsc::Receiver<LoopMsg>,
    workers: HashMap<Ticket, WorkerHandle>,
    last_ask_at: Option<Millis>,
    mirror_synced: bool,
    overflow_retried: bool,
    poisoned: bool,
}

impl<W: Wire, M: Model + 'static, E: Executor + 'static> Host<W, M, E> {
    /// Open a new or existing session under `layout`.
    ///
    /// Acquires `session.lock`, replays and validates `journal.jsonl`, recovers
    /// any interrupted crash state, validates session identity on reopen,
    /// records a moved project root or model change via `Record::Open`, and
    /// mirrors `work/transcript.json`.
    pub fn open(
        layout: SessionLayout,
        session: Session,
        wire: W,
        model: Arc<M>,
        executor: Arc<E>,
        config: HostConfig,
        mut on_event: impl FnMut(Event),
    ) -> Result<Self, HostError> {
        let clock: Clock = Arc::new(system_millis);
        let opened = open_session(&layout, session, wire, &config, &mut on_event)?;
        let (tx, rx) = mpsc::channel();
        Ok(Self {
            layout,
            journal: opened.journal,
            transcript: opened.transcript,
            core: opened.core,
            tracker: opened.tracker,
            model,
            executor,
            config,
            clock,
            tx,
            rx,
            workers: HashMap::new(),
            last_ask_at: opened.last_ask_at,
            mirror_synced: opened.mirror_synced,
            overflow_retried: false,
            poisoned: false,
        })
    }

    /// Replace the wall-clock source (for deterministic testing of meters and cache TTL).
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> Millis + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    /// Obtain a cloneable handle for injecting mid-turn commands or interrupts.
    #[must_use]
    pub fn controller(&self) -> HostController {
        HostController {
            tx: self.tx.clone(),
        }
    }

    #[must_use]
    pub fn state(&self) -> &State {
        self.core.state()
    }

    /// Submit a user (or harness) message and drive the loop until the session returns to `Idle`.
    pub fn run_user(
        &mut self,
        text: String,
        item: Json,
        human: bool,
        mut on_event: impl FnMut(Event),
    ) -> Result<(), HostError> {
        self.ensure_not_poisoned()?;
        let mut drive = DriveState {
            turn_ran: true,
            ..DriveState::default()
        };
        self.submit_user(text, item, human, &mut drive, &mut on_event)?;
        self.drive_inner(drive, &mut on_event)
    }

    /// Submit a human message paired atomically with an untrusted `human: false`
    /// harness note (such as project memory auto-context) before `Record::Ask`,
    /// preserving `VERSION = 1`, `same_start`, and `edited = false`.
    pub fn run_user_with_note(
        &mut self,
        text: String,
        item: Json,
        note_text: String,
        note_item: Json,
        mut on_event: impl FnMut(Event),
    ) -> Result<(), HostError> {
        self.ensure_not_poisoned()?;
        let mut drive = DriveState {
            turn_ran: true,
            ..DriveState::default()
        };
        self.submit_turn_input(
            Input::UserWithNote {
                text,
                item,
                note_text,
                note_item,
            },
            true,
            &mut drive,
            &mut on_event,
        )?;
        self.drive_inner(drive, &mut on_event)
    }

    /// Apply a direct context edit while idle. Returns `true` if a `Record::Edit` was saved.
    pub fn edit(
        &mut self,
        items: Vec<Json>,
        mut on_event: impl FnMut(Event),
    ) -> Result<bool, HostError> {
        self.ensure_not_poisoned()?;
        let mut last_stop_overflow = false;
        let ignored = self.apply_input(
            Input::Edit(items),
            false,
            None,
            &mut last_stop_overflow,
            &mut on_event,
        )?;
        Ok(!ignored)
    }

    /// Drive any active effects or queued [`HostController`] commands until the session is idle.
    pub fn drive(&mut self, mut on_event: impl FnMut(Event)) -> Result<(), HostError> {
        self.ensure_not_poisoned()?;
        let drive = DriveState {
            turn_ran: self.core.state().phase != Phase::Idle,
            ..DriveState::default()
        };
        self.drive_inner(drive, &mut on_event)
    }

    /// Evaluate idle `plan()` unloading immediately if the session is currently `Idle`.
    pub fn maybe_unload_idle(
        &mut self,
        mut on_event: impl FnMut(Event),
    ) -> Result<Option<Plan>, HostError> {
        self.ensure_not_poisoned()?;
        self.run_idle_unload(&mut on_event)
    }

    fn ensure_not_poisoned(&self) -> Result<(), HostError> {
        if self.poisoned {
            return Err(HostError::Poisoned);
        }
        Ok(())
    }

    fn poison(&mut self) {
        self.poisoned = true;
        self.cancel_and_join_all();
    }

    fn drive_inner(
        &mut self,
        mut drive: DriveState,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), HostError> {
        loop {
            if self.core.state().phase == Phase::Idle {
                match self.rx.try_recv() {
                    Ok(msg) => {
                        self.handle_msg(msg, &mut drive, on_event)?;
                        continue;
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        if self.workers.is_empty() {
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
            }

            let Ok(msg) = self.rx.recv() else {
                break;
            };
            self.handle_msg(msg, &mut drive, on_event)?;
        }

        if drive.turn_ran
            && !drive.last_stop_overflow
            && !drive.cold_unloaded
            && self.core.state().phase == Phase::Idle
        {
            let _ = self.run_idle_unload(on_event)?;
        }
        Ok(())
    }

    fn handle_msg(
        &mut self,
        msg: LoopMsg,
        drive: &mut DriveState,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), HostError> {
        match msg {
            LoopMsg::Command(cmd) => {
                self.handle_command(cmd, drive, on_event)?;
            }
            LoopMsg::Live(ticket, live) => {
                if self.core.state().phase == Phase::Asking(ticket) {
                    on_event(Event::Live(ticket, live));
                }
            }
            LoopMsg::AskDone(ticket, result) => {
                self.handle_ask_done(ticket, result, drive, on_event)?;
            }
            LoopMsg::RunDone(ticket, outcome) => {
                self.finish_worker(ticket)?;
                if matches!(self.core.state().phase, Phase::Running(live, _) if live == ticket) {
                    let input = Input::Ran {
                        ticket,
                        status: outcome.status,
                        text: outcome.text,
                        edit: outcome.edit,
                    };
                    self.apply_input(
                        input,
                        true,
                        outcome.problem,
                        &mut drive.last_stop_overflow,
                        on_event,
                    )?;
                }
            }
            LoopMsg::WorkerPanicked(ticket) => {
                if let Some(worker) = self.workers.remove(&ticket) {
                    let _ = worker.join();
                }
                self.poison();
                return Err(HostError::WorkerPanicked);
            }
        }
        Ok(())
    }

    fn handle_ask_done(
        &mut self,
        ticket: Ticket,
        result: Result<kalita_core::Reply, kalita_core::Fault>,
        drive: &mut DriveState,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), HostError> {
        self.finish_worker(ticket)?;
        if self.core.state().phase != Phase::Asking(ticket) {
            return Ok(());
        }
        let input = match result {
            Ok(reply) => {
                self.last_ask_at = Some((self.clock)());
                drive.cold_unloaded = false;
                if reply.finish != Finish::ContextFull {
                    self.overflow_retried = false;
                }
                Input::Reply(ticket, reply)
            }
            Err(fault) => Input::Fault(ticket, fault),
        };
        let _ = self.apply_input(input, false, None, &mut drive.last_stop_overflow, on_event)?;
        Ok(())
    }

    fn submit_user(
        &mut self,
        text: String,
        item: Json,
        human: bool,
        drive: &mut DriveState,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), HostError> {
        self.submit_turn_input(Input::User { text, item, human }, human, drive, on_event)
    }

    fn submit_turn_input(
        &mut self,
        input: Input,
        human: bool,
        drive: &mut DriveState,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), HostError> {
        if self.core.state().phase == Phase::Idle && self.is_cache_cold() {
            drive.cold_unloaded = self.run_idle_unload(on_event)?.is_some();
        }
        if human {
            self.overflow_retried = false;
        }
        let _ = self.apply_input(input, false, None, &mut drive.last_stop_overflow, on_event)?;
        Ok(())
    }

    fn handle_command(
        &mut self,
        cmd: HostCommand,
        drive: &mut DriveState,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), HostError> {
        match cmd {
            HostCommand::User { text, item, human } => {
                drive.turn_ran = true;
                self.submit_user(text, item, human, drive, on_event)?;
            }
            HostCommand::Interrupt => {
                let _ = self.apply_input(
                    Input::Interrupt,
                    false,
                    None,
                    &mut drive.last_stop_overflow,
                    on_event,
                )?;
            }
        }
        Ok(())
    }

    fn apply_input(
        &mut self,
        input: Input,
        from_ran: bool,
        post_save_problem: Option<String>,
        last_stop_overflow: &mut bool,
        on_event: &mut impl FnMut(Event),
    ) -> Result<bool, HostError> {
        let (ignored, hit_overflow) =
            self.apply_step(input, from_ran, post_save_problem, on_event)?;

        if hit_overflow && self.core.state().phase == Phase::Idle {
            *last_stop_overflow = self.try_overflow_recovery(on_event)?;
        } else if self.core.state().phase == Phase::Idle {
            *last_stop_overflow = false;
        }
        Ok(ignored)
    }

    /// Doctrine #9: persist `step.records` to `journal.jsonl` BEFORE updating
    /// mirrors, emitting `Event::Saved`, or executing any `Effect`.
    pub(super) fn apply_step(
        &mut self,
        input: Input,
        from_ran: bool,
        post_save_problem: Option<String>,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(bool, bool), HostError> {
        let now = (self.clock)();
        let step = self.core.handle(now, input);

        let mut hit_overflow = false;
        let mut attempted_mirror = false;
        if !step.records.is_empty() {
            if let Err(err) = self.journal.append(&step.records) {
                self.poison();
                return Err(err.into());
            }
            self.tracker.apply_all(&step.records);

            let has_reply = step.records.iter().any(|r| matches!(r, Record::Reply(_)));
            hit_overflow = step.records.iter().any(|r| {
                matches!(
                    r,
                    Record::Stop {
                        why: Stop::Overflow,
                        ..
                    }
                )
            });
            attempted_mirror = should_mirror_records(&step.records, from_ran);
            let mirror_err = if attempted_mirror {
                self.try_mirror_raw().err()
            } else {
                None
            };

            on_event(Event::Saved(step.records));

            if let Some(err) = mirror_err {
                on_event(Event::Problem(format!(
                    "failed to mirror transcript.json: {err}"
                )));
            }
            if let Some(problem) = post_save_problem {
                on_event(Event::Problem(problem));
            }

            let missed = self.core.state().missed;
            if has_reply && missed > 0 && missed >= self.config.cache_miss_threshold {
                on_event(Event::Problem(format!(
                    "unexpected cache miss: {missed} tokens were not read from cache"
                )));
            }
        } else if let Some(problem) = post_save_problem {
            on_event(Event::Problem(problem));
        }

        for effect in step.effects {
            if let Err(err) = self.execute_effect(effect, attempted_mirror, on_event) {
                self.poison();
                return Err(err);
            }
        }
        Ok((step.ignored, hit_overflow))
    }

    fn finish_worker(&mut self, ticket: Ticket) -> Result<(), HostError> {
        if let Some(worker) = self.workers.remove(&ticket)
            && let Err(err) = worker.join()
        {
            self.poison();
            return Err(err);
        }
        Ok(())
    }

    fn cancel_and_join_all(&mut self) {
        for worker in self.workers.values() {
            worker.cancel();
        }
        for (_, worker) in self.workers.drain() {
            let _ = worker.join();
        }
    }
}

impl<W: Wire, M: Model + 'static, E: Executor + 'static> Drop for Host<W, M, E> {
    fn drop(&mut self) {
        self.cancel_and_join_all();
    }
}
