/*!
 * Integration tests for `kalita clean --memory` in `kalita_host::clean`:
 * separation of `--cache` vs `--memory` vs `--all`, preservation of
 * `config.toml` and `.gitignore`, `memory.lock` exclusive and shared `flock`
 * skipping, symlink and FIFO refusal, and `MAX_CLEAN_DEPTH` enforcement.
 */
use kalita_host::{CleanError, CleanOptions, CleanReport, MAX_CLEAN_DEPTH, clean_project};
use rustix::{
    fd::AsFd,
    fs::{FlockOperation, flock},
};
use std::{
    error::Error,
    fs::{self, OpenOptions},
    io,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn populate_memory_project(root: &Path) -> io::Result<()> {
    let dot = root.join(".kalita");
    fs::create_dir_all(dot.join("cache"))?;
    fs::write(dot.join("cache/memory.idx"), b"rebuildable-index")?;
    fs::create_dir_all(dot.join("memory/events"))?;
    fs::write(
        dot.join("memory/events/2026-12-31_01.jsonl"),
        b"{\"id\":\"n1\"}\n",
    )?;
    fs::write(dot.join("memory/snapshot.jsonl"), b"{\"snapshot\":true}\n")?;
    fs::write(dot.join("config.toml"), b"mode = \"auto\"\n")?;
    fs::write(dot.join(".gitignore"), b"*\n")?;
    Ok(())
}

#[test]
fn cache_only_removes_memory_idx_while_preserving_memory_events() -> TestResult {
    let dir = tempdir()?;
    populate_memory_project(dir.path())?;

    let report = clean_project(
        dir.path(),
        CleanOptions {
            cache: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        report,
        CleanReport {
            removed_cache: true,
            ..CleanReport::default()
        }
    );

    let dot = dir.path().join(".kalita");
    assert!(!dot.join("cache").exists());
    assert!(dot.join("memory/events/2026-12-31_01.jsonl").is_file());
    assert!(dot.join("memory/snapshot.jsonl").is_file());
    assert_eq!(
        fs::read_to_string(dot.join("config.toml"))?,
        "mode = \"auto\"\n"
    );
    assert_eq!(fs::read_to_string(dot.join(".gitignore"))?, "*\n");
    Ok(())
}

#[test]
fn memory_only_removes_memory_and_preserves_cache_config_and_gitignore() -> TestResult {
    let dir = tempdir()?;
    populate_memory_project(dir.path())?;

    let report = clean_project(
        dir.path(),
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        report,
        CleanReport {
            removed_memory: true,
            ..CleanReport::default()
        }
    );

    let dot = dir.path().join(".kalita");
    assert!(!dot.join("memory").exists());
    assert!(dot.join("cache/memory.idx").is_file());
    assert_eq!(
        fs::read_to_string(dot.join("config.toml"))?,
        "mode = \"auto\"\n"
    );
    assert_eq!(fs::read_to_string(dot.join(".gitignore"))?, "*\n");

    // Re-running when memory is already removed reports `removed_memory = false`.
    let second = clean_project(
        dir.path(),
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(second, CleanReport::default());
    Ok(())
}

#[test]
fn all_removes_cache_and_memory_while_preserving_config_and_gitignore() -> TestResult {
    let dir = tempdir()?;
    populate_memory_project(dir.path())?;

    let report = clean_project(
        dir.path(),
        CleanOptions {
            all: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        report,
        CleanReport {
            removed_cache: true,
            removed_memory: true,
            ..CleanReport::default()
        }
    );

    let dot = dir.path().join(".kalita");
    assert!(!dot.join("cache").exists());
    assert!(!dot.join("memory").exists());
    assert!(dot.join("config.toml").is_file());
    assert!(dot.join(".gitignore").is_file());
    Ok(())
}

#[test]
fn active_locked_memory_is_skipped_intact_until_lock_releases() -> TestResult {
    let dir = tempdir()?;
    populate_memory_project(dir.path())?;

    let lock_path = dir.path().join(".kalita/memory/memory.lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    flock(lock_file.as_fd(), FlockOperation::LockExclusive)?;

    let report = clean_project(
        dir.path(),
        CleanOptions {
            all: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        report,
        CleanReport {
            removed_cache: true,
            removed_memory: false,
            skipped_active_memory: true,
            ..CleanReport::default()
        }
    );

    // Cache was removed, but locked memory remains completely intact.
    let dot = dir.path().join(".kalita");
    assert!(!dot.join("cache").exists());
    assert!(dot.join("memory/events/2026-12-31_01.jsonl").is_file());
    assert!(dot.join("memory/snapshot.jsonl").is_file());

    // A shared reader flock also blocks destructive cleanup.
    flock(lock_file.as_fd(), FlockOperation::LockShared)?;
    let shared_report = clean_project(
        dir.path(),
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )?;
    assert!(shared_report.skipped_active_memory);
    assert!(!shared_report.removed_memory);
    assert!(dot.join("memory/snapshot.jsonl").is_file());

    // Explicitly unlocking before closing avoids a concurrent `fork()` -> `exec()`
    // in sibling tests from briefly pinning the flock via an inherited FD.
    flock(lock_file.as_fd(), FlockOperation::Unlock)?;
    drop(lock_file);
    let after = clean_project(
        dir.path(),
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        after,
        CleanReport {
            removed_memory: true,
            ..CleanReport::default()
        }
    );
    assert!(!dot.join("memory").exists());
    Ok(())
}

#[test]
fn memory_symlink_fifo_non_directory_and_depth_cap_fail_closed() -> TestResult {
    let dir = tempdir()?;
    let outside = dir.path().join("outside");
    fs::create_dir(&outside)?;
    let sentinel = outside.join("keep.txt");
    fs::write(&sentinel, b"untouched")?;

    // 1. `.kalita/memory` is a symlink.
    let p_sym = dir.path().join("p_sym");
    fs::create_dir_all(p_sym.join(".kalita"))?;
    symlink(&outside, p_sym.join(".kalita/memory"))?;
    assert!(matches!(
        clean_project(
            &p_sym,
            CleanOptions {
                memory: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::Symlink { .. })
    ));
    assert_eq!(fs::read(&sentinel)?, b"untouched");

    // 2. `.kalita/memory/memory.lock` is a symlink.
    let p_lock_sym = dir.path().join("p_lock_sym");
    fs::create_dir_all(p_lock_sym.join(".kalita/memory"))?;
    symlink(&sentinel, p_lock_sym.join(".kalita/memory/memory.lock"))?;
    assert!(matches!(
        clean_project(
            &p_lock_sym,
            CleanOptions {
                memory: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::Symlink { .. })
    ));
    assert_eq!(fs::read(&sentinel)?, b"untouched");

    // 3. `.kalita/memory` is a regular file.
    let p_file = dir.path().join("p_file");
    fs::create_dir_all(p_file.join(".kalita"))?;
    fs::write(p_file.join(".kalita/memory"), b"not-a-dir")?;
    assert!(matches!(
        clean_project(
            &p_file,
            CleanOptions {
                memory: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::NotDirectory { .. })
    ));

    // 4. `.kalita/memory/memory.lock` is a FIFO (must not hang).
    let p_fifo = dir.path().join("p_fifo");
    fs::create_dir_all(p_fifo.join(".kalita/memory"))?;
    let status = Command::new("mkfifo")
        .arg(p_fifo.join(".kalita/memory/memory.lock"))
        .status()?;
    assert!(status.success());
    let fifo_err = clean_project(
        &p_fifo,
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("FIFO memory.lock must fail closed");
    assert!(matches!(
        fifo_err,
        CleanError::Io { ref source, .. } if source.kind() == io::ErrorKind::InvalidInput
    ));

    // 5. Symlink nested inside `.kalita/memory/` is unlinked without following.
    let p_nested = dir.path().join("p_nested");
    fs::create_dir_all(p_nested.join(".kalita/memory/events"))?;
    symlink(&outside, p_nested.join(".kalita/memory/events/escape"))?;
    let nested_report = clean_project(
        &p_nested,
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )?;
    assert!(nested_report.removed_memory);
    assert_eq!(fs::read(&sentinel)?, b"untouched");
    Ok(())
}

#[test]
fn memory_depth_cap_fails_closed_and_cleans_up_created_lock() -> TestResult {
    let dir = tempdir()?;
    let p_deep = dir.path().join("p_deep");
    let mut cur = p_deep.join(".kalita/memory");
    for i in 0..=MAX_CLEAN_DEPTH {
        cur.push(format!("d{i}"));
    }
    fs::create_dir_all(&cur)?;
    fs::write(cur.join("leaf.txt"), b"deep")?;
    let deep_err = clean_project(
        &p_deep,
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("expected TooDeep");
    assert!(matches!(
        deep_err,
        CleanError::TooDeep {
            max_depth: MAX_CLEAN_DEPTH,
            ..
        }
    ));
    assert!(
        !p_deep.join(".kalita/memory/memory.lock").exists(),
        "newly created memory.lock must be removed on TooDeep failure"
    );
    Ok(())
}

#[test]
fn memory_readonly_entries_clean_cleanly_and_directory_memory_lock_fails_closed() -> TestResult {
    let dir = tempdir()?;

    // Read-only `0400` files and `0500` subdirs inside `.kalita/memory/` clean cleanly.
    let p_ro = dir.path().join("p_ro");
    let ro_sub = p_ro.join(".kalita/memory/events/ro_sub");
    fs::create_dir_all(&ro_sub)?;
    let ro_file = ro_sub.join("shard.jsonl");
    fs::write(&ro_file, b"{}\n")?;
    fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o400))?;
    fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o500))?;

    let report = clean_project(
        &p_ro,
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        report,
        CleanReport {
            removed_memory: true,
            ..CleanReport::default()
        }
    );
    assert!(!p_ro.join(".kalita/memory").exists());

    // Directory at `.kalita/memory/memory.lock` fails closed and preserves `.kalita/memory/`.
    let p_dir_lock = dir.path().join("p_dir_lock");
    let mem_dir = p_dir_lock.join(".kalita/memory");
    fs::create_dir_all(mem_dir.join("memory.lock"))?;
    let keep = mem_dir.join("snapshot.jsonl");
    fs::write(&keep, b"keep-memory")?;

    let err = clean_project(
        &p_dir_lock,
        CleanOptions {
            memory: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("directory memory.lock must fail closed");
    assert!(matches!(
        err,
        CleanError::Io { ref source, .. } if source.kind() == io::ErrorKind::InvalidInput
    ));
    assert_eq!(fs::read(&keep)?, b"keep-memory");
    Ok(())
}
