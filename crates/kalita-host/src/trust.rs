/*!
 * External repository trust store (`$XDG_STATE_HOME/kalita/trusted_repos.toml`),
 * symlink-safe unfamiliar `.kalita/` inspection, and interactive / fail-closed
 * non-TTY trust gating before loading `.kalita/config.toml` or foreign state.
 */
mod inspect;
mod store;

pub use inspect::{MAX_INSPECTED_ENTRIES, inspect_project_kalita};
pub use store::MAX_TRUST_FILE_BYTES;

use inspect::{inspect_canonical_kalita, sanitize_for_terminal};
use std::{
    collections::BTreeSet,
    env,
    error::Error,
    ffi::OsStr,
    fmt, fs, io,
    path::{Path, PathBuf},
};

const KALITA_DIR: &str = "kalita";
const TRUST_FILE_NAME: &str = "trusted_repos.toml";

/// Factual inventory of a pre-existing `.kalita/` directory found in an untrusted
/// repository, inspected via `openat(O_NOFOLLOW)` and `statat(AT_SYMLINK_NOFOLLOW)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnfamiliarKalita {
    pub project_root: PathBuf,
    pub has_config: bool,
    pub has_memory: bool,
    pub has_sessions: bool,
    pub has_teams: bool,
    pub other_entries: Vec<String>,
    pub symlinks: Vec<String>,
    pub truncated_entries: usize,
}

impl UnfamiliarKalita {
    /// True if `.kalita/` exists on disk but contains no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.has_config
            && !self.has_memory
            && !self.has_sessions
            && !self.has_teams
            && self.other_entries.is_empty()
            && self.symlinks.is_empty()
            && self.truncated_entries == 0
    }
}

impl fmt::Display for UnfamiliarKalita {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if self.has_config {
            parts.push("config.toml".to_owned());
        }
        if self.has_memory {
            parts.push("memory/".to_owned());
        }
        if self.has_sessions {
            parts.push("sessions/".to_owned());
        }
        if self.has_teams {
            parts.push("teams/".to_owned());
        }
        for other in &self.other_entries {
            parts.push(sanitize_for_terminal(other));
        }
        if !self.symlinks.is_empty() {
            let safe_links: Vec<String> = self
                .symlinks
                .iter()
                .map(|s| sanitize_for_terminal(s))
                .collect();
            parts.push(format!("symlinks: [{}]", safe_links.join(", ")));
        }
        if self.truncated_entries > 0 {
            parts.push(format!("... and {} more", self.truncated_entries));
        }
        let summary = if parts.is_empty() {
            "empty directory".to_owned()
        } else {
            parts.join(", ")
        };
        let safe_root = sanitize_for_terminal(&self.project_root.to_string_lossy());
        write!(f, "unfamiliar .kalita/ in {safe_root} ({summary})")
    }
}

/// Trust state of a repository before opening `.kalita/` state or config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustStatus {
    /// No `.kalita/` directory exists in the repository yet.
    Fresh,
    /// Repository has a valid `.kalita/` directory and is recorded in the trust store.
    Trusted,
    /// Repository contains a pre-existing `.kalita/` directory not yet trusted by the operator.
    Untrusted(UnfamiliarKalita),
}

/// Operator response returned by an interactive confirmation callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustDecision {
    /// Allow this run without writing to the external trust store.
    TrustOnce,
    /// Persist the canonical repository root to the trust store and allow this run.
    TrustPersist,
    /// Refuse to proceed.
    Abort,
}

/// Outcome returned when [`TrustStore::enforce`] permits execution to continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustOutcome {
    /// Repository had no `.kalita/` directory yet.
    Fresh,
    /// Repository was already persisted in the trust store.
    Trusted,
    /// Operator confirmed trust for this run only.
    TrustedOnce,
    /// Operator confirmed trust and the canonical root was persisted to the trust store.
    TrustedAndPersisted,
}

