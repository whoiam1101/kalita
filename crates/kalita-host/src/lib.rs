/*!
 * Public entry point of `kalita-host`: per-session directory layout, durable
 * `journal.jsonl` WAL, symlink-safe `transcript.json` mirror, journal-folded
 * context unloading planner, session host loop, child process environment
 * scrubbing, and the portable `bash` command runner.
 */
pub mod env;
pub mod host;
pub mod journal;
pub mod layout;
pub mod runner;
pub mod transcript;
pub(crate) mod unload;

pub use env::scrub_key_env;
pub use host::{
    DEFAULT_CACHE_MISS_THRESHOLD, DEFAULT_MAX_INLINE_OUTPUT_BYTES, Host, HostConfig,
    HostController, HostError,
};
pub use journal::{Journal, JournalError, OpenedJournal};
pub use layout::{SessionLayout, validate_session_id};
pub use runner::{
    BashRunner, DEFAULT_MAX_COMMAND_BYTES, DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_TIMEOUT,
    DEFAULT_TIMEOUT, RunnerConfig,
};
pub use transcript::{
    DEFAULT_MAX_TRANSCRIPT_BYTES, DEFAULT_MAX_TRANSCRIPT_DEPTH, TranscriptConfig, TranscriptError,
    TranscriptMirror,
};
pub use unload::{DEFAULT_CACHE_TTL_SECS, UnloadConfig, UnloadMode};
