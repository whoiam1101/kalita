/*!
 * Symlink-safe session directory pre-checks, atomic `.kalita/` and
 * `.kalita/sessions/<id>/` creation, and collision-checked unique ASCII
 * session ID generation.
 */
use kalita_host::{ensure_kalita_gitignore, validate_session_id};
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{
        AtFlags, CWD, FileType, Mode, OFlags, fchmod, fstat, fsync, mkdirat, openat, statat,
        unlinkat,
    },
    io::{Errno, retry_on_intr},
};
use std::{
    env, fs, io,
    path::{self, Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve `--cwd` or the current working directory into an absolute existing directory.
pub fn resolve_project_root(cwd: Option<&Path>) -> Result<PathBuf, String> {
    let raw = match cwd {
        Some(dir) => dir.to_path_buf(),
        None => env::current_dir()
            .map_err(|err| format!("failed to determine current directory: {err}"))?,
    };
    let abs = path::absolute(&raw)
        .map_err(|err| format!("failed to resolve project directory: {err}"))?;
    let meta = fs::metadata(&abs).map_err(|err| {
        format!(
            "project directory '{}' is not accessible: {err}",
            abs.display()
        )
    })?;
    if !meta.is_dir() {
        return Err(format!(
            "project path '{}' is not a directory",
            abs.display()
        ));
    }
    Ok(abs)
}

/// Result of exclusively creating `.kalita/` in a project initially observed as fresh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreshKalitaOutcome {
    /// This process exclusively created `.kalita/` with mode `0700`.
    Created,
    /// Another process created `.kalita/` before us; caller must re-run trust gating.
    AlreadyExists,
}

/// Exclusively create `<project_root>/.kalita/` with mode `0700` without adopting
/// a concurrently created directory.
pub fn create_fresh_kalita_dir(project_root: &Path) -> Result<FreshKalitaOutcome, String> {
    let root_fd = open_dir(CWD, project_root, "project root")?;
    let mode_0700 = Mode::from_raw_mode(0o700);
    match retry_on_intr(|| mkdirat(root_fd.as_fd(), ".kalita", mode_0700)) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Ok(FreshKalitaOutcome::AlreadyExists),
        Err(err) => {
            return Err(format!(
                "failed to create '.kalita': {}",
                io::Error::from(err)
            ));
        }
    }
    let kalita_fd = open_child_dir(root_fd.as_fd(), ".kalita", ".kalita")?;
    retry_on_intr(|| fchmod(kalita_fd.as_fd(), mode_0700))
        .map_err(|err| format!("failed to chmod '.kalita': {}", io::Error::from(err)))?;
    retry_on_intr(|| fsync(root_fd.as_fd()))
        .map_err(|err| format!("failed to fsync project root: {}", io::Error::from(err)))?;
    Ok(FreshKalitaOutcome::Created)
}

/// Best-effort removal of an empty `<project_root>/.kalita` directory created
/// during startup if persisting repository trust fails immediately afterward.
pub fn remove_empty_kalita_dir(project_root: &Path) {
    if let Ok(root_fd) = open_dir(CWD, project_root, "project root") {
        let _ = retry_on_intr(|| unlinkat(root_fd.as_fd(), ".kalita", AtFlags::REMOVEDIR));
    }
}

/// Verify without following symlinks that `<project_root>/.kalita/sessions/<id>/journal.jsonl`
/// exists as a regular file, failing cleanly without creating any directories if absent.
pub fn ensure_resume_session_exists(project_root: &Path, id: &str) -> Result<(), String> {
    validate_session_id(id).map_err(|err| format!("invalid session id: {err}"))?;
    let root_fd = open_dir(CWD, project_root, "project root")?;
    let Some(kalita_fd) = open_child_dir_opt(root_fd.as_fd(), ".kalita", ".kalita")? else {
        return Err(format!("session '{id}' does not exist"));
    };
    let Some(sessions_fd) = open_child_dir_opt(kalita_fd.as_fd(), "sessions", ".kalita/sessions")?
    else {
        return Err(format!("session '{id}' does not exist"));
    };
    let label = format!(".kalita/sessions/{id}");
    let Some(leaf_fd) = open_child_dir_opt(sessions_fd.as_fd(), id, &label)? else {
        return Err(format!("session '{id}' does not exist"));
    };
    let journal_label = format!("{label}/journal.jsonl");
    if probe_regular_file(leaf_fd.as_fd(), "journal.jsonl", &journal_label)? {
        Ok(())
    } else {
        Err(format!("session '{id}' does not exist"))
    }
}

