/*!
 * Public entry point of `kalita-host`: user/project configuration trust
 * boundaries, external repository trust store, optional manual approval gate,
 * symlink-safe project cleanup, per-session directory layout, durable
 * `journal.jsonl` WAL, symlink-safe `transcript.json` mirror, journal-folded
 * context unloading planner, session host loop, child process environment
 * scrubbing, and the portable `bash` command runner.
 */
pub mod approval;
pub mod clean;
pub mod config;
pub mod env;
pub mod host;
pub mod journal;
pub mod layout;
pub mod runner;
pub mod transcript;
pub mod trust;
pub(crate) mod unload;

pub use approval::{
    ApprovalDecision, ApprovalRequest, Approver, ManualGate, NonInteractiveApprover,
};
pub use clean::{CleanError, CleanOptions, CleanReport, MAX_CLEAN_DEPTH, clean_project};

pub use config::{
    ApprovalMode, ApprovalRules, ConfigError, EndpointConfig, EndpointLocality, FormatKind,
    LimitsConfig, MAX_CONFIG_BYTES, PriceConfig, ProjectConfig, ProjectLimitsConfig,
    ResolvedConfig, UserConfig, classify_endpoint_url, load_project_config, load_user_config,
    parse_project_config, parse_user_config, project_config_path, resolve_config, user_config_path,
    user_config_path_from,
};
pub use env::scrub_key_env;
pub use host::{
    DEFAULT_CACHE_MISS_THRESHOLD, DEFAULT_MAX_INLINE_OUTPUT_BYTES, Host, HostConfig,
    HostController, HostError,
};
pub use journal::{Journal, JournalError, OpenedJournal};
pub use layout::{SessionLayout, ensure_kalita_gitignore, validate_session_id};
pub use runner::{
    BashRunner, DEFAULT_MAX_COMMAND_BYTES, DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_TIMEOUT,
    DEFAULT_TIMEOUT, RunnerConfig,
};
pub use transcript::{
    DEFAULT_MAX_TRANSCRIPT_BYTES, DEFAULT_MAX_TRANSCRIPT_DEPTH, TranscriptConfig, TranscriptError,
    TranscriptMirror,
};
pub use trust::{
    MAX_INSPECTED_ENTRIES, MAX_TRUST_FILE_BYTES, TrustDecision, TrustError, TrustOutcome,
    TrustStatus, TrustStore, UnfamiliarKalita, inspect_project_kalita, trust_store_path,
    trust_store_path_from,
};
pub use unload::{DEFAULT_CACHE_TTL_SECS, UnloadConfig, UnloadMode};
