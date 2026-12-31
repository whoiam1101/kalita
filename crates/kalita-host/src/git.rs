/*!
 * Defensive host `git` helpers for zero-token episodic and commit anchoring:
 * scrubs configured `key_env` secrets, neutralizes hooks, fsmonitor, GPG/SSH
 * signing, promisor lazy-fetch, and repo-local drivers, and runs every
 * invocation in an isolated process group with strict timeout and output
 * bounds.
 */
mod exec;

use exec::{GitExec, GitOutput};
use kalita_core::sanitize::sanitize_single_line;
use std::{collections::BTreeSet, error::Error, fmt, io, path::Path, time::Duration};

/// Default timeout for a single host `git` subprocess invocation.
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default combined output cap for a single host `git` subprocess invocation (1 MiB).
pub const DEFAULT_GIT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Summary of one git commit for zero-token episodic/commit anchoring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitCommit {
    pub sha: String,
    pub subject: String,
    pub files: Vec<String>,
}

/// Typed errors returned by host `git` helpers.
#[derive(Debug)]
pub enum GitError {
    /// Subprocess exceeded the configured timeout and was torn down.
    Timeout,
    /// Subprocess output exceeded `max_bytes` and was torn down.
    OutputLimit { max_bytes: usize },
    /// Caller supplied a malformed git revision/SHA.
    InvalidRevision { rev: String },
    /// Caller supplied a valid-looking revision that is absent or not a commit.
    UnknownRevision(String),
    /// Repo config contains a driver key that cannot be safely neutralized via `-c`.
    UnsafeConfig { key: String },
    /// Subprocess exited with a non-zero status.
    CommandFailed {
        command: &'static str,
        code: Option<i32>,
        stderr: String,
    },
    /// Underlying OS/process I/O error.
    Io(io::Error),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "host git command timed out"),
            Self::OutputLimit { max_bytes } => {
                write!(f, "host git output exceeded maximum of {max_bytes} bytes")
            }
            Self::InvalidRevision { rev } => {
                write!(f, "invalid git revision '{}'", sanitize_single_line(rev))
            }
            Self::UnknownRevision(rev) => {
                write!(f, "unknown git commit '{}'", sanitize_single_line(rev))
            }
            Self::UnsafeConfig { key } => write!(
                f,
                "unsafe git config driver key '{}'",
                sanitize_single_line(key)
            ),
            Self::CommandFailed {
                command,
                code,
                stderr,
            } => write!(
                f,
                "host git {command} failed (code {code:?}): {}",
                sanitize_single_line(stderr)
            ),
            Self::Io(err) => write!(f, "host git I/O error: {err}"),
        }
    }
}

impl Error for GitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Timeout
            | Self::OutputLimit { .. }
            | Self::InvalidRevision { .. }
            | Self::UnknownRevision(_)
            | Self::UnsafeConfig { .. }
            | Self::CommandFailed { .. } => None,
        }
    }
}

impl From<io::Error> for GitError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Return the current git branch name (including an unborn symbolic `HEAD`),
/// or the 7-character short commit SHA on a detached `HEAD`, or `Ok(None)`
/// when `project_root` is outside a git work tree or `HEAD` is unresolvable.
pub fn git_current_branch(
    project_root: &Path,
    key_env: &[String],
) -> Result<Option<String>, GitError> {
    let git = GitExec::new(project_root, key_env);
    if !git.is_inside_work_tree()? {
        return Ok(None);
    }
    let sym = git.run(&[], &["symbolic-ref", "--short", "-q", "HEAD"])?;
    if sym.status.success() {
        let branch = String::from_utf8_lossy(sym.stdout.trim_ascii()).into_owned();
        if !branch.is_empty() {
            return Ok(Some(branch));
        }
    }
    let rev = git.run(
        &[],
        &["rev-parse", "--short=7", "--verify", "--quiet", "HEAD"],
    )?;
    if rev.status.success() {
        let sha = String::from_utf8_lossy(rev.stdout.trim_ascii()).into_owned();
        if !sha.is_empty() {
            return Ok(Some(sha));
        }
    }
    Ok(None)
}

/// Return the current `HEAD` commit (with repo-relative changed files excluding
/// `.kalita/`), or `Ok(None)` when `project_root` is not inside a git work tree
/// or `HEAD` is unborn.
pub fn git_head_commit(
    project_root: &Path,
    key_env: &[String],
) -> Result<Option<GitCommit>, GitError> {
    let mut commits = git_commits_since(project_root, None, key_env, 1)?;
    Ok(commits.pop())
}

