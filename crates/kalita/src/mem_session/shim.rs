/*!
 * FD-pinned `O_NOFOLLOW` installation of the per-session
 * `<session_home>/.local/bin/kalita-mem` symlink pointing to the running
 * `kalita` binary.
 */
use kalita_host::SessionLayout;
use rustix::{
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{
        AtFlags, CWD, FileType, Mode, OFlags, fchmod, fstat, fsync, mkdirat, openat, statat,
        symlinkat, unlinkat,
    },
    io::{Errno, retry_on_intr},
};
use std::{env, io, path::PathBuf};

/// Create `<session_home>/.local/bin` (`0700`, FD-pinned `O_NOFOLLOW`) and
/// symlink `kalita-mem -> current_exe()`, safely replacing an existing symlink
/// while refusing non-symlink files.
pub(crate) fn install_kalita_mem_shim(layout: &SessionLayout) -> Result<PathBuf, String> {
    let exe = env::current_exe()
        .map_err(|err| format!("failed to locate current kalita binary: {err}"))?;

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
            retry_on_intr(|| unlinkat(bin_fd.as_fd(), "kalita-mem", AtFlags::empty())).map_err(
                |err| {
                    format!(
                        "failed to replace existing kalita-mem symlink: {}",
                        io::Error::from(err)
                    )
                },
            )?;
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

    retry_on_intr(|| symlinkat(&exe, bin_fd.as_fd(), "kalita-mem")).map_err(|err| {
        format!(
            "failed to create kalita-mem symlink: {}",
            io::Error::from(err)
        )
    })?;
    retry_on_intr(|| fsync(bin_fd.as_fd()))
        .map_err(|err| format!("failed to fsync shim directory: {}", io::Error::from(err)))?;

    Ok(layout.home_dir().join(".local").join("bin"))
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
    use std::{error::Error, fs, os::unix::fs::symlink};
    use tempfile::TempDir;

    #[test]
    fn install_shim_replaces_symlink_and_refuses_regular_file() -> Result<(), Box<dyn Error>> {
        let dir = TempDir::new()?;
        let layout = SessionLayout::prepare(dir.path(), "shim_s1")?;

        let bin_dir = install_kalita_mem_shim(&layout)?;
        let shim = bin_dir.join("kalita-mem");
        assert!(fs::symlink_metadata(&shim)?.file_type().is_symlink());

        // Replacing an existing symlink succeeds.
        fs::remove_file(&shim)?;
        symlink("/nonexistent/old-target", &shim)?;
        let _ = install_kalita_mem_shim(&layout)?;
        assert_eq!(fs::read_link(&shim)?, env::current_exe()?);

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
