/*!
 * Port traits implemented by host and provider crates, plus event types
 * streamed to the user interface.
 */
use crate::{machine::Fault, plan::Plan, record::*};
use std::{
    fs::File,
    io,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

pub type Cancel = Arc<AtomicBool>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    Timeout,
    Cancelled,
    OutputLimit,
    Denied(String),
}

/// Blocking on purpose: the host gives every call its own thread.
/// Contract: when it returns, for any reason, the command no longer runs.
pub trait Executor: Send + Sync {
    fn run(&self, command: &str, timeout: Duration, out: File, cancel: &Cancel)
    -> io::Result<Exit>;
}

/// Blocking; repeats temporary failures itself.
/// Contract: returns within 200 ms after `cancel` is set.
pub trait Model: Send + Sync {
    fn ask(&self, request: &Request, cancel: &Cancel, live: &dyn Fn(Live)) -> Result<Reply, Fault>;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Request<'a> {
    pub session: &'a Session,
    pub context: &'a [Json],
    /// The history was edited: reasoning signed over the old text is no longer valid.
    pub edited: bool,
}

/// Reset: a retry has begun, forget the text shown so far.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Live {
    Text(String),
    Reset,
}

/// What the interface receives. Everything it shows comes from here or from the journal.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Saved(Vec<Record>),
    Live(Ticket, Live),
    Sandbox(bool),
    /// `applied: false` in the "only count" mode.
    Unload {
        plan: Plan,
        applied: bool,
    },
    Problem(String),
}
