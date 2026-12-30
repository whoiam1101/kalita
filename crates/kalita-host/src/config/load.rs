/*!
 * Symlink-safe, size-bounded TOML loading and XDG path resolution for user and
 * project configuration files.
 */
use super::{
    types::{ConfigError, ProjectConfig, UserConfig},
    validate::{validate_project_config, validate_user_config},
};
use crate::layout::{is_symlink_at, open_project_root};
use rustix::{
    fd::{AsFd, BorrowedFd},
    fs::{CWD, FileType, Mode, OFlags, fstat, openat},
    io::{Errno, retry_on_intr},
};
use std::{
    env,
    ffi::OsStr,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

/// Maximum size accepted when loading any config TOML file (1 MiB).
pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;

const KALITA_DIR: &str = "kalita";
const DOT_KALITA_DIR: &str = ".kalita";
const CONFIG_FILE: &str = "config.toml";

/// Resolve the default user config path from the process environment:
/// `$XDG_CONFIG_HOME/kalita/config.toml`, falling back to `$HOME/.config/kalita/config.toml`.
pub fn user_config_path() -> Result<PathBuf, ConfigError> {
    let xdg = env::var_os("XDG_CONFIG_HOME");
    let home = env::var_os("HOME");
    user_config_path_from(xdg.as_deref(), home.as_deref())
}

/// Pure path resolver for `$XDG_CONFIG_HOME/kalita/config.toml` with fallback to
/// `$HOME/.config/kalita/config.toml` per XDG Base Directory rules (ignoring empty or
/// relative `XDG_CONFIG_HOME`).
pub fn user_config_path_from(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, ConfigError> {
    if let Some(xdg) = xdg_config_home.filter(|v| !v.is_empty()) {
        let base = Path::new(xdg);
        if base.is_absolute() {
            return Ok(base.join(KALITA_DIR).join(CONFIG_FILE));
        }
    }
    if let Some(home_val) = home.filter(|v| !v.is_empty()) {
        let base = Path::new(home_val);
        if base.is_absolute() {
            return Ok(base.join(".config").join(KALITA_DIR).join(CONFIG_FILE));
        }
    }
    Err(ConfigError::MissingHomeDir)
}

/// Return `<project_root>/.kalita/config.toml`.
#[must_use]
pub fn project_config_path(project_root: impl AsRef<Path>) -> PathBuf {
    project_root.as_ref().join(DOT_KALITA_DIR).join(CONFIG_FILE)
}

/// Parse and validate a [`UserConfig`] from TOML text.
pub fn parse_user_config(toml_str: &str) -> Result<UserConfig, ConfigError> {
    let mut cfg: UserConfig = toml::from_str(toml_str).map_err(|err| ConfigError::Parse {
        path: None,
        message: err.to_string(),
    })?;
    validate_user_config(&cfg)?;
    // Normalize explicit `key_env = ""` to `None` so callers see one representation.
    for ep in cfg.endpoint.values_mut() {
        if ep.key_env.as_deref() == Some("") {
            ep.key_env = None;
        }
    }
    Ok(cfg)
}

/// Parse and validate a [`ProjectConfig`] from TOML text.
pub fn parse_project_config(toml_str: &str) -> Result<ProjectConfig, ConfigError> {
    let cfg: ProjectConfig = toml::from_str(toml_str).map_err(|err| ConfigError::Parse {
        path: None,
        message: err.to_string(),
    })?;
    validate_project_config(&cfg)?;
    Ok(cfg)
}

/// Load and validate a [`UserConfig`] from `path` using `openat` + `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`,
/// rejecting symlinked leaf directories/files, FIFOs/devices, and files exceeding [`MAX_CONFIG_BYTES`].
pub fn load_user_config(path: impl AsRef<Path>) -> Result<UserConfig, ConfigError> {
    let path = path.as_ref();
    let Some(file_name) = path.file_name() else {
        return Err(ConfigError::NotRegularFile {
            path: path.to_path_buf(),
        });
    };
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    let parent_fd = retry_on_intr(|| {
        openat(
            CWD,
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })
    .map_err(|err| match err {
        Errno::NOENT => ConfigError::NotFound {
            path: path.to_path_buf(),
        },
        Errno::LOOP => ConfigError::Symlink {
            path: parent.to_path_buf(),
        },
        Errno::NOTDIR => {
            if is_symlink_at(CWD, parent) {
                ConfigError::Symlink {
                    path: parent.to_path_buf(),
                }
            } else {
                ConfigError::NotDirectory {
                    path: parent.to_path_buf(),
                }
            }
        }
        other => ConfigError::Io(other.into()),
    })?;

    let Some(text) =
        read_regular_utf8_bounded(parent_fd.as_fd(), file_name, path, MAX_CONFIG_BYTES)?
    else {
        return Err(ConfigError::NotFound {
            path: path.to_path_buf(),
        });
    };

    parse_user_config(&text).map_err(|err| attach_parse_path(err, path))
}

/// Load and validate `<project_root>/.kalita/config.toml` if present, refusing symlinks on both
/// `.kalita/` and `config.toml`, non-regular files (FIFOs/devices/dirs), and oversized files.
///
/// Returns `Ok(None)` only when `.kalita/` or `.kalita/config.toml` does not exist.
pub fn load_project_config(
    project_root: impl AsRef<Path>,
) -> Result<Option<ProjectConfig>, ConfigError> {
    let root = project_root.as_ref();
    let root_fd = open_project_root(root)?;
    let kalita_path = root.join(DOT_KALITA_DIR);

    let kalita_fd = match retry_on_intr(|| {
        openat(
            root_fd.as_fd(),
            DOT_KALITA_DIR,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(ConfigError::Symlink { path: kalita_path }),
        Err(Errno::NOTDIR) => {
            if is_symlink_at(root_fd.as_fd(), DOT_KALITA_DIR) {
                return Err(ConfigError::Symlink { path: kalita_path });
            }
            return Err(ConfigError::NotDirectory { path: kalita_path });
        }
        Err(other) => return Err(ConfigError::Io(other.into())),
    };

    let cfg_path = kalita_path.join(CONFIG_FILE);
    let Some(text) = read_regular_utf8_bounded(
        kalita_fd.as_fd(),
        OsStr::new(CONFIG_FILE),
        &cfg_path,
        MAX_CONFIG_BYTES,
    )?
    else {
        return Ok(None);
    };

    let cfg = parse_project_config(&text).map_err(|err| attach_parse_path(err, &cfg_path))?;
    Ok(Some(cfg))
}

fn read_regular_utf8_bounded(
    dir_fd: BorrowedFd<'_>,
    file_name: &OsStr,
    display_path: &Path,
    max_bytes: usize,
) -> Result<Option<String>, ConfigError> {
    let fd = match retry_on_intr(|| {
        openat(
            dir_fd,
            file_name,
            // O_NONBLOCK prevents blocking on FIFOs/devices before `fstat` verifies S_ISREG.
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
    }) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => {
            return Err(ConfigError::Symlink {
                path: display_path.to_path_buf(),
            });
        }
        Err(other) => return Err(ConfigError::Io(other.into())),
    };

    let stat = fstat(fd.as_fd()).map_err(std::io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(ConfigError::NotRegularFile {
            path: display_path.to_path_buf(),
        });
    }
    if u64::try_from(stat.st_size).is_ok_and(|sz| sz > max_bytes as u64) {
        return Err(ConfigError::TooLarge {
            path: display_path.to_path_buf(),
            max_bytes,
        });
    }

    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    File::from(fd).take(limit).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(ConfigError::TooLarge {
            path: display_path.to_path_buf(),
            max_bytes,
        });
    }

    let text = String::from_utf8(buf).map_err(|err| ConfigError::Parse {
        path: Some(display_path.to_path_buf()),
        message: format!("invalid UTF-8: {err}"),
    })?;
    Ok(Some(text))
}

fn attach_parse_path(err: ConfigError, path: &Path) -> ConfigError {
    match err {
        ConfigError::Parse {
            path: None,
            message,
        } => ConfigError::Parse {
            path: Some(path.to_path_buf()),
            message,
        },
        other => other,
    }
}
