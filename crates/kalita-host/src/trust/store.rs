/*!
 * FD-hardened, atomic TOML persistence backend for the external repository
 * trust store under `$XDG_STATE_HOME/kalita/` (or `$HOME/.local/state/kalita/`).
 */
use super::TrustError;
use crate::layout::is_symlink_at;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{
        AtFlags, CWD, FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, fsync, mkdirat,
        openat, renameat, unlinkat,
    },
    io::{Errno, retry_on_intr},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Maximum accepted size of the trust store file (1 MiB).
pub const MAX_TRUST_FILE_BYTES: usize = 1024 * 1024;

const TRUST_SCHEMA_VERSION: u32 = 1;
const MAX_TMP_ATTEMPTS: usize = 1024;

static TRUST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustFile {
    version: u32,
    #[serde(default)]
    repos: BTreeSet<String>,
}

pub(super) fn read_store(
    state_dir: &Path,
    file_name: &str,
    full_path: &Path,
) -> Result<BTreeSet<PathBuf>, TrustError> {
    let Some(dir_fd) = open_state_dir_existing(state_dir)? else {
        return Ok(BTreeSet::new());
    };
    let raw = read_trust_file_from_fd(dir_fd.as_fd(), file_name, full_path)?;
    Ok(raw.into_iter().map(PathBuf::from).collect())
}

struct LockedDir(OwnedFd);

impl Drop for LockedDir {
    fn drop(&mut self) {
        let _ = retry_on_intr(|| flock(self.0.as_fd(), FlockOperation::Unlock));
    }
}

pub(super) fn insert_store_entry(
    state_dir: &Path,
    file_name: &str,
    full_path: &Path,
    canonical_root: &str,
) -> Result<(), TrustError> {
    let dir_fd = ensure_state_dir_0700(state_dir)?;
    retry_on_intr(|| flock(dir_fd.as_fd(), FlockOperation::LockExclusive))
        .map_err(io::Error::from)?;
    let dir_lock = LockedDir(dir_fd);

    let mut repos = read_trust_file_from_fd(dir_lock.0.as_fd(), file_name, full_path)?;
    if !repos.insert(canonical_root.to_owned()) {
        // Already persisted; still tighten file mode to 0600 on disk without rewriting.
        let fd = retry_on_intr(|| {
            openat(
                dir_lock.0.as_fd(),
                file_name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
        })
        .map_err(|err| match err {
            Errno::LOOP => TrustError::Symlink {
                path: full_path.to_path_buf(),
            },
            other => TrustError::Io(other.into()),
        })?;
        let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(TrustError::NotRegularFile {
                path: full_path.to_path_buf(),
            });
        }
        retry_on_intr(|| fchmod(fd.as_fd(), Mode::from_raw_mode(0o600)))
            .map_err(io::Error::from)?;
        return Ok(());
    }

    let payload = TrustFile {
        version: TRUST_SCHEMA_VERSION,
        repos,
    };
    let serialized = toml::to_string_pretty(&payload).map_err(|err| TrustError::Corrupt {
        path: full_path.to_path_buf(),
        reason: format!("failed to serialize trust store: {err}"),
    })?;
    if serialized.len() > MAX_TRUST_FILE_BYTES {
        return Err(TrustError::TooLarge {
            path: full_path.to_path_buf(),
            max_bytes: MAX_TRUST_FILE_BYTES,
        });
    }

    write_atomic_0600(dir_lock.0.as_fd(), file_name, serialized.as_bytes())?;
    Ok(())
}

