/*!
 * Symlink-safe, FD-pinned, `flock`-aware project cleanup for `<project>/.kalita/`
 * (`cache/` and unlocked `sessions/<id>/`) that never follows symlinks, skips
 * active locked sessions, enforces recursion depth caps, and preserves
 * `.kalita/config.toml` and `.kalita/.gitignore`.
 */
mod fs_ops;

use fs_ops::{
    LOCK_FILE, LOCK_FILE_CSTR, SessionLockOutcome, ensure_owner_rwx, io_err, join_cstr_path,
    open_child_dir_or_unlink_non_dir, open_dir_nofollow, open_root_dir, read_dir_entries,
    remove_dir_contents, stat_type_nofollow, try_acquire_session_lock, unlink_ignoring_noent,
};
use kalita_core::sanitize::sanitize_single_line;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{AtFlags, FileType, unlinkat},
    io::{Errno, retry_on_intr},
};
use std::{
    error::Error,
    ffi::CStr,
    fmt, io,
    path::{Path, PathBuf},
};

/// Maximum subdirectory nesting depth traversed inside `cache/` or a session directory.
pub const MAX_CLEAN_DEPTH: usize = 64;

const DOT_KALITA_DIR: &str = ".kalita";
const CACHE_DIR: &str = "cache";
const SESSIONS_DIR: &str = "sessions";

/// Targets selected for [`clean_project`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanOptions {
    pub cache: bool,
    pub sessions: bool,
    pub all: bool,
}

impl CleanOptions {
    /// True when `.kalita/cache/` should be removed.
    #[must_use]
    pub const fn effective_cache(&self) -> bool {
        self.all || self.cache
    }

    /// True when unlocked `.kalita/sessions/<id>/` directories should be removed.
    #[must_use]
    pub const fn effective_sessions(&self) -> bool {
        self.all || self.sessions
    }

    /// True when no cleanup target is selected.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.effective_cache() && !self.effective_sessions()
    }
}

/// Summary of work performed by [`clean_project`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanReport {
    /// True if `.kalita/cache/` existed and was removed.
    pub removed_cache: bool,
    /// Lexicographically sorted IDs of unlocked sessions removed from `.kalita/sessions/`.
    pub removed_sessions: Vec<String>,
    /// Lexicographically sorted IDs of active locked sessions skipped without modification.
    pub skipped_active_sessions: Vec<String>,
}

/// Typed errors returned by [`clean_project`].
#[derive(Debug)]
pub enum CleanError {
    /// Caller passed an empty [`CleanOptions`] with neither `cache`, `sessions`, nor `all`.
    NothingSelected,
    /// Refused to follow a symlink at `.kalita`, `.kalita/cache`, `.kalita/sessions`,
    /// or `.kalita/sessions/<id>/session.lock`.
    Symlink { path: PathBuf },
    /// Expected a directory at `path`, but found a non-directory entry.
    NotDirectory { path: PathBuf },
    /// Directory tree exceeded [`MAX_CLEAN_DEPTH`] subdirectories.
    TooDeep { path: PathBuf, max_depth: usize },
    /// Underlying filesystem or I/O error.
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for CleanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NothingSelected => {
                write!(
                    f,
                    "no cleanup target selected (select cache, sessions, or all)"
                )
            }
            Self::Symlink { path } => {
                write!(f, "refusing to follow symlink at {}", sanitize_path(path))
            }
            Self::NotDirectory { path } => {
                write!(f, "expected directory at {}", sanitize_path(path))
            }
            Self::TooDeep { path, max_depth } => write!(
                f,
                "directory nesting exceeded maximum depth of {max_depth} at {}",
                sanitize_path(path)
            ),
            Self::Io { path, source } => {
                write!(f, "cleanup I/O error at {}: {source}", sanitize_path(path))
            }
        }
    }
}

impl Error for CleanError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::NothingSelected
            | Self::Symlink { .. }
            | Self::NotDirectory { .. }
            | Self::TooDeep { .. } => None,
        }
    }
}

