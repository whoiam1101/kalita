/*!
 * Per-session execution directory layout under `<project>/.kalita/sessions/<id>/`
 * with strict session-ID validation, symlink rejection, `.kalita/.gitignore`
 * initialization, and explicit `0700`/`0600` permission enforcement independent
 * of process `umask`.
 */
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{
        AtFlags, CWD, FileType, Mode, OFlags, fchmod, fstat, fsync, linkat, mkdirat, openat,
        statat, unlinkat,
    },
    io::{Errno, retry_on_intr},
    path::Arg,
};
use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_SESSION_ID_BYTES: usize = 128;
const MAX_OUT_FILE_BYTES: usize = 255;
const MAX_TMP_ATTEMPTS: usize = 1024;
const GITIGNORE_FILE: &str = ".gitignore";
const GITIGNORE_CONTENT: &[u8] = b"*\n";

static GITIGNORE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Validate a session identifier used as a single directory component under
/// `<project>/.kalita/sessions/`.
///
/// Rejects empty strings, `.` / `..`, leading dots, path separators, NUL bytes,
/// overly long names, and any character outside ASCII `[A-Za-z0-9_-]`.
pub fn validate_session_id(session_id: &str) -> io::Result<()> {
    if session_id.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session id must not be empty",
        ));
    }
    if session_id.len() > MAX_SESSION_ID_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("session id exceeds {MAX_SESSION_ID_BYTES} bytes"),
        ));
    }
    if session_id.starts_with('.') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session id must not start with '.'",
        ));
    }
    if !session_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session id contains invalid characters",
        ));
    }
    Ok(())
}

/// Validated paths for a single session under `<project_root>/.kalita/sessions/<id>/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionLayout {
    project_root: PathBuf,
    session_id: String,
    session_dir: PathBuf,
    home_dir: PathBuf,
    work_dir: PathBuf,
    out_dir: PathBuf,
}

impl SessionLayout {
    /// Create or open the per-session layout under `project_root/.kalita/sessions/<session_id>/`,
    /// ensuring `.kalita/.gitignore` exists as a `0600` regular file, refusing symlinks on every
    /// session directory component, and enforcing mode `0700`.
    pub fn prepare(project_root: impl AsRef<Path>, session_id: &str) -> io::Result<Self> {
        validate_session_id(session_id)?;
        let project_root = std::path::absolute(project_root.as_ref())?;
        let root_fd = open_project_root(&project_root)?;
        let kalita_fd = ensure_child_dir_0700(root_fd.as_fd(), ".kalita")?;
        ensure_kalita_gitignore_fd(kalita_fd.as_fd())?;
        let sessions_dir_fd = ensure_child_dir_0700(kalita_fd.as_fd(), "sessions")?;
        let leaf_fd = ensure_child_dir_0700(sessions_dir_fd.as_fd(), session_id)?;
        let _home_fd = ensure_child_dir_0700(leaf_fd.as_fd(), "home")?;
        let work_fd = ensure_child_dir_0700(leaf_fd.as_fd(), "work")?;
        let _out_fd = ensure_child_dir_0700(work_fd.as_fd(), "out")?;

        let session_dir = project_root
            .join(".kalita")
            .join("sessions")
            .join(session_id);
        let home_dir = session_dir.join("home");
        let work_dir = session_dir.join("work");
        let out_dir = work_dir.join("out");

        Ok(Self {
            project_root,
            session_id: session_id.to_owned(),
            session_dir,
            home_dir,
            work_dir,
            out_dir,
        })
    }

    #[must_use]
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    #[must_use]
    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    #[must_use]
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    #[must_use]
    pub fn out_dir(&self) -> &Path {
        &self.out_dir
    }

