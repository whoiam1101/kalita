/*!
 * Safe FD-pinned file-anchor resolution and SHA-256 hashing relative to a
 * project root: rejects traversal, symlinks, `.kalita/` paths, non-regular
 * files (FIFOs, devices, directories, sockets), and oversized files.
 */
use kalita_core::sanitize::sanitize_single_line;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{AtFlags, CWD, FileType, Mode, OFlags, fstat, openat, statat},
    io::{Errno, retry_on_intr},
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    fs::File,
    io::{self, Read},
    path::Path,
};

/// Default maximum anchored file size hashed by the host (4 MiB).
pub const DEFAULT_MAX_ANCHOR_BYTES: usize = 4 * 1024 * 1024;

const HASH_BUF_SIZE: usize = 8192;

/// Verified regular file anchored inside a project root with its SHA-256 digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchoredFile {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

/// Typed errors returned by [`resolve_and_hash_anchor`].
#[derive(Debug)]
pub enum AnchorError {
    /// Path failed lexical validation (empty, whitespace, absolute, traversal, control chars).
    InvalidPath { path: String, reason: &'static str },
    /// Path targeted `<project>/.kalita/`, which is forbidden as a file anchor.
    ForbiddenKalitaPath { path: String },
    /// Refused to follow a symlink at an intermediate directory or leaf entry.
    Symlink { path: String },
    /// Target exists but is not a regular file (e.g. directory, FIFO, device, or socket).
    NotRegularFile { path: String },
    /// Regular file exceeded `max_bytes` before or during streaming.
    TooLarge { max: usize, actual: u64 },
    /// Project root, intermediate directory, or leaf file does not exist.
    NotFound { path: String },
    /// Underlying filesystem or I/O error.
    Io { path: String, source: io::Error },
}

impl fmt::Display for AnchorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath { path, reason } => write!(
                f,
                "invalid anchor path '{}': {reason}",
                sanitize_single_line(path)
            ),
            Self::ForbiddenKalitaPath { path } => write!(
                f,
                "anchor path inside .kalita/ is forbidden: '{}'",
                sanitize_single_line(path)
            ),
            Self::Symlink { path } => write!(
                f,
                "refusing to follow symlink at anchor path '{}'",
                sanitize_single_line(path)
            ),
            Self::NotRegularFile { path } => write!(
                f,
                "anchor path is not a regular file: '{}'",
                sanitize_single_line(path)
            ),
            Self::TooLarge { max, actual } => {
                write!(
                    f,
                    "anchored file exceeds maximum size of {max} bytes ({actual} bytes)"
                )
            }
            Self::NotFound { path } => {
                write!(f, "anchor path not found: '{}'", sanitize_single_line(path))
            }
            Self::Io { path, source } => write!(
                f,
                "anchor I/O error at '{}': {source}",
                sanitize_single_line(path)
            ),
        }
    }
}

impl Error for AnchorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidPath { .. }
            | Self::ForbiddenKalitaPath { .. }
            | Self::Symlink { .. }
            | Self::NotRegularFile { .. }
            | Self::TooLarge { .. }
            | Self::NotFound { .. } => None,
        }
    }
}

/// Resolve `rel_path` strictly under `project_root` via FD-pinned `openat(O_NOFOLLOW)`
/// traversal and stream up to `max_bytes` into a lowercase 64-hex SHA-256 digest.
pub fn resolve_and_hash_anchor(
    project_root: &Path,
    rel_path: &str,
    max_bytes: usize,
) -> Result<AnchoredFile, AnchorError> {
    let segments = validate_anchor_path(rel_path)?;
    let mut cur_fd = open_project_root(project_root, rel_path)?;

    let (dirs, leaf_slice) = segments.split_at(segments.len() - 1);
    for comp in dirs {
        cur_fd = open_intermediate_dir(cur_fd.as_fd(), comp, rel_path)?;
    }

    let leaf = leaf_slice[0];
    let file_fd = open_leaf_file(cur_fd.as_fd(), leaf, rel_path)?;

    let stat = fstat(file_fd.as_fd()).map_err(|err| AnchorError::Io {
        path: rel_path.to_owned(),
        source: err.into(),
    })?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(AnchorError::NotRegularFile {
            path: rel_path.to_owned(),
        });
    }

    // Fast-fail oversized files before reading, then enforce the same cap while
    // streaming in `hash_regular_fd` so concurrently growing files stay bounded.
    let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let st_size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
    if st_size > max_u64 {
        return Err(AnchorError::TooLarge {
            max: max_bytes,
            actual: st_size,
        });
    }

    let (sha256, bytes) = hash_regular_fd(file_fd, rel_path, max_bytes, max_u64)?;
    Ok(AnchoredFile {
        path: rel_path.to_owned(),
        sha256,
        bytes,
    })
}

/// Resolve and hash each project-relative path, mapping missing, invalid, or
/// unreadable entries to `None` for direct use with `kalita_memory::Graph::compute_stale`.
#[must_use]
pub fn hash_project_anchors(
    project_root: &Path,
    paths: impl IntoIterator<Item = String>,
    max_bytes: usize,
) -> BTreeMap<String, Option<String>> {
    let mut results = BTreeMap::new();
    for path in paths {
        let digest = resolve_and_hash_anchor(project_root, &path, max_bytes)
            .ok()
            .map(|anchored| anchored.sha256);
        results.insert(path, digest);
    }
    results
}

