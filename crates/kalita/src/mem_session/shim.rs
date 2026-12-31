/*!
 * FD-pinned `O_NOFOLLOW` installation of the per-session
 * `<session_home>/.local/bin/kalita-mem` symlink pointing to the running
 * `kalita` binary.
 */
use kalita_host::SessionLayout;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{
        AtFlags, CWD, FileType, Mode, OFlags, fchmod, fstat, fsync, mkdirat, openat, readlinkat,
        renameat, statat, symlinkat, unlinkat,
    },
    io::{Errno, retry_on_intr},
};
use std::{
    env, io,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_TMP_SHIM_ATTEMPTS: usize = 256;
static TMP_SHIM_SEQ: AtomicU64 = AtomicU64::new(0);

/// Create `<session_home>/.local/bin` (`0700`, FD-pinned `O_NOFOLLOW`) and
/// atomically install symlink `kalita-mem -> current_exe()`, leaving an
/// already-matching symlink untouched while refusing non-symlink files.
pub(crate) fn install_kalita_mem_shim(layout: &SessionLayout) -> Result<PathBuf, String> {
    let exe = env::current_exe()
        .map_err(|err| format!("failed to locate current kalita binary: {err}"))?;
    let bin_dir = layout.home_dir().join(".local").join("bin");

    let root_fd = retry_on_intr(|| {
        openat(
            CWD,
            layout.project_root(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(|err| format!("failed to open project root: {}", io::Error::from(err)))?;

    let kalita_fd = open_child_dir_nofollow(root_fd.as_fd(), ".kalita", ".kalita")?;
    let sessions_fd = open_child_dir_nofollow(kalita_fd.as_fd(), "sessions", ".kalita/sessions")?;
    let sess_label = format!(".kalita/sessions/{}", layout.session_id());
    let leaf_fd = open_child_dir_nofollow(sessions_fd.as_fd(), layout.session_id(), &sess_label)?;
    let home_fd = open_child_dir_nofollow(leaf_fd.as_fd(), "home", &format!("{sess_label}/home"))?;

    let local_fd = ensure_child_dir_0700(home_fd.as_fd(), ".local", "home/.local")?;
    let bin_fd = ensure_child_dir_0700(local_fd.as_fd(), "bin", "home/.local/bin")?;

    match retry_on_intr(|| statat(bin_fd.as_fd(), "kalita-mem", AtFlags::SYMLINK_NOFOLLOW)) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::Symlink => {
            let existing = retry_on_intr(|| readlinkat(bin_fd.as_fd(), "kalita-mem", Vec::new()))
                .map_err(|err| {
                format!(
                    "failed to read existing kalita-mem symlink: {}",
                    io::Error::from(err)
                )
            })?;
            if existing.as_bytes() == exe.as_os_str().as_bytes() {
                return Ok(bin_dir);
            }
        }
        Ok(_) => {
            return Err(
                "refusing to replace non-symlink file at '<session_home>/.local/bin/kalita-mem'"
                    .to_owned(),
            );
        }
        Err(Errno::NOENT) => {}
        Err(err) => {
            return Err(format!(
                "failed to stat kalita-mem shim: {}",
                io::Error::from(err)
            ));
        }
    }

    let tmp_name = create_unique_tmp_symlink(bin_fd.as_fd(), &exe)?;
    if let Err(err) =
        retry_on_intr(|| renameat(bin_fd.as_fd(), &tmp_name, bin_fd.as_fd(), "kalita-mem"))
    {
        let _ = retry_on_intr(|| unlinkat(bin_fd.as_fd(), &tmp_name, AtFlags::empty()));
        return Err(format!(
            "failed to replace kalita-mem symlink: {}",
            io::Error::from(err)
        ));
    }
    retry_on_intr(|| fsync(bin_fd.as_fd()))
        .map_err(|err| format!("failed to fsync shim directory: {}", io::Error::from(err)))?;

    Ok(bin_dir)
}

fn create_unique_tmp_symlink(
    bin_fd: BorrowedFd<'_>,
    exe: &std::path::Path,
) -> Result<String, String> {
    let pid = std::process::id();
    for _ in 0..MAX_TMP_SHIM_ATTEMPTS {
        let seq = TMP_SHIM_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".kalita-mem.tmp.{pid}.{seq}");
        match retry_on_intr(|| symlinkat(exe, bin_fd, &tmp_name)) {
            Ok(()) => return Ok(tmp_name),
            Err(Errno::EXIST) => {}
            Err(err) => {
                return Err(format!(
                    "failed to create temporary kalita-mem symlink: {}",
                    io::Error::from(err)
                ));
            }
        }
    }
    Err("failed to allocate unique temporary kalita-mem symlink".to_owned())
}

fn open_child_dir_nofollow(
    parent: BorrowedFd<'_>,
    name: &str,
    label: &str,
) -> Result<OwnedFd, String> {
    let fd = retry_on_intr(|| {
        openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(|err| match err {
        Errno::LOOP => format!("refusing to follow symlink at '{label}'"),
        Errno::NOTDIR => {
            let is_sym = retry_on_intr(|| statat(parent, name, AtFlags::SYMLINK_NOFOLLOW))
                .is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Symlink);
            if is_sym {
                format!("refusing to follow symlink at '{label}'")
            } else {
                format!("expected directory at '{label}'")
            }
        }
        other => format!("failed to open '{label}': {}", io::Error::from(other)),
    })?;
    let st = fstat(fd.as_fd())
        .map_err(|err| format!("failed to stat '{label}': {}", io::Error::from(err)))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return Err(format!("expected directory at '{label}'"));
    }
    Ok(fd)
}

fn ensure_child_dir_0700(
    parent: BorrowedFd<'_>,
    name: &str,
    label: &str,
) -> Result<OwnedFd, String> {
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
    let fd = open_child_dir_nofollow(parent, name, label)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        error::Error,
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };
    use tempfile::TempDir;

    #[test]
    fn install_shim_replaces_symlink_and_refuses_regular_file() -> Result<(), Box<dyn Error>> {
        let dir = TempDir::new()?;
        let layout = SessionLayout::prepare(dir.path(), "shim_s1")?;

        let bin_dir = install_kalita_mem_shim(&layout)?;
        let shim = bin_dir.join("kalita-mem");
        let meta1 = fs::symlink_metadata(&shim)?;
        assert!(meta1.file_type().is_symlink());

        // Re-running when already pointing to `current_exe()` is a no-op (same inode).
        let _ = install_kalita_mem_shim(&layout)?;
        let meta2 = fs::symlink_metadata(&shim)?;
        assert_eq!((meta1.dev(), meta1.ino()), (meta2.dev(), meta2.ino()));

        // Atomically replacing a stale symlink updates the target without leaving temp files.
        fs::remove_file(&shim)?;
        symlink("/nonexistent/old-target", &shim)?;
        let _ = install_kalita_mem_shim(&layout)?;
        assert_eq!(fs::read_link(&shim)?, env::current_exe()?);
        let entries: Vec<_> = fs::read_dir(&bin_dir)?.collect::<Result<_, _>>()?;
        assert_eq!(entries.len(), 1);

        // Replacing a regular file is refused.
        fs::remove_file(&shim)?;
        fs::write(&shim, b"not a symlink")?;
        let err = install_kalita_mem_shim(&layout)
            .err()
            .ok_or("expected non-symlink refusal")?;
        assert!(err.contains("non-symlink"), "{err}");
        Ok(())
    }
}