    #[must_use]
    pub fn journal_path(&self) -> PathBuf {
        self.session_dir.join("journal.jsonl")
    }

    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.session_dir.join("session.lock")
    }

    #[must_use]
    pub fn transcript_path(&self) -> PathBuf {
        self.work_dir.join("transcript.json")
    }

    /// Create or open `sessions/<id>/` component-wise with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
    /// and `0700` permission enforcement.
    pub(crate) fn open_session_dir(&self) -> io::Result<OwnedFd> {
        let root_fd = open_project_root(&self.project_root)?;
        let kalita_fd = ensure_child_dir_0700(root_fd.as_fd(), ".kalita")?;
        let sessions_dir_fd = ensure_child_dir_0700(kalita_fd.as_fd(), "sessions")?;
        ensure_child_dir_0700(sessions_dir_fd.as_fd(), &self.session_id)
    }

    /// Create or open `sessions/<id>/work/` component-wise with
    /// `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` and `0700` permission enforcement.
    pub(crate) fn open_work_dir(&self) -> io::Result<OwnedFd> {
        let session_fd = self.open_session_dir()?;
        ensure_child_dir_0700(session_fd.as_fd(), "work")
    }

    /// Create a brand-new output file inside `work/out/` with `0600` permissions,
    /// refusing symlinks along every session component and failing if the file exists.
    ///
    /// Accepts either a `work/`-relative `out/<name>` path (as produced by
    /// `kalita_core::out_name`) or a bare `<name>` filename.
    pub fn create_out_file(&self, rel_path: &str) -> io::Result<File> {
        let file_name = validate_out_file_name(rel_path)?;

        let work_fd = self.open_work_dir()?;
        let out_fd = ensure_child_dir_0700(work_fd.as_fd(), "out")?;

        let mode_0600 = Mode::from_raw_mode(0o600);
        let fd = retry_on_intr(|| {
            openat(
                out_fd.as_fd(),
                file_name,
                OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode_0600,
            )
        })
        .map_err(io::Error::from)?;
        retry_on_intr(|| fchmod(fd.as_fd(), mode_0600)).map_err(io::Error::from)?;
        Ok(File::from(fd))
    }

    /// Open an existing command output file inside `work/out/` for read-only access.
    ///
    /// Strictly accepts `out/<single-file-component>` (rejecting traversal, leading
    /// `/`, extra `/`, NUL bytes, symlinks along every session component, directories,
    /// FIFOs, sockets, and devices) and verifies the opened target is a regular file.
    pub fn open_out_read(&self, out_rel: &str) -> io::Result<File> {
        let Some(name) = out_rel.strip_prefix("out/") else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "output path must start with 'out/'",
            ));
        };
        let file_name = validate_out_component(name)?;

        let root_fd = open_project_root(&self.project_root)?;
        let kalita_fd = open_child_dir_nofollow(root_fd.as_fd(), ".kalita")?;
        let sessions_dir_fd = open_child_dir_nofollow(kalita_fd.as_fd(), "sessions")?;
        let leaf_fd = open_child_dir_nofollow(sessions_dir_fd.as_fd(), &self.session_id)?;
        let work_fd = open_child_dir_nofollow(leaf_fd.as_fd(), "work")?;
        let out_fd = open_child_dir_nofollow(work_fd.as_fd(), "out")?;

        let fd = retry_on_intr(|| {
            openat(
                out_fd.as_fd(),
                file_name,
                // O_NONBLOCK prevents blocking on FIFOs/devices before `fstat` verifies S_ISREG.
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
        })
        .map_err(|err| match err {
            Errno::LOOP => io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to follow symlink at 'out/{file_name}'"),
            ),
            other => other.into(),
        })?;

        let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("'out/{file_name}' is not a regular file"),
            ));
        }
        Ok(File::from(fd))
    }
}

fn validate_out_file_name(rel_path: &str) -> io::Result<&str> {
    let name = rel_path.strip_prefix("out/").unwrap_or(rel_path);
    validate_out_component(name)
}

fn validate_out_component(name: &str) -> io::Result<&str> {
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output file name must not be empty",
        ));
    }
    if name.len() > MAX_OUT_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("output file name exceeds {MAX_OUT_FILE_BYTES} bytes"),
        ));
    }
    if name.starts_with('.') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output file name must not start with '.'",
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output file name contains invalid characters",
        ));
    }
    Ok(name)
}

/// Ensure `<project_root>/.kalita/` exists with mode `0700` and contains a regular
/// `.gitignore` file (created with `*\n` and mode `0600` if absent, verified without
/// following symlinks and preserved without clobbering if already present).
pub fn ensure_kalita_gitignore(project_root: impl AsRef<Path>) -> io::Result<PathBuf> {
    let project_root = std::path::absolute(project_root.as_ref())?;
    let root_fd = open_project_root(&project_root)?;
    let kalita_fd = ensure_child_dir_0700(root_fd.as_fd(), ".kalita")?;
    ensure_kalita_gitignore_fd(kalita_fd.as_fd())?;
    Ok(project_root.join(".kalita").join(GITIGNORE_FILE))
}

/// Ensure `.gitignore` exists inside an already-opened `.kalita/` directory FD.
///
/// Fast-paths when `.gitignore` already exists (verifying `S_ISREG` via
/// `O_NOFOLLOW | O_NONBLOCK` and enforcing mode `0600` without creating a temp
/// file or modifying contents). When absent, writes `*\n` to a private `0600`
/// temp file, syncs it, and publishes via `linkat` without clobbering racing
/// creators (always unlinking the temp file).
pub(crate) fn ensure_kalita_gitignore_fd(kalita_fd: BorrowedFd<'_>) -> io::Result<()> {
    match verify_existing_gitignore_0600(kalita_fd) {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(err) => return Err(err),
    }

    let (tmp_name, tmp_fd) = create_unique_gitignore_tmp_0600(kalita_fd)?;

    let write_res = (|| -> io::Result<()> {
        let mut file = File::from(tmp_fd);
        file.write_all(GITIGNORE_CONTENT)?;
        file.sync_data()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = retry_on_intr(|| unlinkat(kalita_fd, &tmp_name, AtFlags::empty()));
        return Err(err);
    }

    let link_res = retry_on_intr(|| {
        linkat(
            kalita_fd,
            &tmp_name,
            kalita_fd,
            GITIGNORE_FILE,
            AtFlags::empty(),
        )
    });
    let _ = retry_on_intr(|| unlinkat(kalita_fd, &tmp_name, AtFlags::empty()));

    match link_res {
        Ok(()) => {
            retry_on_intr(|| fsync(kalita_fd)).map_err(io::Error::from)?;
            Ok(())
        }
        Err(Errno::EXIST) => {
            if verify_existing_gitignore_0600(kalita_fd)? {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "'.kalita/.gitignore' vanished during verification",
                ))
            }
        }
        Err(err) => Err(err.into()),
    }
}