fn validate_anchor_path(rel_path: &str) -> Result<Vec<&str>, AnchorError> {
    if rel_path.is_empty() {
        return Err(invalid_path(rel_path, "path must not be empty"));
    }
    if rel_path.trim() != rel_path {
        return Err(invalid_path(
            rel_path,
            "path must not have leading or trailing whitespace",
        ));
    }
    if rel_path.starts_with('/') {
        return Err(invalid_path(rel_path, "path must be relative"));
    }
    if rel_path.contains('\\') {
        return Err(invalid_path(rel_path, "path must not contain backslashes"));
    }
    if rel_path.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(invalid_path(
            rel_path,
            "path must not contain NUL or control characters",
        ));
    }

    let segments: Vec<&str> = rel_path.split('/').collect();
    for seg in &segments {
        if seg.is_empty() {
            return Err(invalid_path(
                rel_path,
                "path must not contain empty segments or trailing slash",
            ));
        }
        if *seg == "." || *seg == ".." {
            return Err(invalid_path(
                rel_path,
                "path must not contain '.' or '..' segments",
            ));
        }
    }

    if segments[0].eq_ignore_ascii_case(".kalita") {
        return Err(AnchorError::ForbiddenKalitaPath {
            path: rel_path.to_owned(),
        });
    }

    Ok(segments)
}

fn open_project_root(project_root: &Path, rel_path: &str) -> Result<OwnedFd, AnchorError> {
    match retry_on_intr(|| {
        openat(
            CWD,
            project_root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => Ok(fd),
        Err(Errno::NOENT) => Err(AnchorError::NotFound {
            path: rel_path.to_owned(),
        }),
        Err(err) => Err(AnchorError::Io {
            path: rel_path.to_owned(),
            source: err.into(),
        }),
    }
}

fn open_intermediate_dir(
    parent_fd: BorrowedFd<'_>,
    comp: &str,
    rel_path: &str,
) -> Result<OwnedFd, AnchorError> {
    match retry_on_intr(|| {
        openat(
            parent_fd,
            comp,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => Ok(fd),
        Err(Errno::NOENT) => Err(AnchorError::NotFound {
            path: rel_path.to_owned(),
        }),
        Err(Errno::LOOP) => Err(AnchorError::Symlink {
            path: rel_path.to_owned(),
        }),
        Err(Errno::NOTDIR) => {
            // `openat(O_DIRECTORY | O_NOFOLLOW)` returns `ENOTDIR` for symlinks on
            // some platforms (and for non-directory files everywhere), so disambiguate.
            if is_symlink_at(parent_fd, comp, rel_path)? {
                Err(AnchorError::Symlink {
                    path: rel_path.to_owned(),
                })
            } else {
                Err(AnchorError::Io {
                    path: rel_path.to_owned(),
                    source: Errno::NOTDIR.into(),
                })
            }
        }
        Err(err) => Err(AnchorError::Io {
            path: rel_path.to_owned(),
            source: err.into(),
        }),
    }
}

fn open_leaf_file(
    parent_fd: BorrowedFd<'_>,
    leaf: &str,
    rel_path: &str,
) -> Result<OwnedFd, AnchorError> {
    // `O_NONBLOCK` prevents hanging on FIFOs or blocking device nodes before `fstat`
    // rejects non-regular files; `O_NOCTTY` prevents adopting a controlling terminal.
    match retry_on_intr(|| {
        openat(
            parent_fd,
            leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => Ok(fd),
        Err(Errno::NOENT) => Err(AnchorError::NotFound {
            path: rel_path.to_owned(),
        }),
        Err(Errno::LOOP) => Err(AnchorError::Symlink {
            path: rel_path.to_owned(),
        }),
        Err(Errno::NXIO | Errno::OPNOTSUPP) => {
            if is_symlink_at(parent_fd, leaf, rel_path)? {
                Err(AnchorError::Symlink {
                    path: rel_path.to_owned(),
                })
            } else {
                Err(AnchorError::NotRegularFile {
                    path: rel_path.to_owned(),
                })
            }
        }
        Err(err) => Err(AnchorError::Io {
            path: rel_path.to_owned(),
            source: err.into(),
        }),
    }
}

fn is_symlink_at(
    parent_fd: BorrowedFd<'_>,
    name: &str,
    rel_path: &str,
) -> Result<bool, AnchorError> {
    match retry_on_intr(|| statat(parent_fd, name, AtFlags::SYMLINK_NOFOLLOW)) {
        Ok(st) => Ok(FileType::from_raw_mode(st.st_mode) == FileType::Symlink),
        Err(Errno::NOENT) => Ok(false),
        Err(err) => Err(AnchorError::Io {
            path: rel_path.to_owned(),
            source: err.into(),
        }),
    }
}

fn hash_regular_fd(
    file_fd: OwnedFd,
    rel_path: &str,
    max_bytes: usize,
    max_u64: u64,
) -> Result<(String, u64), AnchorError> {
    let mut reader = File::from(file_fd).take(max_u64.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut buf = [0u8; HASH_BUF_SIZE];
    let mut total: u64 = 0;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(AnchorError::Io {
                    path: rel_path.to_owned(),
                    source: err,
                });
            }
        };
        total = total.saturating_add(n as u64);
        if total > max_u64 {
            return Err(AnchorError::TooLarge {
                max: max_bytes,
                actual: total,
            });
        }
        hasher.update(&buf[..n]);
    }

    Ok((encode_hex(&hasher.finalize()), total))
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn invalid_path(path: &str, reason: &'static str) -> AnchorError {
    AnchorError::InvalidPath {
        path: path.to_owned(),
        reason,
    }
}