/// Atomically create a brand-new `<project_root>/.kalita/sessions/<id>/` directory,
/// rejecting any pre-existing entry (dir, partial session, file, or symlink).
pub fn reserve_new_session_dir(project_root: &Path, id: &str) -> Result<(), String> {
    validate_session_id(id).map_err(|err| format!("invalid session id: {err}"))?;
    let sessions_fd = ensure_sessions_parent(project_root)?;
    match try_create_session_leaf(sessions_fd.as_fd(), id)? {
        CreateLeaf::Created => Ok(()),
        CreateLeaf::Exists => {
            if is_symlink(sessions_fd.as_fd(), id) {
                Err(format!(
                    "refusing to follow symlink at '.kalita/sessions/{id}'"
                ))
            } else {
                Err(format!(
                    "session '{id}' already exists (use --resume to continue it)"
                ))
            }
        }
    }
}

/// Atomically reserve a collision-free generated ASCII session ID (`[A-Za-z0-9_-]+`)
/// by creating `.kalita/sessions/<id>/` via `mkdirat` and skipping any existing entry.
pub fn reserve_generated_session_dir(project_root: &Path) -> Result<String, String> {
    let sessions_fd = ensure_sessions_parent(project_root)?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let pid = process::id();
    for attempt in 0..1024u64 {
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = if attempt == 0 && seq == 0 {
            format!("s_{millis}_{pid}")
        } else {
            format!("s_{millis}_{pid}_{seq}")
        };
        if try_create_session_leaf(sessions_fd.as_fd(), &candidate)? == CreateLeaf::Created {
            return Ok(candidate);
        }
    }
    Err("failed to allocate a unique session id".to_owned())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CreateLeaf {
    Created,
    Exists,
}

fn ensure_sessions_parent(project_root: &Path) -> Result<OwnedFd, String> {
    ensure_kalita_gitignore(project_root)
        .map_err(|err| format!("failed to prepare '.kalita': {err}"))?;
    let root_fd = open_dir(CWD, project_root, "project root")?;
    let kalita_fd = open_child_dir(root_fd.as_fd(), ".kalita", ".kalita")?;
    ensure_child_dir(kalita_fd.as_fd(), "sessions", ".kalita/sessions")
}

fn try_create_session_leaf(sessions_fd: BorrowedFd<'_>, id: &str) -> Result<CreateLeaf, String> {
    let mode_0700 = Mode::from_raw_mode(0o700);
    match retry_on_intr(|| mkdirat(sessions_fd, id, mode_0700)) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Ok(CreateLeaf::Exists),
        Err(err) => {
            return Err(format!(
                "failed to create '.kalita/sessions/{id}': {}",
                io::Error::from(err)
            ));
        }
    }
    let label = format!(".kalita/sessions/{id}");
    let leaf_fd = open_child_dir(sessions_fd, id, &label)?;
    retry_on_intr(|| fchmod(leaf_fd.as_fd(), mode_0700))
        .map_err(|err| format!("failed to chmod '{label}': {}", io::Error::from(err)))?;
    retry_on_intr(|| fsync(sessions_fd)).map_err(|err| {
        format!(
            "failed to fsync '.kalita/sessions': {}",
            io::Error::from(err)
        )
    })?;
    Ok(CreateLeaf::Created)
}