/// Typed errors returned by trust store operations and repository trust gating.
#[derive(Debug)]
pub enum TrustError {
    /// Neither `XDG_STATE_HOME` nor `HOME` resolved to an absolute directory.
    MissingHomeDir,
    /// Provided repository or store path is invalid (e.g., non-UTF-8 or missing components).
    InvalidPath { path: PathBuf, reason: String },
    /// Refused to follow a symlink on `.kalita/`, the state dir, or the trust store file.
    Symlink { path: PathBuf },
    /// Expected a directory (e.g., `.kalita/` or state dir) but found another file type.
    NotDirectory { path: PathBuf },
    /// Expected a regular file for the trust store (rejecting FIFOs, devices, dirs).
    NotRegularFile { path: PathBuf },
    /// Trust store file exceeded [`MAX_TRUST_FILE_BYTES`].
    TooLarge { path: PathBuf, max_bytes: usize },
    /// Trust store file failed TOML parsing or schema validation.
    Corrupt { path: PathBuf, reason: String },
    /// Pre-existing unfamiliar `.kalita/` encountered without an interactive TTY.
    UntrustedNonInteractive(UnfamiliarKalita),
    /// Operator declined to trust an unfamiliar `.kalita/` directory.
    Rejected(UnfamiliarKalita),
    /// Underlying filesystem or I/O error.
    Io(io::Error),
}

impl fmt::Display for TrustError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHomeDir => write!(
                f,
                "cannot resolve trust store path: neither XDG_STATE_HOME nor HOME is an absolute path"
            ),
            Self::InvalidPath { path, reason } => write!(
                f,
                "invalid trust path {}: {reason}",
                sanitize_for_terminal(&path.to_string_lossy())
            ),
            Self::Symlink { path } => write!(
                f,
                "refusing to follow symlink at {}",
                sanitize_for_terminal(&path.to_string_lossy())
            ),
            Self::NotDirectory { path } => write!(
                f,
                "expected directory at {}",
                sanitize_for_terminal(&path.to_string_lossy())
            ),
            Self::NotRegularFile { path } => write!(
                f,
                "trust store is not a regular file: {}",
                sanitize_for_terminal(&path.to_string_lossy())
            ),
            Self::TooLarge { path, max_bytes } => write!(
                f,
                "trust store {} exceeds maximum size of {max_bytes} bytes",
                sanitize_for_terminal(&path.to_string_lossy())
            ),
            Self::Corrupt { path, reason } => write!(
                f,
                "corrupt trust store {}: {reason}",
                sanitize_for_terminal(&path.to_string_lossy())
            ),
            Self::UntrustedNonInteractive(info) => write!(
                f,
                "refusing to open {info} in non-interactive mode (no TTY)"
            ),
            Self::Rejected(info) => write!(f, "operator declined to trust {info}"),
            Self::Io(err) => write!(f, "trust store I/O error: {err}"),
        }
    }
}

impl Error for TrustError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for TrustError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Resolve the default external trust store path:
/// `$XDG_STATE_HOME/kalita/trusted_repos.toml`, falling back to
/// `$HOME/.local/state/kalita/trusted_repos.toml`.
pub fn trust_store_path() -> Result<PathBuf, TrustError> {
    let xdg = env::var_os("XDG_STATE_HOME");
    let home = env::var_os("HOME");
    trust_store_path_from(xdg.as_deref(), home.as_deref())
}

/// Pure path resolver for `$XDG_STATE_HOME/kalita/trusted_repos.toml` with XDG fallback
/// to `$HOME/.local/state/kalita/trusted_repos.toml` (ignoring empty or relative values).
pub fn trust_store_path_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, TrustError> {
    if let Some(xdg) = xdg_state_home.filter(|v| !v.is_empty()) {
        let base = Path::new(xdg);
        if base.is_absolute() {
            return Ok(base.join(KALITA_DIR).join(TRUST_FILE_NAME));
        }
    }
    if let Some(home_val) = home.filter(|v| !v.is_empty()) {
        let base = Path::new(home_val);
        if base.is_absolute() {
            return Ok(base
                .join(".local")
                .join("state")
                .join(KALITA_DIR)
                .join(TRUST_FILE_NAME));
        }
    }
    Err(TrustError::MissingHomeDir)
}

/// Persistent external repository trust registry stored outside repositories.
#[derive(Clone, Debug)]
pub struct TrustStore {
    state_dir: PathBuf,
    file_name: String,
    path: PathBuf,
}

