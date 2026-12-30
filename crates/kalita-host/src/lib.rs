/*!
 * Public entry point of `kalita-host`: per-session directory layout, child
 * process environment scrubbing, and the portable `bash` command runner.
 */
pub mod env;
pub mod layout;
pub mod runner;

pub use env::scrub_key_env;
pub use layout::{SessionLayout, validate_session_id};
pub use runner::{
    BashRunner, DEFAULT_MAX_COMMAND_BYTES, DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_TIMEOUT,
    DEFAULT_TIMEOUT, RunnerConfig,
};
