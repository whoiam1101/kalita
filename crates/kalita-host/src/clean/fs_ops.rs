/*!
 * Low-level FD-pinned filesystem helpers for `kalita_host::clean`: symlink-safe
 * directory traversal, two-phase lock-file (`session.lock` / `memory.lock`)
 * creation and post-`flock` inode verification, read-only directory permission
 * restoration via `fchmod`, and depth-bounded recursive deletion.
 */
use super::{CleanError, MAX_CLEAN_DEPTH};
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{
        AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, openat,
        statat, unlinkat,
    },
    io::{Errno, retry_on_intr},
    path::Arg,
};
use std::{
    ffi::{CStr, CString, OsStr},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

pub(super) const SESSION_LOCK_FILE: &str = "session.lock";
pub(super) const SESSION_LOCK_FILE_CSTR: &CStr = c"session.lock";
pub(super) const MEMORY_LOCK_FILE: &str = "memory.lock";
pub(super) const MEMORY_LOCK_FILE_CSTR: &CStr = c"memory.lock";

const MAX_LOCK_OPEN_RETRIES: usize = 4;

/// Verified exclusive lock handle on a directory's lock file (`session.lock` or `memory.lock`).
pub(super) struct AcquiredDirLock {
    fd: OwnedFd,
    /// True when cleanup created the lock file itself via `O_CREAT | O_EXCL`.
    pub(super) created: bool,
}

impl Drop for AcquiredDirLock {
    fn drop(&mut self) {
        // Explicitly unlock before closing so a concurrent `fork()` -> `exec()`
        // in another thread cannot briefly pin the flock via an inherited FD.
        let _ = retry_on_intr(|| flock(self.fd.as_fd(), FlockOperation::Unlock));
    }
}

/// Three-way outcome of probing and locking a directory's lock file.
pub(super) enum DirLockOutcome {
    /// Exclusive `flock` acquired and verified against the live directory entry inode.
    Acquired(AcquiredDirLock),
    /// Held by an active process or raced with concurrent lock replacement.
    Contended,
    /// Parent directory disappeared concurrently while opening the lock file.
    Vanished,
}

enum LockOpen {
    Opened(OwnedFd, bool),
    Contended,
    Vanished,
}

/// Acquire an exclusive non-blocking `flock` on `lock_file` under `dir_fd` and
/// verify post-lock that the live directory entry still points to the same
/// regular-file inode (`st_dev`, `st_ino`).
pub(super) fn try_acquire_dir_lock(
    dir_fd: BorrowedFd<'_>,
    dir_path: &Path,
    lock_file: &str,
) -> Result<DirLockOutcome, CleanError> {
    let lock_path = dir_path.join(lock_file);
    let (lock_fd, created) = match open_or_create_lock_file(dir_fd, lock_file, &lock_path)? {
        LockOpen::Opened(fd, created) => (fd, created),
        LockOpen::Contended => return Ok(DirLockOutcome::Contended),
        LockOpen::Vanished => return Ok(DirLockOutcome::Vanished),
    };

    let fd_stat = fstat(lock_fd.as_fd()).map_err(|err| io_err(&lock_path, err))?;
    if FileType::from_raw_mode(fd_stat.st_mode) != FileType::RegularFile {
        return Err(io_err(
            &lock_path,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{lock_file} is not a regular file"),
            ),
        ));
    }

    match retry_on_intr(|| flock(lock_fd.as_fd(), FlockOperation::NonBlockingLockExclusive)) {
        Ok(()) => {}
        Err(err) if err == Errno::WOULDBLOCK || err == Errno::AGAIN => {
            return Ok(DirLockOutcome::Contended);
        }
        Err(err) => return Err(io_err(&lock_path, err)),
    }
    let lock = AcquiredDirLock {
        fd: lock_fd,
        created,
    };

    // Re-stat the lock file after `flock` succeeds to ensure we locked the live
    // directory entry rather than an unlinked or replaced inode.
    let live_stat = match retry_on_intr(|| statat(dir_fd, lock_file, AtFlags::SYMLINK_NOFOLLOW)) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(DirLockOutcome::Contended),
        Err(err) => return Err(io_err(&lock_path, err)),
    };
    if FileType::from_raw_mode(live_stat.st_mode) != FileType::RegularFile
        || live_stat.st_dev != fd_stat.st_dev
        || live_stat.st_ino != fd_stat.st_ino
    {
        return Ok(DirLockOutcome::Contended);
    }

    Ok(DirLockOutcome::Acquired(lock))
}

