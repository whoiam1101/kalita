/*!
 * Cross-platform, symlink-safe inspection of `<project_root>/.kalita` using
 * `openat(O_DIRECTORY | O_NOFOLLOW)`, `rustix::fs::Dir::read_from`, and
 * `statat(AT_SYMLINK_NOFOLLOW)`, with bounded entry retention and terminal
 * escape sanitization for untrusted filenames.
 */
use super::{TrustError, UnfamiliarKalita};
use crate::layout::{is_symlink_at, open_project_root};
use rustix::{
    fd::AsFd,
    fs::{AtFlags, Dir, FileType, Mode, OFlags, fstat, openat, statat},
    io::{Errno, retry_on_intr},
};
use std::{collections::BTreeSet, fs, io, path::Path};

/// Maximum number of entries retained per list (`other_entries` / `symlinks`) when
/// inspecting an unfamiliar `.kalita/` directory.
pub const MAX_INSPECTED_ENTRIES: usize = 64;

const MAX_DIR_SCAN_ENTRIES: usize = 4096;
const DOT_KALITA_DIR: &str = ".kalita";

/// Inspect `<project_root>/.kalita` without following symlinks on `.kalita` or any
/// direct child entry.
///
/// Returns `Ok(None)` when `.kalita` does not exist. Rejects a symlinked or
/// non-directory `.kalita` with [`TrustError::Symlink`] or [`TrustError::NotDirectory`].
pub fn inspect_project_kalita(
    project_root: impl AsRef<Path>,
) -> Result<Option<UnfamiliarKalita>, TrustError> {
    let canonical = fs::canonicalize(project_root.as_ref())?;
    inspect_canonical_kalita(&canonical)
}

pub(super) fn inspect_canonical_kalita(
    canonical_root: &Path,
) -> Result<Option<UnfamiliarKalita>, TrustError> {
    let root_fd = open_project_root(canonical_root)?;
    let kalita_path = canonical_root.join(DOT_KALITA_DIR);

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
        Err(Errno::LOOP) => return Err(TrustError::Symlink { path: kalita_path }),
        Err(Errno::NOTDIR) => {
            if is_symlink_at(root_fd.as_fd(), DOT_KALITA_DIR) {
                return Err(TrustError::Symlink { path: kalita_path });
            }
            return Err(TrustError::NotDirectory { path: kalita_path });
        }
        Err(other) => return Err(TrustError::Io(other.into())),
    };

    let stat = fstat(kalita_fd.as_fd()).map_err(io::Error::from)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(TrustError::NotDirectory { path: kalita_path });
    }

    let mut info = UnfamiliarKalita {
        project_root: canonical_root.to_path_buf(),
        ..UnfamiliarKalita::default()
    };

    let dir = retry_on_intr(|| Dir::read_from(kalita_fd.as_fd())).map_err(io::Error::from)?;
    let mut scanned: usize = 0;
    let mut scan_truncated = false;

    for entry_res in dir {
        let entry = entry_res.map_err(io::Error::from)?;
        let c_name = entry.file_name();
        if c_name.to_bytes() == b"." || c_name.to_bytes() == b".." {
            continue;
        }
        if scanned >= MAX_DIR_SCAN_ENTRIES {
            scan_truncated = true;
            info.truncated_entries = info.truncated_entries.saturating_add(1);
            continue;
        }
        scanned += 1;

        let child_stat =
            match retry_on_intr(|| statat(kalita_fd.as_fd(), c_name, AtFlags::SYMLINK_NOFOLLOW)) {
                Ok(st) => st,
                Err(Errno::NOENT) => continue,
                Err(err) => return Err(TrustError::Io(err.into())),
            };
        let name = c_name.to_string_lossy().into_owned();
        if FileType::from_raw_mode(child_stat.st_mode) == FileType::Symlink {
            info.symlinks.push(name.clone());
        }
        match name.as_str() {
            "config.toml" => info.has_config = true,
            "memory" => info.has_memory = true,
            "sessions" => info.has_sessions = true,
            "teams" => info.has_teams = true,
            _ => info.other_entries.push(name),
        }
    }

    if scan_truncated {
        // Ensure flooding `.kalita/` past `MAX_DIR_SCAN_ENTRIES` cannot hide sensitive entries.
        for well_known in ["config.toml", "memory", "sessions", "teams"] {
            if let Ok(st) =
                retry_on_intr(|| statat(kalita_fd.as_fd(), well_known, AtFlags::SYMLINK_NOFOLLOW))
            {
                if FileType::from_raw_mode(st.st_mode) == FileType::Symlink
                    && !info.symlinks.iter().any(|s| s == well_known)
                {
                    info.symlinks.push(well_known.to_owned());
                }
                match well_known {
                    "config.toml" => info.has_config = true,
                    "memory" => info.has_memory = true,
                    "sessions" => info.has_sessions = true,
                    "teams" => info.has_teams = true,
                    _ => {}
                }
            }
        }
    }

    finalize_inspected_entries(&mut info);
    Ok(Some(info))
}

fn finalize_inspected_entries(info: &mut UnfamiliarKalita) {
    info.other_entries.sort();
    info.symlinks.sort();
    let omitted_other = info
        .other_entries
        .get(MAX_INSPECTED_ENTRIES..)
        .unwrap_or_default();
    let omitted_symlinks = info
        .symlinks
        .get(MAX_INSPECTED_ENTRIES..)
        .unwrap_or_default();
    if !omitted_other.is_empty() || !omitted_symlinks.is_empty() {
        let unique_omitted: BTreeSet<&str> = omitted_other
            .iter()
            .chain(omitted_symlinks.iter())
            .map(String::as_str)
            .collect();
        info.truncated_entries = info.truncated_entries.saturating_add(unique_omitted.len());
        info.other_entries.truncate(MAX_INSPECTED_ENTRIES);
        info.symlinks.truncate(MAX_INSPECTED_ENTRIES);
    }
}

/// Escape C0, DEL, C1, and Unicode bidi control characters before rendering untrusted
/// repository paths or `.kalita/` filenames in terminal prompts or error messages.
pub(super) fn sanitize_for_terminal(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let code = ch as u32;
        let is_control = code < 0x20
            || code == 0x7f
            || (0x80..=0x9f).contains(&code)
            || matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            );
        if is_control {
            for escaped in ch.escape_unicode() {
                out.push(escaped);
            }
        } else {
            out.push(ch);
        }
    }
    out
}
