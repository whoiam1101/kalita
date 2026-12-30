/*!
 * Configuration, error types, clock alias, and external controller handle for
 * the session [`Host`](super::Host) execution loop.
 */
use crate::{
    host::workers::{HostCommand, LoopMsg},
    journal::JournalError,
    runner::DEFAULT_TIMEOUT,
    transcript::TranscriptConfig,
    unload::UnloadConfig,
};
use kalita_core::{Illegal, Json, Limits, Millis};
use std::{
    error::Error,
    fmt, io,
    sync::{Arc, mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Default cap on inline command output included in the tool result (16 KiB).
pub const DEFAULT_MAX_INLINE_OUTPUT_BYTES: usize = 16 * 1024;

/// Default minimum missed cached tokens before emitting `Event::Problem`.
pub const DEFAULT_CACHE_MISS_THRESHOLD: u64 = 1;

/// Clock function returning Unix timestamps in milliseconds.
pub(crate) type Clock = Arc<dyn Fn() -> Millis + Send + Sync>;

/// Runtime configuration for [`Host`](super::Host).
#[derive(Clone, Debug)]
pub struct HostConfig {
    pub limits: Limits,
    pub auto_mode: bool,
    pub default_timeout: Duration,
    pub max_inline_output_bytes: usize,
    pub transcript: TranscriptConfig,
    pub unload: UnloadConfig,
    pub cache_miss_threshold: u64,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            limits: Limits {
                turns: 50,
                cost: 10.0,
                window: 200_000,
            },
            auto_mode: true,
            default_timeout: DEFAULT_TIMEOUT,
            max_inline_output_bytes: DEFAULT_MAX_INLINE_OUTPUT_BYTES,
            transcript: TranscriptConfig::default(),
            unload: UnloadConfig::default(),
            cache_miss_threshold: DEFAULT_CACHE_MISS_THRESHOLD,
        }
    }
}

/// Errors returned by [`Host`](super::Host) session lifecycle and execution operations.
#[derive(Debug)]
pub enum HostError {
    Journal(JournalError),
    Illegal(Illegal),
    Io(io::Error),
    WorkerPanicked,
    /// Returned after a fatal persistence, worker-spawn, or worker-panic error;
    /// reopen the session via [`Host::open`](super::Host::open) to recover cleanly.
    Poisoned,
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Journal(err) => write!(f, "{err}"),
            Self::Illegal(err) => write!(f, "illegal session state transition: {}", err.0),
            Self::Io(err) => write!(f, "host I/O error: {err}"),
            Self::WorkerPanicked => write!(f, "background host worker panicked"),
            Self::Poisoned => write!(
                f,
                "host is poisoned after a fatal error; reopen session to recover"
            ),
        }
    }
}

impl Error for HostError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Journal(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Illegal(_) | Self::WorkerPanicked | Self::Poisoned => None,
        }
    }
}

impl From<JournalError> for HostError {
    fn from(err: JournalError) -> Self {
        Self::Journal(err)
    }
}

impl From<Illegal> for HostError {
    fn from(err: Illegal) -> Self {
        Self::Illegal(err)
    }
}

impl From<io::Error> for HostError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Thread-safe handle for sending mid-turn `User` or `Interrupt` commands into
/// a running [`Host`](super::Host) loop.
#[derive(Clone, Debug)]
pub struct HostController {
    pub(super) tx: mpsc::Sender<LoopMsg>,
}

impl HostController {
    /// Queue a user or harness message into the host loop.
    #[must_use]
    pub fn user(&self, text: String, item: Json, human: bool) -> bool {
        self.tx
            .send(LoopMsg::Command(HostCommand::User { text, item, human }))
            .is_ok()
    }

    /// Request immediate interruption of an in-flight `Ask` or `Run`.
    #[must_use]
    pub fn interrupt(&self) -> bool {
        self.tx
            .send(LoopMsg::Command(HostCommand::Interrupt))
            .is_ok()
    }
}

pub(super) fn system_millis() -> Millis {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