fn open_state_dir_existing(state_dir: &Path) -> Result<Option<OwnedFd>, TrustError> {
    let fd = match retry_on_intr(|| {
        openat(
            CWD,
            state_dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => {
            return Err(TrustError::Symlink {
                path: state_dir.to_path_buf(),
            });
        }
        Err(Errno::NOTDIR) => {
            if is_symlink_at(CWD, state_dir) {
                return Err(TrustError::Symlink {
                    path: state_dir.to_path_buf(),
                });
            }
            return Err(TrustError::NotDirectory {
                path: state_dir.to_path_buf(),
            });
        }
        Err(other) => return Err(TrustError::Io(other.into())),
    };

    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(TrustError::NotDirectory {
            path: state_dir.to_path_buf(),
        });
    }
    Ok(Some(fd))
}

fn ensure_state_dir_0700(state_dir: &Path) -> Result<OwnedFd, TrustError> {
    let Some(leaf_name) = state_dir.file_name() else {
        return Err(TrustError::InvalidPath {
            path: state_dir.to_path_buf(),
            reason: "trust state directory must have a leaf component".to_owned(),
        });
    };
    let Some(parent) = state_dir.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(TrustError::InvalidPath {
            path: state_dir.to_path_buf(),
            reason: "trust state directory must have a parent directory".to_owned(),
        });
    };

    fs::create_dir_all(parent)?;
    let parent_fd = retry_on_intr(|| {
        openat(
            CWD,
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(io::Error::from)?;

    let mode_0700 = Mode::from_raw_mode(0o700);
    let created = match retry_on_intr(|| mkdirat(parent_fd.as_fd(), leaf_name, mode_0700)) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(err) => return Err(TrustError::Io(err.into())),
    };

    let dir_fd = retry_on_intr(|| {
        openat(
            parent_fd.as_fd(),
            leaf_name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(|err| match err {
        Errno::LOOP => TrustError::Symlink {
            path: state_dir.to_path_buf(),
        },
        Errno::NOTDIR => {
            if is_symlink_at(parent_fd.as_fd(), leaf_name) {
                TrustError::Symlink {
                    path: state_dir.to_path_buf(),
                }
            } else {
                TrustError::NotDirectory {
                    path: state_dir.to_path_buf(),
                }
            }
        }
        other => TrustError::Io(other.into()),
    })?;

    let stat = fstat(dir_fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(TrustError::NotDirectory {
            path: state_dir.to_path_buf(),
        });
    }
    retry_on_intr(|| fchmod(dir_fd.as_fd(), mode_0700)).map_err(io::Error::from)?;
    if created {
        retry_on_intr(|| fsync(parent_fd.as_fd())).map_err(io::Error::from)?;
    }
    Ok(dir_fd)
}

fn read_trust_file_from_fd(
    dir_fd: BorrowedFd<'_>,
    file_name: &str,
    full_path: &Path,
) -> Result<BTreeSet<String>, TrustError> {
    let fd = match retry_on_intr(|| {
        openat(
            dir_fd,
            file_name,
            // O_NONBLOCK prevents blocking on FIFOs/devices before `fstat` checks S_ISREG.
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(BTreeSet::new()),
        Err(Errno::LOOP) => {
            return Err(TrustError::Symlink {
                path: full_path.to_path_buf(),
            });
        }
        Err(other) => return Err(TrustError::Io(other.into())),
    };

    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(TrustError::NotRegularFile {
            path: full_path.to_path_buf(),
        });
    }
    if u64::try_from(stat.st_size).is_ok_and(|sz| sz > MAX_TRUST_FILE_BYTES as u64) {
        return Err(TrustError::TooLarge {
            path: full_path.to_path_buf(),
            max_bytes: MAX_TRUST_FILE_BYTES,
        });
    }

    let limit = (MAX_TRUST_FILE_BYTES as u64).saturating_add(1);
    let mut buf = Vec::new();
    File::from(fd).take(limit).read_to_end(&mut buf)?;
    if buf.len() > MAX_TRUST_FILE_BYTES {
        return Err(TrustError::TooLarge {
            path: full_path.to_path_buf(),
            max_bytes: MAX_TRUST_FILE_BYTES,
        });
    }

    let text = String::from_utf8(buf).map_err(|err| TrustError::Corrupt {
        path: full_path.to_path_buf(),
        reason: format!("invalid UTF-8: {err}"),
    })?;

    let parsed: TrustFile = toml::from_str(&text).map_err(|err| TrustError::Corrupt {
        path: full_path.to_path_buf(),
        reason: err.to_string(),
    })?;
    if parsed.version != TRUST_SCHEMA_VERSION {
        return Err(TrustError::Corrupt {
            path: full_path.to_path_buf(),
            reason: format!(
                "unsupported trust store version {} (expected {TRUST_SCHEMA_VERSION})",
                parsed.version
            ),
        });
    }
    for repo in &parsed.repos {
        if !Path::new(repo).is_absolute() {
            return Err(TrustError::Corrupt {
                path: full_path.to_path_buf(),
                reason: format!("trusted repo entry '{repo}' must be an absolute path"),
            });
        }
    }
    Ok(parsed.repos)
}

fn write_atomic_0600(dir_fd: BorrowedFd<'_>, target_name: &str, bytes: &[u8]) -> io::Result<()> {
    let (tmp_name, tmp_fd) = create_unique_tmp_0600(dir_fd)?;
    let write_result = (|| -> io::Result<()> {
        let mut file = File::from(tmp_fd);
        file.write_all(bytes)?;
        file.sync_data()?;
        drop(file);
        retry_on_intr(|| renameat(dir_fd, &tmp_name, dir_fd, target_name))
            .map_err(io::Error::from)?;
        retry_on_intr(|| fsync(dir_fd)).map_err(io::Error::from)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = retry_on_intr(|| unlinkat(dir_fd, &tmp_name, AtFlags::empty()));
        return Err(err);
    }
    Ok(())
}

fn create_unique_tmp_0600(dir_fd: BorrowedFd<'_>) -> io::Result<(String, OwnedFd)> {
    let pid = std::process::id();
    let mode_0600 = Mode::from_raw_mode(0o600);

    for _ in 0..MAX_TMP_ATTEMPTS {
        let seq = TRUST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(".trust.tmp.{pid}.{seq}");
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
                    return Err(err.into());
                }
                return Ok((name, fd));
            }
            Err(Errno::EXIST) => {}
            Err(err) => return Err(err.into()),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary trust store file",
    ))
}
