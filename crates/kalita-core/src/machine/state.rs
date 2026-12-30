/*!
 * Session state and journal fold (`State::apply`), enforcing the legal
 * transitions shared by live execution and crash recovery.
 */
use crate::record::*;
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Ready,
    Asking(Ticket),
    Running(Ticket, String),
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct State {
    pub session: Option<Session>,
    pub phase: Phase,
    /// What the model may edit; mirrored to transcript.json.
    pub context: Vec<Json>,
    /// Reply and results of the current turn. Not editable, so a call cannot lose its result.
    pub tail: Vec<Json>,
    pub calls: VecDeque<Call>,
    /// User messages that arrived in the middle of a turn, then harness notes.
    pub inbox: Vec<Json>,
    pub notes: Vec<Json>,
    /// Context before the edits the provider has not accepted yet.
    pub last_good: Option<Vec<Json>>,
    /// At least one context edit was accepted by the provider in this session.
    pub accepted_edit: bool,
    /// The context currently differs from the unedited prefix; the adapter may need to know.
    pub edited: bool,
    pub cancelled: bool,
    pub finish: Option<Finish>,
    /// The last reply had calls, so the model expects to see their results.
    pub acted: bool,
    pub turns: u32,
    pub replies: u64,
    pub run_cost: f64,
    pub started: Millis,
    /// Totals of the session; `cost` is None as soon as one price was unknown.
    pub total: Usage,
    pub last: Usage,
    /// The next request begins with the previous one, so the provider's cache must work.
    pub same_start: bool,
    /// Tokens the last request should have read from the cache but did not.
    pub missed: u64,
    pub next: Ticket,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Illegal(pub String);

impl State {
    pub(crate) fn can_open(&self, s: &Session) -> bool {
        s.version == VERSION
            && self.session.as_ref().is_none_or(|old| {
                old.format == s.format && old.system == s.system && old.tool == s.tool
            })
    }

    /// Order matters to providers: results, then the person, then the harness.
    fn settle(&mut self, meter: Option<&Json>) {
        let mut new = std::mem::take(&mut self.tail);
        new.append(&mut self.inbox);
        new.append(&mut self.notes);
        new.extend(meter.cloned());
        if let Some(good) = &mut self.last_good {
            good.extend(new.iter().cloned());
        }
        self.context.append(&mut new);
    }

    fn is_legal(&self, r: &Record) -> bool {
        match (r, &self.phase) {
            (Record::Open(s), Phase::Idle) => self.can_open(s),
            _ if self.session.is_none() => false,
            (Record::User { .. }, _)
            | (Record::Reply(_), Phase::Asking(_))
            | (Record::End { .. } | Record::Cancel, Phase::Running(..)) => true,
            (Record::Ask { ticket, .. }, Phase::Ready) => {
                *ticket == self.next && self.calls.is_empty()
            }
            (Record::Begin { ticket, .. }, Phase::Ready) => {
                *ticket == self.next && self.calls.front().is_some_and(|c| c.command.is_ok())
            }
            (Record::End { status, .. }, Phase::Ready) => {
                *status == RunStatus::NotRun && !self.calls.is_empty()
            }
            (Record::Edit { head, tail, .. }, Phase::Idle | Phase::Ready) => head
                .checked_add(*tail)
                .is_some_and(|sum| sum <= self.context.len()),
            (Record::Revert { .. }, Phase::Asking(_)) => self.last_good.is_some(),
            (Record::Stop { .. }, Phase::Asking(_) | Phase::Ready) => self.calls.is_empty(),
            _ => false,
        }
    }

    fn apply_reply(&mut self, reply: &Reply) {
        // The provider accepted this context.
        if self.last_good.take().is_some() {
            self.accepted_edit = true;
        }
        self.tail.clone_from(&reply.items);
        self.calls = reply.calls.iter().cloned().collect();
        self.finish = Some(reply.finish.clone());
        self.acted = !reply.calls.is_empty();
        let (t, u) = (&mut self.total, &reply.usage);
        let cost = u.cost.filter(|c| c.is_finite() && *c >= 0.0);
        t.cost = if self.replies == 0 {
            cost
        } else {
            t.cost.zip(cost).map(|(a, b)| a + b)
        };
        self.replies = self.replies.saturating_add(1);
        t.context = u.context;
        t.input = t.input.saturating_add(u.input);
        t.cached = t.cached.saturating_add(u.cached);
        t.cache_write = t.cache_write.saturating_add(u.cache_write);
        t.output = t.output.saturating_add(u.output);
        self.run_cost += cost.unwrap_or(0.0);
        self.missed = if self.same_start {
            self.last.input.saturating_sub(u.cached)
        } else {
            0
        };
        self.last = Usage { cost, ..u.clone() };
        self.same_start = true;
        self.phase = Phase::Ready;
    }

    /// The only place where state changes; the same code runs live and on recovery.
    /// An impossible sequence is an error: the journal is damaged or has two writers.
    pub fn apply(&mut self, r: &Record) -> Result<(), Illegal> {
        if !self.is_legal(r) {
            return Err(Illegal(format!("{r:?} in {:?}", self.phase)));
        }
        match r {
            Record::Open(s) => {
                self.session = Some(s.clone());
                self.same_start = false;
            }
            Record::User {
                item, human, at, ..
            } => {
                self.inbox.push(item.clone());
                if *human {
                    self.turns = 0;
                    self.run_cost = 0.0;
                    self.started = *at;
                } else if self.started == 0 {
                    self.started = *at;
                }
                if self.phase == Phase::Idle {
                    self.phase = Phase::Ready;
                }
            }
            Record::Ask { ticket, meter } => {
                self.settle(meter.as_ref());
                self.phase = Phase::Asking(*ticket);
                self.next = ticket.saturating_add(1);
                self.turns = self.turns.saturating_add(1);
                self.finish = None;
            }
            Record::Reply(reply) => self.apply_reply(reply),
            Record::Begin { ticket, out } => {
                self.phase = Phase::Running(*ticket, out.clone());
                self.next = ticket.saturating_add(1);
            }
            Record::End { item, .. } => {
                self.calls.pop_front();
                self.tail.push(item.clone());
                self.phase = Phase::Ready;
            }
            Record::Edit { head, tail, items } => {
                if self.last_good.is_none() {
                    self.last_good = Some(self.context.clone());
                }
                let end = self.context.len() - tail;
                self.context.splice(*head..end, items.iter().cloned());
                self.edited = true;
                self.same_start = false;
            }
            Record::Revert { note } => {
                self.context = self.last_good.take().unwrap_or_default();
                self.edited = self.accepted_edit;
                self.same_start = false;
                self.notes.push(note.clone());
                self.phase = Phase::Ready;
            }
            Record::Cancel => self.cancelled = true,
            Record::Stop { why, .. } => {
                // "Stop, do this instead": a message still waiting starts the next run.
                let go_on = *why == Stop::Interrupted && !self.inbox.is_empty();
                self.settle(None);
                self.cancelled = false;
                self.finish = None;
                self.phase = if go_on { Phase::Ready } else { Phase::Idle };
            }
        }
        Ok(())
    }
}
