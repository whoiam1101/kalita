/*!
 * Public entry point of `kalita-host`: user/project configuration trust
 * boundaries, external repository trust store, optional manual approval gate,
 * authenticated per-session Unix-socket broker, symlink-safe project cleanup,
 * safe FD-pinned file-anchor hashing, defensive host `git` helpers, per-session
 * directory layout, durable `journal.jsonl` WAL, symlink-safe `transcript.json`
 * mirror, journal-folded context unloading planner, session host loop, child
 * process environment scrubbing, and the portable `bash` command runner.
 */
pub mod anchor;
pub mod approval;
pub mod broker;
pub mod clean;
pub mod config;
pub mod env;
pub mod git;
pub mod host;
pub mod journal;
pub mod layout;
pub mod runner;
pub mod transcript;
pub mod trust;
pub(crate) mod unload;

pub use anchor::{
    AnchorError, AnchoredFile, DEFAULT_MAX_ANCHOR_BYTES, hash_project_anchors,
    resolve_and_hash_anchor,
};
pub use approval::{
    ApprovalDecision, ApprovalRequest, Approver, ManualGate, NonInteractiveApprover,
};
pub use broker::{
    BrokerClient, BrokerClientError, BrokerConfig, BrokerError, BrokerHandler, BrokerRequest,
    BrokerResponse, BrokerRpcError, BrokerServer, DEFAULT_BROKER_IO_TIMEOUT,
    DEFAULT_MAX_WRITES_PER_CALL, DEFAULT_MAX_WRITES_PER_SESSION, MAX_BROKER_MESSAGE_BYTES,
    MAX_SUN_PATH_BYTES, RuntimeDirConfig,
};
pub use clean::{CleanError, CleanOptions, CleanReport, MAX_CLEAN_DEPTH, clean_project};

pub use config::{
    ApprovalMode, ApprovalRules, ConfigError, EndpointConfig, EndpointLocality, FormatKind,
    LimitsConfig, MAX_CONFIG_BYTES, PriceConfig, ProjectConfig, ProjectLimitsConfig,
    ResolvedConfig, TuiConfig, UserConfig, classify_endpoint_url, load_project_config,
    load_user_config, parse_project_config, parse_user_config, project_config_path, resolve_config,
    user_config_path, user_config_path_from,
};
pub use env::scrub_key_env;
pub use git::{
    DEFAULT_GIT_MAX_OUTPUT_BYTES, DEFAULT_GIT_TIMEOUT, GitCommit, GitError, git_changed_files,
    git_commits_since, git_current_branch, git_head_commit,
};
pub use host::{
    DEFAULT_CACHE_MISS_THRESHOLD, DEFAULT_MAX_INLINE_OUTPUT_BYTES, Host, HostConfig,
    HostController, HostError,
};
pub use journal::{Journal, JournalError, OpenedJournal};
pub use layout::{SessionLayout, ensure_kalita_gitignore, validate_session_id};
pub use runner::{
    ActivePgidTracker, BashRunner, DEFAULT_MAX_COMMAND_BYTES, DEFAULT_MAX_OUTPUT_BYTES,
    DEFAULT_MAX_TIMEOUT, DEFAULT_TIMEOUT, RunnerConfig,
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
