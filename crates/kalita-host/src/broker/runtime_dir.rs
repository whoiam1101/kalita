/*!
 * Portable per-session Unix-socket runtime directory with `$XDG_RUNTIME_DIR`
 * validation, `mkdtemp`-style private `0700` fallback, `sun_path <= 103` byte
 * cap enforcement, `0600` socket permissions, and RAII FD-pinned cleanup.
 */
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{
        AtFlags, CWD, FileType, Mode, OFlags, chmodat, fchmod, fstat, mkdirat, openat, statat,
        unlinkat,
    },
    io::{Errno, retry_on_intr},
    process::geteuid,
};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    os::unix::{ffi::OsStrExt, net::UnixListener},
    path::{Component, Path, PathBuf},
};

/// Maximum usable `sun_path` byte length (excluding trailing NUL) enforced for
/// portability across macOS (104-byte) and Linux (108-byte) `AF_UNIX` limits.
pub const MAX_SUN_PATH_BYTES: usize = 103;

const KALITA_SUBDIR: &str = "kalita";
const SOCKET_FILE_NAME: &str = "broker.sock";
const NONCE_RAW_BYTES: usize = 12; // 24 lowercase hex chars (96 bits).
const LEAF_RAW_BYTES: usize = 8; // 16 lowercase hex chars (64 bits).
const MAX_UNIQUE_DIR_ATTEMPTS: usize = 64;
const SAMPLE_NONCE: &str = "0123456789abcdef01234567";
const SAMPLE_LEAF: &str = "kalita-0123456789abcdef";

/// Runtime directory configuration for [`BrokerServer`](super::BrokerServer).
///
/// Defaults read `$XDG_RUNTIME_DIR` and `std::env::temp_dir()`; tests may
/// inject explicit paths without mutating process environment variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeDirConfig {
    pub xdg_runtime_dir: Option<PathBuf>,
    pub fallback_temp_dir: Option<PathBuf>,
}

impl Default for RuntimeDirConfig {
    fn default() -> Self {
        Self {
            xdg_runtime_dir: std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|val| !val.is_empty())
                .map(PathBuf::from),
            fallback_temp_dir: Some(std::env::temp_dir()),
        }
    }
}

/// Owned per-session broker socket directory and cleanup guard.
///
/// Unlinks `broker.sock`, removes the per-session `<nonce>` directory, and
/// removes any fallback `kalita-<random>` leaf directory on `Drop`.
pub(crate) struct BrokerRuntimeDir {
    socket_path: PathBuf,
    nonce_parent_fd: OwnedFd,
    nonce_name: String,
    nonce_fd: OwnedFd,
    fallback_leaf: Option<(OwnedFd, String)>,
}

impl BrokerRuntimeDir {
    /// Prepare a private `0700` per-session nonce directory, bind `broker.sock`
    /// within [`MAX_SUN_PATH_BYTES`], and tighten socket permissions to `0600`.
    pub(crate) fn create_and_bind(config: &RuntimeDirConfig) -> io::Result<(Self, UnixListener)> {
        if let Some(xdg_dir) = config
            .xdg_runtime_dir
            .as_deref()
            .filter(|path| !path.as_os_str().is_empty())
            && let Ok(pair) = try_create_in_xdg(xdg_dir)
        {
            return Ok(pair);
        }
        create_in_fallback(config)
    }

    #[must_use]
    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for BrokerRuntimeDir {
    fn drop(&mut self) {
        let _ =
            retry_on_intr(|| unlinkat(self.nonce_fd.as_fd(), SOCKET_FILE_NAME, AtFlags::empty()));
        let _ = retry_on_intr(|| {
            unlinkat(
                self.nonce_parent_fd.as_fd(),
                &self.nonce_name,
                AtFlags::REMOVEDIR,
            )
        });
        if let Some((ref base_fd, ref leaf_name)) = self.fallback_leaf {
            let _ = retry_on_intr(|| unlinkat(base_fd.as_fd(), leaf_name, AtFlags::REMOVEDIR));
        }
    }
}

fn normalize_xdg_dir(xdg_dir: &Path) -> io::Result<PathBuf> {
    let raw = xdg_dir.as_os_str().as_bytes();
    if raw.is_empty() || !raw.starts_with(b"/") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR must be an absolute path",
        ));
    }
    // Reject `.` / `..` segments on the raw bytes before Rust's `Path`
    // normalization strips them; POSIX treats `symlink/.` and `symlink/` as
    // following the symlink even when `O_NOFOLLOW` is passed to `openat`.
    if raw
        .split(|&b| b == b'/')
        .any(|seg| seg == b"." || seg == b"..")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR must not contain '.' or '..' segments",
        ));
    }
    let mut trimmed = raw;
    while trimmed.len() > 1 && trimmed.ends_with(b"/") {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let normalized = PathBuf::from(OsStr::from_bytes(trimmed));
    if normalized
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR must not contain relative components",
        ));
    }
    Ok(normalized)
}