/// Clean selected ephemeral artifacts under `<project_root>/.kalita/` without
/// following symlinks or disturbing active locked sessions, `.kalita/config.toml`,
/// or `.kalita/.gitignore`.
pub fn clean_project(
    project_root: impl AsRef<Path>,
    options: CleanOptions,
) -> Result<CleanReport, CleanError> {
    if options.is_empty() {
        return Err(CleanError::NothingSelected);
    }

    let project_root = project_root.as_ref();
    let root_fd = open_root_dir(project_root)?;
    let kalita_path = project_root.join(DOT_KALITA_DIR);

    let Some(kalita_fd) = open_dir_nofollow(root_fd.as_fd(), DOT_KALITA_DIR, &kalita_path)? else {
        return Ok(CleanReport::default());
    };

    let mut report = CleanReport::default();

    if options.effective_cache() {
        report.removed_cache = clean_cache(kalita_fd.as_fd(), &kalita_path)?;
    }

    if options.effective_sessions() {
        clean_sessions(kalita_fd.as_fd(), &kalita_path, &mut report)?;
    }

    report.removed_sessions.sort();
    report.skipped_active_sessions.sort();
    Ok(report)
}

fn clean_cache(kalita_fd: BorrowedFd<'_>, kalita_path: &Path) -> Result<bool, CleanError> {
    let cache_path = kalita_path.join(CACHE_DIR);
    let Some(cache_fd) = open_dir_nofollow(kalita_fd, CACHE_DIR, &cache_path)? else {
        return Ok(false);
    };

    ensure_owner_rwx(cache_fd.as_fd(), &cache_path)?;
    remove_dir_contents(cache_fd.as_fd(), &cache_path, 0, None)?;
    drop(cache_fd);
    unlink_ignoring_noent(kalita_fd, CACHE_DIR, AtFlags::REMOVEDIR, &cache_path)?;
    Ok(true)
}

fn clean_sessions(
    kalita_fd: BorrowedFd<'_>,
    kalita_path: &Path,
    report: &mut CleanReport,
) -> Result<(), CleanError> {
    let sessions_path = kalita_path.join(SESSIONS_DIR);
    let Some(sessions_fd) = open_dir_nofollow(kalita_fd, SESSIONS_DIR, &sessions_path)? else {
        return Ok(());
    };

    for name in read_dir_entries(sessions_fd.as_fd(), &sessions_path)? {
        let child_path = join_cstr_path(&sessions_path, &name);
        let Some(file_type) = stat_type_nofollow(sessions_fd.as_fd(), &name, &child_path)? else {
            continue;
        };

        if file_type != FileType::Directory {
            // Unlink stray symlinks or non-directory entries inside `sessions/` without following.
            unlink_ignoring_noent(
                sessions_fd.as_fd(),
                name.as_c_str(),
                AtFlags::empty(),
                &child_path,
            )?;
            continue;
        }

        let Some(entry_fd) =
            open_child_dir_or_unlink_non_dir(sessions_fd.as_fd(), &name, &child_path)?
        else {
            continue;
        };

        let display_name = name.to_string_lossy().into_owned();
        let lock = match try_acquire_session_lock(entry_fd.as_fd(), &child_path)? {
            SessionLockOutcome::Acquired(lock) => lock,
            SessionLockOutcome::Contended => {
                drop(entry_fd);
                report.skipped_active_sessions.push(display_name);
                continue;
            }
            SessionLockOutcome::Vanished => {
                drop(entry_fd);
                continue;
            }
        };

        // Only restore owner rwx after acquiring the verified `session.lock`, so
        // unreadable/read-only session dirs without a lock still fail closed.
        if let Err(err) = ensure_owner_rwx(entry_fd.as_fd(), &child_path) {
            cleanup_created_lock(entry_fd.as_fd(), lock.created);
            drop(lock.fd);
            drop(entry_fd);
            return Err(err);
        }

        // Keep `session.lock` linked at depth 0 while deleting all sibling entries so
        // concurrent processes observe the live locked inode until teardown completes.
        if let Err(err) =
            remove_dir_contents(entry_fd.as_fd(), &child_path, 0, Some(LOCK_FILE_CSTR))
        {
            cleanup_created_lock(entry_fd.as_fd(), lock.created);
            drop(entry_fd);
            drop(lock.fd);
            if is_dir_not_empty(&err) {
                report.skipped_active_sessions.push(display_name);
                continue;
            }
            return Err(err);
        }

        let lock_path = child_path.join(LOCK_FILE);
        unlink_ignoring_noent(entry_fd.as_fd(), LOCK_FILE, AtFlags::empty(), &lock_path)?;
        drop(entry_fd);
        finish_session_removal(
            sessions_fd.as_fd(),
            name.as_c_str(),
            &child_path,
            display_name,
            lock.fd,
            report,
        )?;
    }

    drop(sessions_fd);

    if report.skipped_active_sessions.is_empty() {
        match retry_on_intr(|| unlinkat(kalita_fd, SESSIONS_DIR, AtFlags::REMOVEDIR)) {
            Ok(()) | Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOENT) => {}
            Err(err) => return Err(io_err(&sessions_path, err)),
        }
    }

    Ok(())
}