/// Open an existing lock file without `O_CREAT` first, falling back to
/// `O_CREAT | O_EXCL` on `ENOENT` so cleanup knows whether it created the file.
fn open_or_create_lock_file(
    dir_fd: BorrowedFd<'_>,
    lock_file: &str,
    lock_path: &Path,
) -> Result<LockOpen, CleanError> {
    let base_flags =
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let create_flags = base_flags | OFlags::CREATE | OFlags::EXCL;
    let mode_0600 = Mode::from_raw_mode(0o600);

    for _ in 0..MAX_LOCK_OPEN_RETRIES {
        match retry_on_intr(|| openat(dir_fd, lock_file, base_flags, Mode::empty())) {
            Ok(fd) => return Ok(LockOpen::Opened(fd, false)),
            Err(Errno::NOENT) => {}
            Err(Errno::LOOP) => {
                return Err(CleanError::Symlink {
                    path: lock_path.to_path_buf(),
                });
            }
            Err(Errno::ISDIR) => {
                return Err(io_err(
                    lock_path,
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{lock_file} is not a regular file"),
                    ),
                ));
            }
            Err(err) => return Err(io_err(lock_path, err)),
        }

        match retry_on_intr(|| openat(dir_fd, lock_file, create_flags, mode_0600)) {
            Ok(fd) => return Ok(LockOpen::Opened(fd, true)),
            Err(Errno::EXIST) => {}
            Err(Errno::NOENT) => return Ok(LockOpen::Vanished),
            Err(Errno::LOOP) => {
                return Err(CleanError::Symlink {
                    path: lock_path.to_path_buf(),
                });
            }
            Err(err) => return Err(io_err(lock_path, err)),
        }
    }

    Ok(LockOpen::Contended)
}

/// Restore owner `rwx` (`0o700`) bits on an already-pinned directory FD so
/// read-only subdirectories (e.g. `0500` caches) can be emptied without debris.
pub(super) fn ensure_owner_rwx(dir_fd: BorrowedFd<'_>, dir_path: &Path) -> Result<(), CleanError> {
    let stat = fstat(dir_fd).map_err(|err| io_err(dir_path, err))?;
    let current = Mode::from_raw_mode(stat.st_mode) & Mode::from_raw_mode(0o7777);
    if !current.contains(Mode::RWXU) {
        retry_on_intr(|| fchmod(dir_fd, current | Mode::RWXU))
            .map_err(|err| io_err(dir_path, err))?;
    }
    Ok(())
}

/// Recursively remove all entries inside `dir_fd` up to [`MAX_CLEAN_DEPTH`].
///
/// When `skip_at_root` is `Some(name)`, that direct child entry at `depth == 0`
/// is left untouched (used to keep `session.lock` / `memory.lock` linked until
/// sibling entries are fully deleted).
pub(super) fn remove_dir_contents(
    dir_fd: BorrowedFd<'_>,
    dir_path: &Path,
    depth: usize,
    skip_at_root: Option<&CStr>,
) -> Result<(), CleanError> {
    for name in read_dir_entries(dir_fd, dir_path)? {
        if depth == 0 && skip_at_root == Some(name.as_c_str()) {
            continue;
        }
        let child_path = join_cstr_path(dir_path, &name);
        let Some(file_type) = stat_type_nofollow(dir_fd, &name, &child_path)? else {
            continue;
        };

        if file_type == FileType::Directory {
            if depth >= MAX_CLEAN_DEPTH {
                return Err(CleanError::TooDeep {
                    path: child_path,
                    max_depth: MAX_CLEAN_DEPTH,
                });
            }
            let Some(child_fd) = open_child_dir_or_unlink_non_dir(dir_fd, &name, &child_path)?
            else {
                continue;
            };
            ensure_owner_rwx(child_fd.as_fd(), &child_path)?;
            remove_dir_contents(child_fd.as_fd(), &child_path, depth + 1, None)?;
            drop(child_fd);
            unlink_ignoring_noent(dir_fd, name.as_c_str(), AtFlags::REMOVEDIR, &child_path)?;
        } else {
            unlink_ignoring_noent(dir_fd, name.as_c_str(), AtFlags::empty(), &child_path)?;
        }
    }
    Ok(())
}

