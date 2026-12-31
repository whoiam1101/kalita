/*!
 * FD-pinned filesystem primitives for `.kalita/memory/` and `.kalita/cache/`:
 * `O_NOFOLLOW` symlink refusal, `0700`/`0600` permission enforcement,
 * advisory `flock`, atomic `renameat` writes, and shard directory listing.
 */
use crate::error::MemoryError;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{
        AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, fsync,
        ftruncate, mkdirat, openat, renameat, statat, unlinkat,
    },
    io::{Errno, retry_on_intr},
    path::Arg,
};
use std::{
    fs::File,
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_SHARD_NAME_BYTES: usize = 128;
const MAX_TMP_ATTEMPTS: usize = 1024;
const LOCK_FILE: &str = "memory.lock";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Advisory `flock` guard (exclusive for writes/compaction, shared for reads)
/// on `.kalita/memory/memory.lock`.
pub(crate) struct MemoryLock {
    _fd: OwnedFd,
}

impl MemoryLock {
    pub(crate) fn acquire(memory_fd: BorrowedFd<'_>) -> Result<Self, MemoryError> {
        let (fd, created) =
            open_regular_rw_0600(memory_fd, LOCK_FILE, ".kalita/memory/memory.lock")?;
        if created {
            retry_on_intr(|| fsync(memory_fd)).map_err(io::Error::from)?;
        }
        retry_on_intr(|| flock(fd.as_fd(), FlockOperation::LockExclusive))
            .map_err(io::Error::from)?;
        Ok(Self { _fd: fd })
    }

    /// Acquire a shared `flock` if `memory.lock` already exists, without creating files
    /// during read-only operations.
    pub(crate) fn acquire_shared_if_exists(
        memory_fd: BorrowedFd<'_>,
    ) -> Result<Option<Self>, MemoryError> {
        let Some((fd, _)) = open_regular_ro(memory_fd, LOCK_FILE, ".kalita/memory/memory.lock")?
        else {
            return Ok(None);
        };
        retry_on_intr(|| flock(fd.as_fd(), FlockOperation::LockShared)).map_err(io::Error::from)?;
        Ok(Some(Self { _fd: fd }))
    }
}

/// Validate a shard filename under `.kalita/memory/events/`.
///
/// Accepts strict ASCII `[A-Za-z0-9._-]`, non-empty stem, no leading `.`,
/// ending in `.jsonl`, and at most 128 bytes.
pub fn validate_shard_name(name: &str) -> Result<(), MemoryError> {
    if name.is_empty() || name.len() > MAX_SHARD_NAME_BYTES {
        return Err(MemoryError::SecurityViolation(format!(
            "invalid shard name '{name}': length must be 1..={MAX_SHARD_NAME_BYTES} bytes"
        )));
    }
    if name == "." || name == ".." || name.starts_with('.') {
        return Err(MemoryError::SecurityViolation(format!(
            "invalid shard name '{name}': must not start with '.'"
        )));
    }
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return Err(MemoryError::SecurityViolation(format!(
            "invalid shard name '{name}': must end with '.jsonl'"
        )));
    };
    if stem.is_empty() {
        return Err(MemoryError::SecurityViolation(format!(
            "invalid shard name '{name}': empty stem before '.jsonl'"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(MemoryError::SecurityViolation(format!(
            "invalid shard name '{name}': contains disallowed characters"
        )));
    }
    Ok(())
}

pub(crate) fn is_symlink_at<P: Arg + Copy>(parent: BorrowedFd<'_>, name: P) -> bool {
    retry_on_intr(|| statat(parent, name, AtFlags::SYMLINK_NOFOLLOW))
        .is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Symlink)
}

pub(crate) fn open_project_root(project_root: &Path) -> Result<OwnedFd, MemoryError> {
    let fd = retry_on_intr(|| {
        openat(
            CWD,
            project_root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(io::Error::from)?;
    Ok(fd)
}

pub(crate) fn open_child_dir_ro(
    parent: BorrowedFd<'_>,
    name: &str,
    label: &str,
) -> Result<Option<OwnedFd>, MemoryError> {
    let fd = match retry_on_intr(|| {
        openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => {
            return Err(MemoryError::SecurityViolation(format!(
                "refusing to follow symlink at '{label}'"
            )));
        }
        Err(Errno::NOTDIR) => {
            // Linux returns ENOTDIR (rather than ELOOP) when O_DIRECTORY | O_NOFOLLOW
            // hits a symlink; probe without following so symlinks get an explicit error.
            if is_symlink_at(parent, name) {
                return Err(MemoryError::SecurityViolation(format!(
                    "refusing to follow symlink at '{label}'"
                )));
            }
            return Err(MemoryError::SecurityViolation(format!(
                "'{label}' is not a directory"
            )));
        }
        Err(other) => return Err(io::Error::from(other).into()),
    };

    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(MemoryError::SecurityViolation(format!(
            "'{label}' is not a directory"
        )));
    }
    Ok(Some(fd))
}

pub(crate) fn ensure_child_dir_0700(
    parent: BorrowedFd<'_>,
    name: &str,
    label: &str,
) -> Result<OwnedFd, MemoryError> {
    let mode_0700 = Mode::from_raw_mode(0o700);
    let created = match retry_on_intr(|| mkdirat(parent, name, mode_0700)) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(err) => return Err(io::Error::from(err).into()),
    };

    let fd = open_child_dir_ro(parent, name, label)?.ok_or_else(|| {
        MemoryError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("directory '{label}' vanished during creation"),
        ))
    })?;

    // Apply 0700 on the opened FD so permissions hold regardless of process umask.
    retry_on_intr(|| fchmod(fd.as_fd(), mode_0700)).map_err(io::Error::from)?;
    if created {
        retry_on_intr(|| fsync(parent)).map_err(io::Error::from)?;
    }
    Ok(fd)
}

/// Open an existing regular file read-only without following symlinks.
///
/// Returns `Ok(None)` if absent, `Err(SecurityViolation)` on symlinks or non-regular files,
/// or `Ok(Some((fd, permission_bits)))`.
pub(crate) fn open_regular_ro(
    parent: BorrowedFd<'_>,
    name: &str,
    label: &str,
) -> Result<Option<(OwnedFd, u32)>, MemoryError> {
    let fd = match retry_on_intr(|| {
        openat(
            parent,
            name,
            // O_NONBLOCK prevents blocking on FIFOs/devices before fstat verifies S_ISREG.
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => {
            return Err(MemoryError::SecurityViolation(format!(
                "refusing to follow symlink at '{label}'"
            )));
        }
        Err(other) => return Err(io::Error::from(other).into()),
    };

    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(MemoryError::SecurityViolation(format!(
            "'{label}' is not a regular file"
        )));
    }
    Ok(Some((fd, stat.st_mode & 0o777)))
}

/// Open or create a regular file read-write with `O_NOFOLLOW` and `0600` permissions.
pub(crate) fn open_regular_rw_0600(
    parent: BorrowedFd<'_>,
    name: &str,
    label: &str,
) -> Result<(OwnedFd, bool), MemoryError> {
    let mode_0600 = Mode::from_raw_mode(0o600);
    let (fd, created) = match retry_on_intr(|| {
        openat(
            parent,
            name,
            OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
    }) {
        Ok(fd) => (fd, false),
        Err(Errno::NOENT) => {
            let fd = retry_on_intr(|| {
                openat(
                    parent,
                    name,
                    OFlags::RDWR
                        | OFlags::CREATE
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC
                        | OFlags::NONBLOCK,
                    mode_0600,
                )
            })
            .map_err(|err| map_regular_open_err(err, label))?;
            (fd, true)
        }
        Err(err) => return Err(map_regular_open_err(err, label)),
    };

    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(MemoryError::SecurityViolation(format!(
            "'{label}' is not a regular file"
        )));
    }
    // Tighten mode on the opened FD so permissions stay 0600 regardless of umask.
    retry_on_intr(|| fchmod(fd.as_fd(), mode_0600)).map_err(io::Error::from)?;
    Ok((fd, created))
}

fn map_regular_open_err(err: Errno, label: &str) -> MemoryError {
    match err {
        Errno::LOOP => {
            MemoryError::SecurityViolation(format!("refusing to follow symlink at '{label}'"))
        }
        other => io::Error::from(other).into(),
    }
}

/// Atomically write `bytes` to `final_name` inside `dir_fd` with mode `0600`.
pub(crate) fn write_atomic_0600(
    dir_fd: BorrowedFd<'_>,
    final_name: &str,
    tmp_prefix: &str,
    bytes: &[u8],
    label: &str,
) -> Result<(), MemoryError> {
    match retry_on_intr(|| statat(dir_fd, final_name, AtFlags::SYMLINK_NOFOLLOW)) {
        Ok(st) => match FileType::from_raw_mode(st.st_mode) {
            FileType::RegularFile => {}
            FileType::Symlink => {
                return Err(MemoryError::SecurityViolation(format!(
                    "refusing to follow or replace symlink at '{label}'"
                )));
            }
            _ => {
                return Err(MemoryError::SecurityViolation(format!(
                    "refusing to replace non-regular file at '{label}'"
                )));
            }
        },
        Err(Errno::NOENT) => {}
        Err(err) => return Err(io::Error::from(err).into()),
    }

    let (tmp_name, tmp_fd) = create_unique_tmp_0600(dir_fd, tmp_prefix)?;
    let write_res = (|| -> Result<(), MemoryError> {
        let mut file = File::from(tmp_fd);
        file.write_all(bytes)?;
        file.sync_data()?;
        drop(file);
        retry_on_intr(|| renameat(dir_fd, &tmp_name, dir_fd, final_name))
            .map_err(io::Error::from)?;
        retry_on_intr(|| fsync(dir_fd)).map_err(io::Error::from)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = retry_on_intr(|| unlinkat(dir_fd, &tmp_name, AtFlags::empty()));
        return Err(err);
    }
    Ok(())
}

fn create_unique_tmp_0600(
    dir_fd: BorrowedFd<'_>,
    prefix: &str,
) -> Result<(String, OwnedFd), MemoryError> {
    let pid = std::process::id();
    let mode_0600 = Mode::from_raw_mode(0o600);

    for _ in 0..MAX_TMP_ATTEMPTS {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(".{prefix}.tmp.{pid}.{seq}");
        match retry_on_intr(|| {
            openat(
                dir_fd,
                &name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode_0600,
            )
        }) {
            Ok(fd) => {
                if let Err(err) = retry_on_intr(|| fchmod(fd.as_fd(), mode_0600)) {
                    drop(fd);
                    let _ = retry_on_intr(|| unlinkat(dir_fd, &name, AtFlags::empty()));
                    return Err(io::Error::from(err).into());
                }
                return Ok((name, fd));
            }
            Err(Errno::EXIST) => {}
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }

    Err(MemoryError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("failed to allocate unique temporary file for '{prefix}'"),
    )))
}

/// List and lexicographically sort all `.jsonl` shard names inside `events_fd`.
pub(crate) fn list_shard_names(events_fd: BorrowedFd<'_>) -> Result<Vec<String>, MemoryError> {
    let iter_fd = retry_on_intr(|| {
        openat(
            events_fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(io::Error::from)?;

    let mut dir = Dir::new(iter_fd).map_err(io::Error::from)?;
    let mut names = Vec::new();
    while let Some(entry_res) = dir.read() {
        let entry = entry_res.map_err(io::Error::from)?;
        let raw = entry.file_name().to_bytes();
        if raw == b"." || raw == b".." {
            continue;
        }
        let Ok(name) = std::str::from_utf8(raw) else {
            return Err(MemoryError::SecurityViolation(
                "non-UTF-8 filename in '.kalita/memory/events/'".to_owned(),
            ));
        };
        if Path::new(name)
            .extension()
            .is_some_and(|ext| ext == "jsonl")
        {
            validate_shard_name(name)?;
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

pub(crate) fn truncate_and_sync(file: &File, valid_end: u64) -> Result<(), MemoryError> {
    retry_on_intr(|| ftruncate(file.as_fd(), valid_end)).map_err(io::Error::from)?;
    file.sync_data()?;
    Ok(())
}

pub(crate) fn unlink_entry(dir_fd: BorrowedFd<'_>, name: &str) -> Result<(), MemoryError> {
    retry_on_intr(|| unlinkat(dir_fd, name, AtFlags::empty())).map_err(io::Error::from)?;
    Ok(())
}

pub(crate) fn fsync_dir(dir_fd: BorrowedFd<'_>) -> Result<(), MemoryError> {
    retry_on_intr(|| fsync(dir_fd)).map_err(io::Error::from)?;
    Ok(())
}
