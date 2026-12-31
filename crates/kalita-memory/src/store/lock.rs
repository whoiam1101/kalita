/*!
 * Verified advisory `flock` acquisition for `.kalita/memory/memory.lock`:
 * post-`flock` `(st_dev, st_ino)` live-entry verification with bounded retries
 * against concurrent unlinks/cleanups, plus unlocked-read stability checks.
 */
use super::{
    KALITA_DIR, MEMORY_DIR,
    fs_ops::{ensure_child_dir_0700, open_child_dir_ro, open_regular_ro, open_regular_rw_0600},
};
use crate::error::MemoryError;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{AtFlags, FileType, FlockOperation, flock, fstat, fsync, statat},
    io::{Errno, retry_on_intr},
};
use std::io;

pub(crate) const MAX_LOCK_ATTEMPTS: usize = 16;
const LOCK_FILE: &str = "memory.lock";

/// Advisory `flock` guard (exclusive for writes/compaction, shared for reads)
/// verified against the live `.kalita/memory/memory.lock` directory entry.
pub(crate) struct MemoryLock {
    fd: OwnedFd,
}

impl Drop for MemoryLock {
    fn drop(&mut self) {
        // Explicitly unlock before closing so a concurrent `fork()` -> `exec()`
        // in another thread cannot briefly pin the flock via an inherited FD.
        let _ = retry_on_intr(|| flock(self.fd.as_fd(), FlockOperation::Unlock));
    }
}

impl MemoryLock {
    /// Acquire a verified exclusive `flock` on `.kalita/memory/memory.lock` from `root_fd`.
    ///
    /// Re-verifies `(st_dev, st_ino)` of `.kalita`, `.kalita/memory`, and `memory.lock`
    /// after `flock` succeeds, retrying from `root_fd` if a concurrent cleanup or unlink
    /// replaced any entry while waiting.
    pub(crate) fn acquire_from_root(
        root_fd: BorrowedFd<'_>,
        create_dirs: bool,
    ) -> Result<(Self, OwnedFd), MemoryError> {
        for _ in 0..MAX_LOCK_ATTEMPTS {
            let kalita_fd = if create_dirs {
                match ensure_child_dir_0700(root_fd, KALITA_DIR, ".kalita") {
                    Ok(fd) => fd,
                    Err(MemoryError::Io(err)) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err),
                }
            } else {
                open_child_dir_ro(root_fd, KALITA_DIR, ".kalita")?.ok_or_else(|| {
                    MemoryError::Io(io::Error::new(
                        io::ErrorKind::NotFound,
                        "'.kalita' does not exist",
                    ))
                })?
            };

            let memory_fd = if create_dirs {
                match ensure_child_dir_0700(kalita_fd.as_fd(), MEMORY_DIR, ".kalita/memory") {
                    Ok(fd) => fd,
                    Err(MemoryError::Io(err)) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err),
                }
            } else {
                open_child_dir_ro(kalita_fd.as_fd(), MEMORY_DIR, ".kalita/memory")?.ok_or_else(
                    || {
                        MemoryError::Io(io::Error::new(
                            io::ErrorKind::NotFound,
                            "'.kalita/memory' does not exist",
                        ))
                    },
                )?
            };

            let (lock_fd, created) = match open_regular_rw_0600(
                memory_fd.as_fd(),
                LOCK_FILE,
                ".kalita/memory/memory.lock",
            ) {
                Ok(pair) => pair,
                Err(MemoryError::Io(err))
                    if create_dirs && err.kind() == io::ErrorKind::NotFound =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };

            if created {
                retry_on_intr(|| fsync(memory_fd.as_fd())).map_err(io::Error::from)?;
            }
            retry_on_intr(|| flock(lock_fd.as_fd(), FlockOperation::LockExclusive))
                .map_err(io::Error::from)?;
            let lock = Self { fd: lock_fd };