fn try_create_in_xdg(xdg_dir: &Path) -> io::Result<(BrokerRuntimeDir, UnixListener)> {
    let xdg_dir = normalize_xdg_dir(xdg_dir)?;

    // Fail fast before creating `<xdg>/kalita` when the final path would exceed
    // the portable `AF_UNIX` `sun_path` limit.
    let predicted = xdg_dir
        .join(KALITA_SUBDIR)
        .join(SAMPLE_NONCE)
        .join(SOCKET_FILE_NAME);
    if !fits_sun_path(&predicted) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR socket path exceeds MAX_SUN_PATH_BYTES",
        ));
    }

    let xdg_fd = retry_on_intr(|| {
        openat(
            CWD,
            &xdg_dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(io::Error::from)?;
    verify_dir_owner_0700(xdg_fd.as_fd())?;

    let mode_0700 = Mode::from_raw_mode(0o700);
    let created_kalita = match retry_on_intr(|| mkdirat(xdg_fd.as_fd(), KALITA_SUBDIR, mode_0700)) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(err) => return Err(err.into()),
    };
    let kalita_fd = retry_on_intr(|| {
        openat(
            xdg_fd.as_fd(),
            KALITA_SUBDIR,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(io::Error::from)?;
    if created_kalita {
        retry_on_intr(|| fchmod(kalita_fd.as_fd(), mode_0700)).map_err(io::Error::from)?;
    }
    verify_dir_owner_0700(kalita_fd.as_fd())?;

    let (nonce_name, nonce_fd) = create_unique_dir_0700(kalita_fd.as_fd(), "", NONCE_RAW_BYTES)?;
    let socket_path = xdg_dir
        .join(KALITA_SUBDIR)
        .join(&nonce_name)
        .join(SOCKET_FILE_NAME);
    let runtime_dir = BrokerRuntimeDir {
        socket_path,
        nonce_parent_fd: kalita_fd,
        nonce_name,
        nonce_fd,
        fallback_leaf: None,
    };
    let listener = bind_and_secure_socket(&runtime_dir)?;
    Ok((runtime_dir, listener))
}

fn create_in_fallback(config: &RuntimeDirConfig) -> io::Result<(BrokerRuntimeDir, UnixListener)> {
    let primary = config
        .fallback_temp_dir
        .clone()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(std::env::temp_dir);
    let mut candidates = vec![primary];
    let tmp = PathBuf::from("/tmp");
    if candidates[0] != tmp {
        candidates.push(tmp);
    }

    let mut last_err: Option<io::Error> = None;
    for base_dir in candidates {
        match try_create_in_fallback_base(&base_dir) {
            Ok(pair) => return Ok(pair),
            Err(err) => last_err = Some(err),
        }
    }

    Err(last_err
        .unwrap_or_else(|| io::Error::other("failed to create fallback broker runtime directory")))
}

fn try_create_in_fallback_base(base_dir: &Path) -> io::Result<(BrokerRuntimeDir, UnixListener)> {
    let base_abs = if base_dir.is_absolute() {
        base_dir.to_path_buf()
    } else {
        std::path::absolute(base_dir)?
    };
    let predicted = base_abs
        .join(SAMPLE_LEAF)
        .join(SAMPLE_NONCE)
        .join(SOCKET_FILE_NAME);
    if !fits_sun_path(&predicted) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fallback runtime socket path exceeds MAX_SUN_PATH_BYTES",
        ));
    }

    // Do NOT pass `O_NOFOLLOW` on `base_abs` itself: OS temp dirs like macOS
    // `/tmp -> /private/tmp` are legitimate symlinks. `O_NOFOLLOW` is strictly
    // enforced on the created private `kalita-*` leaf directory and descendants.
    let base_fd = retry_on_intr(|| {
        openat(
            CWD,
            &base_abs,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(io::Error::from)?;

    let (leaf_name, leaf_fd) = create_unique_dir_0700(base_fd.as_fd(), "kalita-", LEAF_RAW_BYTES)?;
    let nonce_res = create_unique_dir_0700(leaf_fd.as_fd(), "", NONCE_RAW_BYTES);
    let (nonce_name, nonce_fd) = match nonce_res {
        Ok(pair) => pair,
        Err(err) => {
            drop(leaf_fd);
            let _ = retry_on_intr(|| unlinkat(base_fd.as_fd(), &leaf_name, AtFlags::REMOVEDIR));
            return Err(err);
        }
    };

    let socket_path = base_abs
        .join(&leaf_name)
        .join(&nonce_name)
        .join(SOCKET_FILE_NAME);
    let runtime_dir = BrokerRuntimeDir {
        socket_path,
        nonce_parent_fd: leaf_fd,
        nonce_name,
        nonce_fd,
        fallback_leaf: Some((base_fd, leaf_name)),
    };
    let listener = bind_and_secure_socket(&runtime_dir)?;
    Ok((runtime_dir, listener))
}

fn bind_and_secure_socket(runtime_dir: &BrokerRuntimeDir) -> io::Result<UnixListener> {
    if !fits_sun_path(&runtime_dir.socket_path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("broker socket path exceeds {MAX_SUN_PATH_BYTES} bytes"),
        ));
    }

    let listener = UnixListener::bind(&runtime_dir.socket_path)?;
    let mode_0600 = Mode::from_raw_mode(0o600);
    retry_on_intr(|| {
        chmodat(
            runtime_dir.nonce_fd.as_fd(),
            SOCKET_FILE_NAME,
            mode_0600,
            AtFlags::empty(),
        )
    })
    .map_err(io::Error::from)?;

    let stat = retry_on_intr(|| {
        statat(
            runtime_dir.nonce_fd.as_fd(),
            SOCKET_FILE_NAME,
            AtFlags::SYMLINK_NOFOLLOW,
        )
    })
    .map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Socket {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bound broker path is not a Unix socket",
        ));
    }
    if stat.st_uid != geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "bound broker socket is not owned by current effective UID",
        ));
    }
    if (Mode::from_raw_mode(stat.st_mode) & Mode::from_raw_mode(0o777)) != mode_0600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "failed to enforce 0600 permissions on broker socket",
        ));
    }

    Ok(listener)
}