/// List up to `max_commits` commits from `base_sha..HEAD` (or `HEAD` when
/// `base_sha` is `None`), excluding `.kalita/` paths from each commit's `files`.
pub fn git_commits_since(
    project_root: &Path,
    base_sha: Option<&str>,
    key_env: &[String],
    max_commits: usize,
) -> Result<Vec<GitCommit>, GitError> {
    if let Some(base) = base_sha {
        validate_hex_sha(base)?;
    }
    if max_commits == 0 {
        return Ok(Vec::new());
    }

    let git = GitExec::new(project_root, key_env);
    if !git.is_inside_work_tree()? {
        return Ok(Vec::new());
    }
    let overrides = git.discover_driver_overrides()?;
    if let Some(base) = base_sha
        && !git.has_commit(&overrides, base)?
    {
        return Err(GitError::UnknownRevision(base.to_owned()));
    }
    if !git.has_commit(&overrides, "HEAD")? {
        return Ok(Vec::new());
    }

    let range = match base_sha {
        Some(base) => format!("{base}..HEAD"),
        None => "HEAD".to_owned(),
    };
    let max_arg = format!("--max-count={max_commits}");
    let stdout = git.run_ok(
        "log",
        &overrides,
        &[
            "log",
            "-z",
            "--no-show-signature",
            "--no-patch",
            "--no-ext-diff",
            "--no-textconv",
            &max_arg,
            "--format=%H%x00%s",
            &range,
            "--",
        ],
    )?;
    if stdout.is_empty() {
        return Ok(Vec::new());
    }

    let parts: Vec<&[u8]> = stdout.split(|&b| b == 0).collect();
    let (pairs, _) = parts.as_chunks::<2>();
    let mut commits = Vec::with_capacity(pairs.len());
    for [raw_sha, raw_subject] in pairs {
        let sha = String::from_utf8_lossy(raw_sha).into_owned();
        let subject = String::from_utf8_lossy(raw_subject).into_owned();
        if sha.is_empty() {
            continue;
        }
        validate_hex_sha(&sha)?;
        let files = commit_files(&git, &overrides, &sha)?;
        commits.push(GitCommit {
            sha,
            subject,
            files,
        });
    }
    Ok(commits)
}

/// Return up to `max_files` sorted, deduplicated repo-relative modified,
/// staged, or untracked file paths, excluding `.kalita/` and directory entries.
pub fn git_changed_files(
    project_root: &Path,
    key_env: &[String],
    max_files: usize,
) -> Result<Vec<String>, GitError> {
    if max_files == 0 {
        return Ok(Vec::new());
    }
    let git = GitExec::new(project_root, key_env);
    if !git.is_inside_work_tree()? {
        return Ok(Vec::new());
    }
    let overrides = git.discover_driver_overrides()?;
    let stdout = git.run_ok(
        "status",
        &overrides,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=all",
        ],
    )?;
    Ok(parse_porcelain_z(&stdout, max_files))
}

fn commit_files(
    git: &GitExec<'_>,
    overrides: &[String],
    sha: &str,
) -> Result<Vec<String>, GitError> {
    let mut args: Vec<&str> = "diff-tree --root --diff-merges=first-parent --no-commit-id --name-only -r -z --no-ext-diff --no-textconv"
        .split_ascii_whitespace()
        .collect();
    args.push(sha);
    let stdout = git.run_ok("diff-tree", overrides, &args)?;
    let mut files = BTreeSet::new();
    for raw in stdout.split(|&b| b == 0) {
        push_repo_path(&mut files, raw);
    }
    Ok(files.into_iter().collect())
}

fn parse_porcelain_z(stdout: &[u8], max_files: usize) -> Vec<String> {
    let mut paths = BTreeSet::new();
    let mut iter = stdout.split(|&b| b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        push_repo_path(&mut paths, &entry[3..]);
        if (matches!(entry[0], b'R' | b'C') || matches!(entry[1], b'R' | b'C'))
            && let Some(orig) = iter.next()
        {
            push_repo_path(&mut paths, orig);
        }
    }
    paths.into_iter().take(max_files).collect()
}

fn push_repo_path(paths: &mut BTreeSet<String>, raw: &[u8]) {
    if raw.is_empty() {
        return;
    }
    let path = String::from_utf8_lossy(raw);
    let normalized = path.trim_start_matches("./");
    if normalized.is_empty() || normalized.ends_with('/') {
        return;
    }
    let first = normalized.split('/').next();
    if !first.is_some_and(|seg| seg.eq_ignore_ascii_case(".kalita")) {
        paths.insert(normalized.to_owned());
    }
}

fn validate_hex_sha(rev: &str) -> Result<(), GitError> {
    if (4..=64).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(GitError::InvalidRevision {
            rev: rev.to_owned(),
        })
    }
}

fn command_failed(command: &'static str, out: &GitOutput) -> GitError {
    GitError::CommandFailed {
        command,
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    }
}