            if is_same_entry(root_fd, KALITA_DIR, kalita_fd.as_fd(), FileType::Directory)?
                && is_same_entry(
                    kalita_fd.as_fd(),
                    MEMORY_DIR,
                    memory_fd.as_fd(),
                    FileType::Directory,
                )?
                && is_same_entry(
                    memory_fd.as_fd(),
                    LOCK_FILE,
                    lock.fd.as_fd(),
                    FileType::RegularFile,
                )?
            {
                return Ok((lock, memory_fd));
            }
        }

        Err(MemoryError::Io(io::Error::other(
            "failed to acquire verified exclusive memory lock after retries",
        )))
    }

    /// Acquire a verified shared `flock` on `.kalita/memory/memory.lock` when it exists,
    /// without creating files during read-only operations.
    ///
    /// Returns:
    /// - `Ok(None)` when `.kalita` or `.kalita/memory` does not exist.
    /// - `Ok(Some((None, memory_fd)))` when `.kalita/memory` exists without `memory.lock`.
    /// - `Ok(Some((Some(lock), memory_fd)))` when verified `LOCK_SH` is held on `memory.lock`.
    pub(crate) fn acquire_shared_verified(
        root_fd: BorrowedFd<'_>,
    ) -> Result<Option<(Option<Self>, OwnedFd)>, MemoryError> {
        for _ in 0..MAX_LOCK_ATTEMPTS {
            let Some(kalita_fd) = open_child_dir_ro(root_fd, KALITA_DIR, ".kalita")? else {
                return Ok(None);
            };
            let Some(memory_fd) =
                open_child_dir_ro(kalita_fd.as_fd(), MEMORY_DIR, ".kalita/memory")?
            else {
                return Ok(None);
            };
            let Some((lock_fd, _)) =
                open_regular_ro(memory_fd.as_fd(), LOCK_FILE, ".kalita/memory/memory.lock")?
            else {
                return Ok(Some((None, memory_fd)));
            };

            retry_on_intr(|| flock(lock_fd.as_fd(), FlockOperation::LockShared))
                .map_err(io::Error::from)?;
            let lock = Self { fd: lock_fd };

            if is_same_entry(root_fd, KALITA_DIR, kalita_fd.as_fd(), FileType::Directory)?
                && is_same_entry(
                    kalita_fd.as_fd(),
                    MEMORY_DIR,
                    memory_fd.as_fd(),
                    FileType::Directory,
                )?
                && is_same_entry(
                    memory_fd.as_fd(),
                    LOCK_FILE,
                    lock.fd.as_fd(),
                    FileType::RegularFile,
                )?
            {
                return Ok(Some((Some(lock), memory_fd)));
            }
        }

        Err(MemoryError::Io(io::Error::other(
            "failed to acquire verified shared memory lock after retries",
        )))
    }
}

/// Verify that an unlocked read saw no concurrent writer/compactor create `memory.lock`
/// or replace `.kalita/memory`.
pub(crate) fn is_unlocked_dir_stable(
    root_fd: BorrowedFd<'_>,
    memory_fd: BorrowedFd<'_>,
) -> Result<bool, MemoryError> {
    match retry_on_intr(|| statat(memory_fd, LOCK_FILE, AtFlags::SYMLINK_NOFOLLOW)) {
        Err(Errno::NOENT) => {}
        Ok(_) => return Ok(false),
        Err(err) => return Err(io::Error::from(err).into()),
    }
    let Some(kalita_fd) = open_child_dir_ro(root_fd, KALITA_DIR, ".kalita")? else {
        return Ok(false);
    };
    is_same_entry(
        kalita_fd.as_fd(),
        MEMORY_DIR,
        memory_fd,
        FileType::Directory,
    )
}

fn is_same_entry(
    parent: BorrowedFd<'_>,
    name: &str,
    fd: BorrowedFd<'_>,
    expected_type: FileType,
) -> Result<bool, MemoryError> {
    let fd_stat = fstat(fd).map_err(io::Error::from)?;
    let path_stat = match retry_on_intr(|| statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(false),
        Err(err) => return Err(io::Error::from(err).into()),
    };
    Ok(FileType::from_raw_mode(path_stat.st_mode) == expected_type
        && path_stat.st_dev == fd_stat.st_dev
        && path_stat.st_ino == fd_stat.st_ino)
}