fn ensure_child_dir(parent: BorrowedFd<'_>, name: &str, label: &str) -> Result<OwnedFd, String> {
    let mode_0700 = Mode::from_raw_mode(0o700);
    let created = match retry_on_intr(|| mkdirat(parent, name, mode_0700)) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(err) => {
            return Err(format!(
                "failed to create '{label}': {}",
                io::Error::from(err)
            ));
        }
    };
    let fd = open_child_dir(parent, name, label)?;
    retry_on_intr(|| fchmod(fd.as_fd(), mode_0700))
        .map_err(|err| format!("failed to chmod '{label}': {}", io::Error::from(err)))?;
    if created {
        retry_on_intr(|| fsync(parent)).map_err(|err| {
            format!(
                "failed to fsync parent of '{label}': {}",
                io::Error::from(err)
            )
        })?;
    }
    Ok(fd)
}

fn open_dir(parent: BorrowedFd<'_>, path: &Path, label: &str) -> Result<OwnedFd, String> {
    retry_on_intr(|| {
        openat(
            parent,
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(|err| format!("failed to open {label}: {}", io::Error::from(err)))
}

fn open_child_dir(parent: BorrowedFd<'_>, name: &str, label: &str) -> Result<OwnedFd, String> {
    open_child_dir_opt(parent, name, label)?
        .ok_or_else(|| format!("expected directory at '{label}'"))
}

fn open_child_dir_opt(
    parent: BorrowedFd<'_>,
    name: &str,
    label: &str,
) -> Result<Option<OwnedFd>, String> {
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
        Err(Errno::LOOP) => return Err(format!("refusing to follow symlink at '{label}'")),
        Err(Errno::NOTDIR) => {
            if is_symlink(parent, name) {
                return Err(format!("refusing to follow symlink at '{label}'"));
            }
            return Err(format!("expected directory at '{label}'"));
        }
        Err(other) => {
            return Err(format!(
                "failed to open '{label}': {}",
                io::Error::from(other)
            ));
        }
    };
    let stat = fstat(fd.as_fd())
        .map_err(|err| format!("failed to stat '{label}': {}", io::Error::from(err)))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(format!("expected directory at '{label}'"));
    }
    Ok(Some(fd))
}

fn probe_regular_file(parent: BorrowedFd<'_>, name: &str, label: &str) -> Result<bool, String> {
    let fd = match retry_on_intr(|| {
        openat(
            parent,
            name,
            // O_NONBLOCK prevents blocking on FIFOs/devices before `fstat` verifies S_ISREG.
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(false),
        Err(Errno::LOOP) => return Err(format!("refusing to follow symlink at '{label}'")),
        Err(other) => {
            return Err(format!(
                "failed to open '{label}': {}",
                io::Error::from(other)
            ));
        }
    };
    let stat = fstat(fd.as_fd())
        .map_err(|err| format!("failed to stat '{label}': {}", io::Error::from(err)))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(format!("'{label}' is not a regular file"));
    }
    Ok(true)
}

fn is_symlink(parent: BorrowedFd<'_>, name: &str) -> bool {
    retry_on_intr(|| statat(parent, name, AtFlags::SYMLINK_NOFOLLOW))
        .is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Symlink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{error::Error, fs, os::unix::fs::symlink};
    use tempfile::TempDir;

    #[test]
    fn resume_rejects_symlinks_and_non_regular_journal() -> Result<(), Box<dyn Error>> {
        let outside = TempDir::new()?;

        // Symlinked .kalita
        let d1 = TempDir::new()?;
        symlink(outside.path(), d1.path().join(".kalita"))?;
        let e1 = ensure_resume_session_exists(d1.path(), "s1")
            .err()
            .ok_or("expected symlink error")?;
        assert!(e1.contains("symlink"), "{e1}");

        // Symlinked .kalita/sessions
        let d2 = TempDir::new()?;
        fs::create_dir_all(d2.path().join(".kalita"))?;
        symlink(outside.path(), d2.path().join(".kalita/sessions"))?;
        let e2 = ensure_resume_session_exists(d2.path(), "s1")
            .err()
            .ok_or("expected symlink error")?;
        assert!(e2.contains("symlink"), "{e2}");

        // Symlinked .kalita/sessions/<id>
        let d3 = TempDir::new()?;
        fs::create_dir_all(d3.path().join(".kalita/sessions"))?;
        symlink(outside.path(), d3.path().join(".kalita/sessions/s1"))?;
        let e3 = ensure_resume_session_exists(d3.path(), "s1")
            .err()
            .ok_or("expected symlink error")?;
        assert!(e3.contains("symlink"), "{e3}");

        // Symlinked journal.jsonl
        let d4 = TempDir::new()?;
        fs::create_dir_all(d4.path().join(".kalita/sessions/s1"))?;
        let target_file = outside.path().join("real.jsonl");
        fs::write(&target_file, b"")?;
        symlink(
            &target_file,
            d4.path().join(".kalita/sessions/s1/journal.jsonl"),
        )?;
        let e4 = ensure_resume_session_exists(d4.path(), "s1")
            .err()
            .ok_or("expected symlink error")?;
        assert!(e4.contains("symlink"), "{e4}");

        // Directory at journal.jsonl
        let d5 = TempDir::new()?;
        fs::create_dir_all(d5.path().join(".kalita/sessions/s1/journal.jsonl"))?;
        let e5 = ensure_resume_session_exists(d5.path(), "s1")
            .err()
            .ok_or("expected non-regular error")?;
        assert!(e5.contains("not a regular file"), "{e5}");

        // FIFO at journal.jsonl must fail without blocking
        let d6 = TempDir::new()?;
        fs::create_dir_all(d6.path().join(".kalita/sessions/s1"))?;
        let fifo_path = d6.path().join(".kalita/sessions/s1/journal.jsonl");
        let mkfifo_status = process::Command::new("mkfifo")
            .arg("-m")
            .arg("600")
            .arg(&fifo_path)
            .status()?;
        assert!(mkfifo_status.success(), "mkfifo failed: {mkfifo_status}");
        let e6 = ensure_resume_session_exists(d6.path(), "s1")
            .err()
            .ok_or("expected fifo error")?;
        assert!(e6.contains("not a regular file"), "{e6}");
        Ok(())
    }

    #[test]
    fn reserve_new_session_rejects_partial_dir_without_journal() -> Result<(), Box<dyn Error>> {
        let dir = TempDir::new()?;
        fs::create_dir_all(dir.path().join(".kalita/sessions/partial/work"))?;
        let err = reserve_new_session_dir(dir.path(), "partial")
            .err()
            .ok_or("expected existing error")?;
        assert!(err.contains("already exists"), "{err}");

        reserve_new_session_dir(dir.path(), "brand_new")?;
        assert!(dir.path().join(".kalita/sessions/brand_new").is_dir());
        assert!(reserve_new_session_dir(dir.path(), "brand_new").is_err());
        Ok(())
    }

    #[test]
    fn create_fresh_kalita_dir_reports_created_then_exists() -> Result<(), Box<dyn Error>> {
        let dir = TempDir::new()?;
        assert_eq!(
            create_fresh_kalita_dir(dir.path())?,
            FreshKalitaOutcome::Created
        );
        assert_eq!(
            create_fresh_kalita_dir(dir.path())?,
            FreshKalitaOutcome::AlreadyExists
        );
        Ok(())
    }

    #[test]
    fn remove_empty_kalita_dir_removes_empty_and_preserves_non_empty() -> Result<(), Box<dyn Error>>
    {
        let dir = TempDir::new()?;
        assert_eq!(
            create_fresh_kalita_dir(dir.path())?,
            FreshKalitaOutcome::Created
        );
        assert!(dir.path().join(".kalita").is_dir());
        remove_empty_kalita_dir(dir.path());
        assert!(!dir.path().join(".kalita").exists());

        assert_eq!(
            create_fresh_kalita_dir(dir.path())?,
            FreshKalitaOutcome::Created
        );
        fs::write(dir.path().join(".kalita/keep.txt"), b"keep")?;
        remove_empty_kalita_dir(dir.path());
        assert!(dir.path().join(".kalita/keep.txt").exists());
        Ok(())
    }
}