/// Remove the emptied session directory while keeping `lock_fd` alive until the
/// `REMOVEDIR` completes; tolerate `ENOTEMPTY`/`EEXIST` if a concurrent opener
/// recreated `session.lock` in the post-unlink window.
fn finish_session_removal(
    sessions_fd: BorrowedFd<'_>,
    name: &CStr,
    child_path: &Path,
    display_name: String,
    lock_fd: OwnedFd,
    report: &mut CleanReport,
) -> Result<(), CleanError> {
    let res = retry_on_intr(|| unlinkat(sessions_fd, name, AtFlags::REMOVEDIR));
    drop(lock_fd);
    match res {
        Ok(()) | Err(Errno::NOENT) => {
            report.removed_sessions.push(display_name);
            Ok(())
        }
        Err(Errno::NOTEMPTY | Errno::EXIST) => {
            report.skipped_active_sessions.push(display_name);
            Ok(())
        }
        Err(err) => Err(io_err(child_path, err)),
    }
}

fn is_dir_not_empty(err: &CleanError) -> bool {
    matches!(
        err,
        CleanError::Io { source, .. }
            if matches!(
                Errno::from_io_error(source),
                Some(Errno::NOTEMPTY | Errno::EXIST)
            )
    )
}

fn cleanup_created_lock(session_fd: BorrowedFd<'_>, created: bool) {
    if created {
        let _ = retry_on_intr(|| unlinkat(session_fd, LOCK_FILE, AtFlags::empty()));
    }
}

fn sanitize_path(path: &Path) -> String {
    sanitize_single_line(&path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{Mode, OFlags, openat};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn finish_session_removal_treats_non_empty_dir_as_skipped_active_session()
    -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let sessions_path = dir.path().join(".kalita/sessions");
        let raced_path = sessions_path.join("s_raced");
        fs::create_dir_all(&raced_path)?;
        let recreated_lock = raced_path.join("session.lock");
        fs::write(&recreated_lock, b"recreated-by-concurrent-open")?;

        let sessions_fd = open_root_dir(&sessions_path)?;
        let dummy_lock_fd = openat(
            sessions_fd.as_fd(),
            "s_raced/session.lock",
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;

        let mut report = CleanReport::default();
        finish_session_removal(
            sessions_fd.as_fd(),
            c"s_raced",
            &raced_path,
            "s_raced".to_owned(),
            dummy_lock_fd,
            &mut report,
        )?;

        assert_eq!(
            report,
            CleanReport {
                removed_cache: false,
                removed_sessions: Vec::new(),
                skipped_active_sessions: vec!["s_raced".to_owned()],
            }
        );
        assert!(raced_path.is_dir());
        assert_eq!(fs::read(&recreated_lock)?, b"recreated-by-concurrent-open");

        assert!(is_dir_not_empty(&io_err(&raced_path, Errno::NOTEMPTY)));
        assert!(is_dir_not_empty(&io_err(&raced_path, Errno::EXIST)));
        assert!(!is_dir_not_empty(&io_err(&raced_path, Errno::ACCESS)));
        assert!(!is_dir_not_empty(&CleanError::TooDeep {
            path: raced_path,
            max_depth: MAX_CLEAN_DEPTH,
        }));
        Ok(())
    }
}