/// Probe an existing `.gitignore` under `kalita_fd` without following symlinks.
///
/// Returns `Ok(true)` if `.gitignore` exists as a regular file (after tightening to `0600`),
/// `Ok(false)` if `.gitignore` does not exist (`ENOENT`), or `Err` on symlinks / non-regular files.
fn verify_existing_gitignore_0600(kalita_fd: BorrowedFd<'_>) -> io::Result<bool> {
    let fd = match retry_on_intr(|| {
        openat(
            kalita_fd,
            GITIGNORE_FILE,
            // O_NONBLOCK prevents blocking on FIFOs/devices before `fstat` verifies S_ISREG.
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(false),
        Err(Errno::LOOP) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink at '.kalita/.gitignore'",
            ));
        }
        Err(other) => return Err(other.into()),
    };
    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "'.kalita/.gitignore' is not a regular file",
        ));
    }
    retry_on_intr(|| fchmod(fd.as_fd(), Mode::from_raw_mode(0o600))).map_err(io::Error::from)?;
    Ok(true)
}

fn create_unique_gitignore_tmp_0600(kalita_fd: BorrowedFd<'_>) -> io::Result<(String, OwnedFd)> {
    let pid = std::process::id();
    let mode_0600 = Mode::from_raw_mode(0o600);

    for _ in 0..MAX_TMP_ATTEMPTS {
        let seq = GITIGNORE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(".gitignore.tmp.{pid}.{seq}");
        match retry_on_intr(|| {
            openat(
                kalita_fd,
                &name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode_0600,
            )
        }) {
            Ok(fd) => {
                if let Err(err) = retry_on_intr(|| fchmod(fd.as_fd(), mode_0600)) {
                    drop(fd);
                    let _ = retry_on_intr(|| unlinkat(kalita_fd, &name, AtFlags::empty()));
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
        "failed to allocate unique temporary .gitignore file",
    ))
}

/// Check without following symlinks whether `name` under `parent` is a symlink.
///
/// Linux returns `ENOTDIR` rather than `ELOOP` when `openat` combines
/// `O_DIRECTORY | O_NOFOLLOW` on a symlink; callers use this helper on `ENOTDIR`
/// to report symlinks accurately across Linux and macOS.
pub(crate) fn is_symlink_at<P: Arg + Copy>(parent: BorrowedFd<'_>, name: P) -> bool {
    retry_on_intr(|| statat(parent, name, AtFlags::SYMLINK_NOFOLLOW))
        .is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Symlink)
}

pub(crate) fn open_project_root(project_root: &Path) -> io::Result<OwnedFd> {
    retry_on_intr(|| {
        openat(
            CWD,
            project_root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(io::Error::from)
}

pub(crate) fn open_child_dir_nofollow(parent: BorrowedFd<'_>, name: &str) -> io::Result<OwnedFd> {
    let fd = retry_on_intr(|| {
        openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(|err| match err {
        Errno::LOOP => io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to follow symlink at session component '{name}'"),
        ),
        Errno::NOTDIR if is_symlink_at(parent, name) => io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to follow symlink at session component '{name}'"),
        ),
        Errno::NOTDIR => io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("session component '{name}' is not a directory"),
        ),
        other => other.into(),
    })?;

    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("session component '{name}' is not a directory"),
        ));
    }
    Ok(fd)
}

pub(crate) fn ensure_child_dir_0700(parent: BorrowedFd<'_>, name: &str) -> io::Result<OwnedFd> {
    let mode_0700 = Mode::from_raw_mode(0o700);
    let created = match retry_on_intr(|| mkdirat(parent, name, mode_0700)) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(err) => return Err(err.into()),
    };

    let fd = open_child_dir_nofollow(parent, name)?;

    // Explicitly apply 0700 on the opened FD so permissions hold regardless of process umask.
    retry_on_intr(|| fchmod(fd.as_fd(), mode_0700)).map_err(io::Error::from)?;
    if created {
        retry_on_intr(|| fsync(parent)).map_err(io::Error::from)?;
    }
    Ok(fd)
}