fn create_unique_dir_0700(
    parent_fd: BorrowedFd<'_>,
    prefix: &str,
    random_bytes: usize,
) -> io::Result<(String, OwnedFd)> {
    let mode_0700 = Mode::from_raw_mode(0o700);
    for _ in 0..MAX_UNIQUE_DIR_ATTEMPTS {
        let suffix = random_hex(random_bytes)?;
        let name = format!("{prefix}{suffix}");
        match retry_on_intr(|| mkdirat(parent_fd, &name, mode_0700)) {
            Ok(()) => {}
            Err(Errno::EXIST) => continue,
            Err(err) => return Err(err.into()),
        }

        let open_res = retry_on_intr(|| {
            openat(
                parent_fd,
                &name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
        })
        .map_err(io::Error::from);
        let fd = match open_res {
            Ok(fd) => fd,
            Err(err) => {
                let _ = retry_on_intr(|| unlinkat(parent_fd, &name, AtFlags::REMOVEDIR));
                return Err(err);
            }
        };

        if let Err(err) = retry_on_intr(|| fchmod(fd.as_fd(), mode_0700))
            .map_err(io::Error::from)
            .and_then(|()| verify_dir_owner_0700(fd.as_fd()))
        {
            drop(fd);
            let _ = retry_on_intr(|| unlinkat(parent_fd, &name, AtFlags::REMOVEDIR));
            return Err(err);
        }

        return Ok((name, fd));
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique private broker directory",
    ))
}

fn verify_dir_owner_0700(fd: BorrowedFd<'_>) -> io::Result<()> {
    let stat = fstat(fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime path is not a directory",
        ));
    }
    if stat.st_uid != geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime directory is not owned by current effective UID",
        ));
    }
    if (Mode::from_raw_mode(stat.st_mode) & Mode::from_raw_mode(0o777))
        != Mode::from_raw_mode(0o700)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime directory does not have mode 0700",
        ));
    }
    Ok(())
}

fn fits_sun_path(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().len() <= MAX_SUN_PATH_BYTES
}

fn random_hex(num_bytes: usize) -> io::Result<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    let fd = retry_on_intr(|| {
        openat(
            CWD,
            "/dev/urandom",
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(io::Error::from)?;
    let mut file = File::from(fd);
    let mut raw = vec![0u8; num_bytes];
    file.read_exact(&mut raw)?;

    let mut out = String::with_capacity(num_bytes * 2);
    for b in raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}
