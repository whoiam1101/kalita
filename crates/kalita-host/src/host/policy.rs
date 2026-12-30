/*!
 * Context unloading and mirror-helper policies for [`Host`](super::Host):
 * `Stop::Overflow` fallback unloading, idle/cold-cache `plan()` unloading,
 * non-fatal `transcript.json` mirroring, and cache-TTL expiration checks.
 */
use super::workers::{RunSpec, spawn_ask, spawn_run};
use crate::{
    host::{Host, types::HostError},
    transcript::TranscriptMirror,
    unload::UnloadMode,
};
use kalita_core::{
    Effect, Input, Json, Phase, Plan, Record, Wire,
    ports::{Event, Executor, Model},
};
use std::{io, sync::Arc};

const OVERFLOW_RESUME_TEXT: &str = "[harness] unloaded older command outputs to fit context window";

pub(super) fn should_mirror_records(records: &[Record], from_ran: bool) -> bool {
    from_ran
        || records.iter().any(|r| {
            matches!(
                r,
                Record::Open(_)
                    | Record::Ask { .. }
                    | Record::Edit { .. }
                    | Record::Revert { .. }
                    | Record::Stop { .. }
            )
        })
}

pub(super) fn mirror_transcript_nonfatal(
    transcript: &TranscriptMirror,
    context: &[Json],
    on_event: &mut impl FnMut(Event),
) -> bool {
    if let Err(err) = transcript.write(context) {
        on_event(Event::Problem(format!(
            "failed to mirror transcript.json: {err}"
        )));
        false
    } else {
        true
    }
}

impl<W: Wire, M: Model + 'static, E: Executor + 'static> Host<W, M, E> {
    pub(super) fn try_mirror_raw(&mut self) -> io::Result<()> {
        let res = self.transcript.write(&self.core.state().context);
        self.mirror_synced = res.is_ok();
        res
    }

    pub(super) fn try_mirror(&mut self, on_event: &mut impl FnMut(Event)) -> bool {
        let synced =
            mirror_transcript_nonfatal(&self.transcript, &self.core.state().context, on_event);
        self.mirror_synced = synced;
        synced
    }

    pub(super) fn is_cache_cold(&self) -> bool {
        let now = (self.clock)();
        let ttl_ms = self.config.unload.cache_ttl_s.saturating_mul(1_000);
        self.last_ask_at
            .is_some_and(|t| now.saturating_sub(t) >= ttl_ms)
    }

    pub(super) fn try_overflow_recovery(
        &mut self,
        on_event: &mut impl FnMut(Event),
    ) -> Result<bool, HostError> {
        if self.overflow_retried {
            return Ok(true);
        }
        let Some(edited) = self
            .tracker
            .overflow_unload(&self.core.state().context, &self.core.wire)
        else {
            return Ok(true);
        };
        let _ = self.apply_step(Input::Edit(edited), false, None, on_event)?;
        self.overflow_retried = true;
        let note = self.core.wire.note(OVERFLOW_RESUME_TEXT);
        let resume = Input::User {
            text: OVERFLOW_RESUME_TEXT.to_owned(),
            item: note,
            human: false,
        };
        let (_, resumed_overflow) = self.apply_step(resume, false, None, on_event)?;
        Ok(resumed_overflow)
    }

    pub(super) fn run_idle_unload(
        &mut self,
        on_event: &mut impl FnMut(Event),
    ) -> Result<Option<Plan>, HostError> {
        if self.core.state().phase != Phase::Idle || self.config.unload.mode == UnloadMode::Off {
            return Ok(None);
        }
        let Some(price) = self.config.unload.price else {
            return Ok(None);
        };
        let cold = self.is_cache_cold();
        let Some(decision) =
            self.tracker
                .plan_unload(&self.core.state().context, &self.core.wire, &price, cold)
        else {
            return Ok(None);
        };

        let plan = decision.plan;
        let applied = match self.config.unload.mode {
            UnloadMode::Off => return Ok(None),
            UnloadMode::Count => false,
            UnloadMode::Apply => {
                let _ =
                    self.apply_step(Input::Edit(decision.edited_context), false, None, on_event)?;
                true
            }
        };
        on_event(Event::Unload { plan, applied });
        Ok(Some(plan))
    }

    pub(super) fn execute_effect(
        &mut self,
        effect: Effect,
        attempted_mirror: bool,
        on_event: &mut impl FnMut(Event),
    ) -> Result<(), HostError> {
        match effect {
            Effect::Ask(ticket) => {
                let worker = spawn_ask(
                    ticket,
                    Arc::clone(&self.model),
                    self.core.state(),
                    self.tx.clone(),
                )?;
                self.workers.insert(ticket, worker);
            }
            Effect::Run { ticket, call, out } => {
                if !self.mirror_synced && !attempted_mirror {
                    self.try_mirror(on_event);
                }
                let spec = RunSpec {
                    ticket,
                    call,
                    out_rel: out,
                    layout: &self.layout,
                    transcript: &self.transcript,
                    old_context: self.core.state().context.clone(),
                    read_transcript: self.mirror_synced,
                    config: &self.config,
                };
                if let Some(worker) = spawn_run(spec, Arc::clone(&self.executor), self.tx.clone())?
                {
                    self.workers.insert(ticket, worker);
                }
            }
            Effect::Cancel(ticket) => {
                if let Some(worker) = self.workers.get(&ticket) {
                    worker.cancel();
                }
            }
        }
        Ok(())
    }
}
