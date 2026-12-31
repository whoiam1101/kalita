/*!
 * Core state machine driver: maps one `Input` into journal records to persist
 * and host `Effect`s to execute, plus crash recovery and context diffing.
 */
mod state;
pub use state::{Illegal, Phase, State};

use crate::record::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    Rejected(String),
    Overflow,
    Fatal(String),
}

/// What the outside world tells the core.
#[derive(Clone, Debug)]
pub enum Input {
    Open(Session),
    /// `human: false` is the harness speaking; it does not renew the limits.
    User {
        text: String,
        item: Json,
        human: bool,
    },
    /// Atomic human turn paired with an untrusted `human: false` harness note
    /// (such as project memory retrieval) recorded before `Record::Ask`.
    UserWithNote {
        text: String,
        item: Json,
        note_text: String,
        note_item: Json,
    },
    Reply(Ticket, Reply),
    Fault(Ticket, Fault),
    /// `edit` is the content of transcript.json if the command changed it.
    Ran {
        ticket: Ticket,
        status: RunStatus,
        text: String,
        edit: Option<Vec<Json>>,
    },
    /// Context replaced from outside: unloading, summary, rewind. Only when idle.
    Edit(Vec<Json>),
    Interrupt,
}

/// What the core asks for. The host acts only after the records are on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Ask(Ticket),
    Run {
        ticket: Ticket,
        call: Call,
        out: String,
    },
    Cancel(Ticket),
}

/// Pure formatting of native messages; one implementation per API family.
pub trait Wire {
    fn result(&self, call: &Call, status: RunStatus, text: &str) -> Json;
    /// A message from the harness, not from the person.
    fn note(&self, text: &str) -> Json;
}

/// Limits of one run: everything since the last human message.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub turns: u32,
    pub cost: f64,
    pub window: u64,
}

fn size(items: &[Json]) -> usize {
    items.iter().map(|i| i.to_string().len()).sum()
}

/// The smallest replacement that turns `old` into `new`; keeps the journal small.
/// None: nothing changed in meaning, for example the model only reformatted the file.
fn splice(old: &[Json], new: &[Json]) -> Option<Record> {
    if old == new {
        return None;
    }
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Some(Record::Edit {
        head,
        tail,
        items: new[head..new.len() - tail].to_vec(),
    })
}

/// out/0042_cargo-test.txt: the number keeps it unique, the label readable. ASCII survives any copying.
#[must_use]
pub fn out_name(ticket: Ticket, call: &Call) -> String {
    let slug = |s: &str| {
        let words: Vec<&str> = s
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        words
            .join("-")
            .to_lowercase()
            .chars()
            .take(40)
            .collect::<String>()
            .trim_end_matches('-')
            .to_string()
    };
    let name = [call.label.as_deref(), call.command.as_deref().ok()]
        .into_iter()
        .flatten()
        .map(slug)
        .find(|s| !s.is_empty());
    format!(
        "out/{ticket:04}_{}.txt",
        name.as_deref().unwrap_or("command")
    )
}

pub struct Core<W: Wire> {
    state: State,
    pub wire: W,
    pub limits: Limits,
}

/// `records` are persisted as one batch: all or nothing. `ignored`: the input did not apply.
#[derive(Default, Debug)]
pub struct Step {
    pub records: Vec<Record>,
    pub effects: Vec<Effect>,
    pub ignored: bool,
}

impl<W: Wire> Core<W> {
    #[must_use]
    pub fn new(wire: W, limits: Limits) -> Self {
        Self {
            state: State::default(),
            wire,
            limits,
        }
    }

    #[must_use]
    pub fn state(&self) -> &State {
        &self.state
    }

    fn put(&mut self, s: &mut Step, r: Record) {
        assert_eq!(self.state.apply(&r), Ok(()));
        s.records.push(r);
    }

    fn stop(&mut self, s: &mut Step, why: Stop, detail: &str) {
        while let Some(call) = self.state.calls.front() {
            let item = self.wire.result(call, RunStatus::NotRun, "[not run]");
            self.put(
                s,
                Record::End {
                    status: RunStatus::NotRun,
                    item,
                },
            );
        }
        self.put(
            s,
            Record::Stop {
                why,
                detail: detail.into(),
            },
        );
    }

    fn revert(&mut self, s: &mut Step, why: &str) {
        let note = self
            .wire
            .note(&format!("[harness] your context edit was undone: {why}"));
        self.put(s, Record::Revert { note });
    }

