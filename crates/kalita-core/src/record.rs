/*!
 * Journal record types and wire-level metadata persisted to `journal.jsonl`.
 * Any incompatible change to these structures requires bumping `VERSION`.
 */
use serde::{Deserialize, Serialize};

/// A native provider message; the core never looks inside. Compared by meaning, not by spelling:
/// key order and spaces do not matter, and the stored spelling never changes by itself.
pub type Json = serde_json::Value;
/// Identifies one started operation. A result with any other ticket is stale and is dropped.
pub type Ticket = u64;
/// Unix time in milliseconds; always comes from outside.
pub type Millis = u64;

pub const VERSION: u32 = 1;

/// What the conversation is bound to. `system` and `tool` are stored as sent:
/// providers may invalidate earlier reasoning when either of them changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub version: u32,
    pub format: String,
    pub model: String,
    pub root: String,
    pub system: String,
    pub tool: Json,
    /// Session this one was converted from, if any.
    pub parent: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    /// Err: the arguments could not be parsed; the text explains why.
    pub command: Result<String, String>,
    pub timeout_s: Option<u32>,
    pub label: Option<String>,
}

/// Token counts and cost for one reply or for the accumulated session totals.
/// `input` is total input tokens, including both `cached` and `cache_write`.
/// `cost` is None when the price is unknown.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub context: u64,
    pub input: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub output: u64,
    pub cost: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Finish {
    Complete,
    Truncated,
    Refused(String),
    ContextFull,
}

/// `items` are native and always safe to send back; `text` is for people.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub items: Vec<Json>,
    pub text: String,
    pub calls: Vec<Call>,
    pub finish: Finish,
    pub usage: Usage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Ok,
    Error,
    Interrupted,
    Denied,
    NotRun,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stop {
    Done,
    Truncated,
    Refused,
    Interrupted,
    Limit,
    Overflow,
    Fault,
    Crash,
}

/// The journal. State is a fold over these records and nothing else.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Record {
    /// First record; repeated when the project moved or the model changed.
    Open(Session),
    User {
        text: String,
        item: Json,
        human: bool,
        at: Millis,
    },
    Ask {
        ticket: Ticket,
        meter: Option<Json>,
    },
    Reply(Reply),
    /// Runs the first pending call. `out` is relative to the session folder.
    Begin {
        ticket: Ticket,
        out: String,
    },
    End {
        status: RunStatus,
        item: Json,
    },
    /// Replaces the middle of the context: `head` first and `tail` last items stay.
    Edit {
        head: usize,
        tail: usize,
        items: Vec<Json>,
    },
    Revert {
        note: Json,
    },
    Cancel,
    Stop {
        why: Stop,
        detail: String,
    },
}