impl TrustStore {
    /// Construct a trust store backed by an explicit file path (e.g.
    /// `<state_home>/kalita/trusted_repos.toml`).
    pub fn new(store_path: impl AsRef<Path>) -> Result<Self, TrustError> {
        let path = std::path::absolute(store_path.as_ref())?;
        let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
            return Err(TrustError::InvalidPath {
                path,
                reason: "trust store path must end with a valid UTF-8 filename".to_owned(),
            });
        };
        let Some(state_dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Err(TrustError::InvalidPath {
                path,
                reason: "trust store path must have a parent state directory".to_owned(),
            });
        };
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            file_name: file_name.to_owned(),
            path,
        })
    }

    /// Construct a trust store at the default XDG location returned by [`trust_store_path`].
    pub fn default_location() -> Result<Self, TrustError> {
        Self::new(trust_store_path()?)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return all canonical trusted repository roots currently persisted in the store.
    pub fn list(&self) -> Result<BTreeSet<PathBuf>, TrustError> {
        store::read_store(&self.state_dir, &self.file_name, &self.path)
    }

    /// Check whether `project_root` (after canonicalization) is recorded as trusted.
    pub fn is_trusted(&self, project_root: impl AsRef<Path>) -> Result<bool, TrustError> {
        let canonical = canonical_utf8_root(project_root.as_ref())?;
        let entries = self.list()?;
        Ok(entries.contains(Path::new(&canonical)))
    }

    /// Atomically persist the canonical root of `project_root` into the trust store
    /// (`0700` state directory, `0600` file, `O_NOFOLLOW`, `renameat` + `fsync`).
    pub fn record(&self, project_root: impl AsRef<Path>) -> Result<PathBuf, TrustError> {
        let canonical = canonical_utf8_root(project_root.as_ref())?;
        store::insert_store_entry(&self.state_dir, &self.file_name, &self.path, &canonical)?;
        Ok(PathBuf::from(canonical))
    }

    /// Inspect `<project_root>/.kalita` and classify its trust state without loading
    /// `.kalita/config.toml` or following any symlinks.
    pub fn check(&self, project_root: impl AsRef<Path>) -> Result<TrustStatus, TrustError> {
        let canonical = fs::canonicalize(project_root.as_ref())?;
        let Some(info) = inspect_canonical_kalita(&canonical)? else {
            return Ok(TrustStatus::Fresh);
        };
        let entries = self.list()?;
        if entries.contains(&canonical) {
            Ok(TrustStatus::Trusted)
        } else {
            Ok(TrustStatus::Untrusted(info))
        }
    }

    /// Gate access to `<project_root>/.kalita/` before loading project config or foreign state.
    ///
    /// - [`TrustStatus::Fresh`] and [`TrustStatus::Trusted`] proceed immediately.
    /// - [`TrustStatus::Untrusted`] fails closed with [`TrustError::UntrustedNonInteractive`]
    ///   when `is_tty` is `false` (without calling `confirm`).
    /// - When `is_tty` is `true`, invokes `confirm(&info)` and applies [`TrustDecision`].
    pub fn enforce<F>(
        &self,
        project_root: impl AsRef<Path>,
        is_tty: bool,
        confirm: F,
    ) -> Result<TrustOutcome, TrustError>
    where
        F: FnOnce(&UnfamiliarKalita) -> TrustDecision,
    {
        match self.check(project_root)? {
            TrustStatus::Fresh => Ok(TrustOutcome::Fresh),
            TrustStatus::Trusted => Ok(TrustOutcome::Trusted),
            TrustStatus::Untrusted(info) => {
                if !is_tty {
                    return Err(TrustError::UntrustedNonInteractive(info));
                }
                match confirm(&info) {
                    TrustDecision::TrustOnce => Ok(TrustOutcome::TrustedOnce),
                    TrustDecision::TrustPersist => {
                        self.record(&info.project_root)?;
                        Ok(TrustOutcome::TrustedAndPersisted)
                    }
                    TrustDecision::Abort => Err(TrustError::Rejected(info)),
                }
            }
        }
    }
}

fn canonical_utf8_root(project_root: &Path) -> Result<String, TrustError> {
    let canonical = fs::canonicalize(project_root)?;
    let Some(s) = canonical.to_str() else {
        return Err(TrustError::InvalidPath {
            path: canonical,
            reason: "canonical repository path is not valid UTF-8".to_owned(),
        });
    };
    Ok(s.to_owned())
}