    /// One input in; records to persist and effects to perform out.
    pub fn handle(&mut self, now: Millis, input: Input) -> Step {
        let mut s = Step::default();
        match (input, self.state.phase.clone()) {
            (Input::Open(session), Phase::Idle) if self.state.can_open(&session) => {
                self.put(&mut s, Record::Open(session));
            }
            _ if self.state.session.is_none() => s.ignored = true,
            (Input::User { text, item, human }, _) => self.put(
                &mut s,
                Record::User {
                    text,
                    item,
                    human,
                    at: now,
                },
            ),
            (
                Input::UserWithNote {
                    text,
                    item,
                    note_text,
                    note_item,
                },
                _,
            ) => {
                self.put(
                    &mut s,
                    Record::User {
                        text,
                        item,
                        human: true,
                        at: now,
                    },
                );
                self.put(
                    &mut s,
                    Record::User {
                        text: note_text,
                        item: note_item,
                        human: false,
                        at: now,
                    },
                );
            }
            (Input::Edit(items), Phase::Idle) => match splice(&self.state.context, &items) {
                Some(r) => self.put(&mut s, r),
                None => s.ignored = true,
            },
            (Input::Interrupt, Phase::Asking(t)) => {
                s.effects.push(Effect::Cancel(t));
                self.stop(&mut s, Stop::Interrupted, "");
            }
            (Input::Interrupt, Phase::Running(t, _)) => {
                s.effects.push(Effect::Cancel(t));
                if !self.state.cancelled {
                    self.put(&mut s, Record::Cancel);
                }
            }
            (Input::Reply(t, reply), Phase::Asking(live)) if t == live => {
                self.put(&mut s, Record::Reply(reply));
            }
            (Input::Fault(t, f), Phase::Asking(live)) if t == live => {
                let good = self.state.last_good.as_ref().map(|g| size(g));
                match f {
                    Fault::Rejected(why) if good.is_some() => self.revert(&mut s, &why),
                    Fault::Overflow if good.is_some_and(|g| g < size(&self.state.context)) => {
                        self.revert(&mut s, "it did not fit the window");
                    }
                    Fault::Overflow => self.stop(&mut s, Stop::Overflow, ""),
                    Fault::Rejected(why) | Fault::Fatal(why) => {
                        self.stop(&mut s, Stop::Fault, &why);
                    }
                }
            }
            (
                Input::Ran {
                    ticket,
                    status,
                    text,
                    edit,
                },
                Phase::Running(live, _),
            ) if ticket == live => {
                let item = self.wire.result(&self.state.calls[0], status, &text);
                self.put(&mut s, Record::End { status, item });
                if let Some(r) = edit.and_then(|items| splice(&self.state.context, &items)) {
                    self.put(&mut s, r);
                }
            }
            // Stale ticket or input out of place.
            _ => s.ignored = true,
        }
        self.advance(now, &mut s);
        s
    }

    /// From Ready, start exactly one operation or stop.
    fn advance(&mut self, now: Millis, s: &mut Step) {
        while self.state.phase == Phase::Ready {
            let (st, ticket) = (&self.state, self.state.next);
            if st.cancelled {
                self.stop(s, Stop::Interrupted, "");
                continue;
            }
            if let Some(call) = st.calls.front().cloned() {
                if let Err(why) = &call.command {
                    let item =
                        self.wire
                            .result(&call, RunStatus::NotRun, &format!("[not run] {why}"));
                    self.put(
                        s,
                        Record::End {
                            status: RunStatus::NotRun,
                            item,
                        },
                    );
                    continue;
                }
                let out = out_name(ticket, &call);
                self.put(
                    s,
                    Record::Begin {
                        ticket,
                        out: out.clone(),
                    },
                );
                s.effects.push(Effect::Run { ticket, call, out });
                return;
            }
            // A turn that ran commands goes on; one without calls ends unless the person has written.
            match st.finish.clone() {
                Some(Finish::ContextFull) => {
                    self.stop(s, Stop::Overflow, "");
                    continue;
                }
                Some(Finish::Refused(why)) if !st.acted => {
                    self.stop(s, Stop::Refused, &why);
                    continue;
                }
                Some(Finish::Truncated) if !st.acted => {
                    self.stop(s, Stop::Truncated, "");
                    continue;
                }
                Some(_) if !st.acted && st.inbox.is_empty() => {
                    self.stop(s, Stop::Done, "");
                    continue;
                }
                _ => {}
            }
            if st.turns >= self.limits.turns
                || self.limits.cost.is_nan()
                || st.run_cost >= self.limits.cost
            {
                self.stop(s, Stop::Limit, "");
                continue;
            }
            let meter = st
                .finish
                .is_some()
                .then(|| self.wire.note(&self.meter(now)));
            self.put(s, Record::Ask { ticket, meter });
            s.effects.push(Effect::Ask(ticket));
        }
    }

    /// Facts only. An unknown price is "unknown", never zero.
    fn meter(&self, now: Millis) -> String {
        let (st, t) = (&self.state, &self.state.total);
        let money = |c: Option<f64>| c.map_or("cost unknown".into(), |c| format!("${c:.2}"));
        let hit = (100 * st.last.cached / st.last.input.max(1)).min(100);
        format!(
            "[harness] turn {} | context {}/{} tokens | last request {}, {hit}% cached | total in {} (cached {}) out {} | {} | {} min elapsed",
            st.turns,
            t.context,
            self.limits.window,
            money(st.last.cost),
            t.input,
            t.cached,
            t.output,
            money(t.cost),
            now.saturating_sub(st.started) / 60_000
        )
    }

    /// After a crash: nothing is re-run; an unfinished command gets the honest answer "unknown".
    pub fn recover(records: &[Record], wire: W, limits: Limits) -> Result<(Self, Step), Illegal> {
        let mut state = State::default();
        for r in records {
            state.apply(r)?;
        }
        if state.session.is_none() {
            return Err(Illegal("empty journal".into()));
        }
        let (mut core, mut s) = (
            Core {
                state,
                wire,
                limits,
            },
            Step::default(),
        );
        if let Phase::Running(_, out) = core.state.phase.clone() {
            let text = format!(
                "[unknown: the harness died during this command; partial output may be in {out}]"
            );
            let item = core
                .wire
                .result(&core.state.calls[0], RunStatus::Unknown, &text);
            core.put(
                &mut s,
                Record::End {
                    status: RunStatus::Unknown,
                    item,
                },
            );
        }
        if core.state.phase != Phase::Idle {
            core.stop(&mut s, Stop::Crash, "");
        }
        Ok((core, s))
    }
}

#[cfg(test)]
mod tests;
