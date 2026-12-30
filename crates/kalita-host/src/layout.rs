/*!
 * Per-session execution directory layout under `<project>/.kalita/sessions/<id>/`
 * with strict session-ID validation, symlink rejection, and explicit `0700`/`0600`
 * permission enforcement independent of process `umask`.
 */
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{CWD, FileType, Mode, OFlags, fchmod, fstat, mkdirat, openat},
    io::{Errno, retry_on_intr},
};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

const MAX_SESSION_ID_BYTES: usize = 128;
const MAX_OUT_FILE_BYTES: usize = 255;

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
    /// refusing symlinks on every session directory component and enforcing mode `0700`.
    pub fn prepare(project_root: impl AsRef<Path>, session_id: &str) -> io::Result<Self> {
        validate_session_id(session_id)?;
        let project_root = std::path::absolute(project_root.as_ref())?;
        let root_fd = open_project_root(&project_root)?;
        let kalita_fd = ensure_child_dir_0700(root_fd.as_fd(), ".kalita")?;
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
}

fn validate_out_file_name(rel_path: &str) -> io::Result<&str> {
    let name = rel_path.strip_prefix("out/").unwrap_or(rel_path);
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

fn open_project_root(project_root: &Path) -> io::Result<OwnedFd> {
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

fn ensure_child_dir_0700(parent: BorrowedFd<'_>, name: &str) -> io::Result<OwnedFd> {
    let mode_0700 = Mode::from_raw_mode(0o700);
    match mkdirat(parent, name, mode_0700) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(err) => return Err(err.into()),
    }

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
        other => other.into(),
    })?;

    let stat = fstat(fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("session component '{name}' is not a directory"),
        ));
    }

    // Explicitly apply 0700 on the opened FD so permissions hold regardless of process umask.
    retry_on_intr(|| fchmod(fd.as_fd(), mode_0700)).map_err(io::Error::from)?;
    Ok(fd)
}