pub(super) fn open_root_dir(project_root: &Path) -> Result<OwnedFd, CleanError> {
    match retry_on_intr(|| {
        openat(
            CWD,
            project_root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => Ok(fd),
        Err(Errno::NOTDIR) => Err(CleanError::NotDirectory {
            path: project_root.to_path_buf(),
        }),
        Err(err) => Err(io_err(project_root, err)),
    }
}

/// Open a direct child directory under `parent_fd` with `O_DIRECTORY | O_NOFOLLOW`,
/// disambiguating symlinks from non-directories consistently across Linux and macOS.
pub(super) fn open_dir_nofollow<P: Arg + Copy>(
    parent_fd: BorrowedFd<'_>,
    name: P,
    path: &Path,
) -> Result<Option<OwnedFd>, CleanError> {
    let fd = match retry_on_intr(|| {
        openat(
            parent_fd,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => {
            return match retry_on_intr(|| statat(parent_fd, name, AtFlags::SYMLINK_NOFOLLOW)) {
                Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
                    Err(CleanError::Symlink {
                        path: path.to_path_buf(),
                    })
                }
                Ok(_) => Err(CleanError::NotDirectory {
                    path: path.to_path_buf(),
                }),
                Err(Errno::NOENT) => Ok(None),
                Err(err) => Err(io_err(path, err)),
            };
        }
        Err(err) => return Err(io_err(path, err)),
    };

    let stat = fstat(fd.as_fd()).map_err(|err| io_err(path, err))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(CleanError::NotDirectory {
            path: path.to_path_buf(),
        });
    }
    Ok(Some(fd))
}

/// Open a child expected to be a directory with `O_DIRECTORY | O_NOFOLLOW`, or
/// unlink it directly if a concurrent actor swapped it for a symlink or non-directory
/// in the TOCTOU window between `statat` and `openat`.
pub(super) fn open_child_dir_or_unlink_non_dir(
    parent_fd: BorrowedFd<'_>,
    name: &CStr,
    child_path: &Path,
) -> Result<Option<OwnedFd>, CleanError> {
    match retry_on_intr(|| {
        openat(
            parent_fd,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => {
            unlink_ignoring_noent(parent_fd, name, AtFlags::empty(), child_path)?;
            Ok(None)
        }
        Err(err) => Err(io_err(child_path, err)),
    }
}

pub(super) fn stat_type_nofollow(
    parent_fd: BorrowedFd<'_>,
    name: &CStr,
    child_path: &Path,
) -> Result<Option<FileType>, CleanError> {
    match retry_on_intr(|| statat(parent_fd, name, AtFlags::SYMLINK_NOFOLLOW)) {
        Ok(st) => Ok(Some(FileType::from_raw_mode(st.st_mode))),
        Err(Errno::NOENT) => Ok(None),
        Err(err) => Err(io_err(child_path, err)),
    }
}

pub(super) fn read_dir_entries(
    dir_fd: BorrowedFd<'_>,
    dir_path: &Path,
) -> Result<Vec<CString>, CleanError> {
    let dir = match retry_on_intr(|| Dir::read_from(dir_fd)) {
        Ok(dir) => dir,
        Err(Errno::NOENT) => return Ok(Vec::new()),
        Err(err) => return Err(io_err(dir_path, err)),
    };
    let mut names = Vec::new();
    for entry_res in dir {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(Errno::NOENT) => break,
            Err(err) => return Err(io_err(dir_path, err)),
        };
        let name = entry.file_name();
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(name.to_owned());
    }
    names.sort();
    Ok(names)
}

pub(super) fn unlink_ignoring_noent<P: Arg + Copy>(
    parent_fd: BorrowedFd<'_>,
    name: P,
    flags: AtFlags,
    path: &Path,
) -> Result<(), CleanError> {
    match retry_on_intr(|| unlinkat(parent_fd, name, flags)) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(io_err(path, err)),
    }
}

pub(super) fn io_err(path: &Path, err: impl Into<io::Error>) -> CleanError {
    CleanError::Io {
        path: path.to_path_buf(),
        source: err.into(),
    }
}

pub(super) fn join_cstr_path(parent: &Path, name: &CStr) -> PathBuf {
    parent.join(OsStr::from_bytes(name.to_bytes()))
}
