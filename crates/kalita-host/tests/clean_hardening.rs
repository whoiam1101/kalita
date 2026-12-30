/*!
 * Hardening and regression tests for `kalita_host::clean`: `session.lock`
 * teardown ordering and cleanup on partial failure, `CleanError::Display`
 * terminal sanitization, directory `session.lock` rejection, invalid
 * `project_root` errors, read-only (`0400`/`0500`) file and subdirectory
 * handling, concurrent `Journal::open` / `clean_project` races, and non-UTF-8
 * Unix filenames.
 */
use kalita_host::{
    CleanError, CleanOptions, CleanReport, Journal, MAX_CLEAN_DEPTH, SessionLayout, clean_project,
};
use std::{
    error::Error,
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

/// RAII guard restoring `0o700` on a read-only directory so `TempDir` drops cleanly.
struct RestoreModeGuard(PathBuf);

impl Drop for RestoreModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

fn create_overly_deep_tree(base: &Path) -> io::Result<()> {
    let mut cur = base.to_path_buf();
    for i in 0..=MAX_CLEAN_DEPTH {
        cur.push(format!("d{i}"));
    }
    fs::create_dir_all(&cur)?;
    fs::write(cur.join("leaf.txt"), b"too deep")
}

#[test]
fn too_deep_in_session_preserves_existing_lock_and_removes_newly_created_lock() -> TestResult {
    let dir = tempdir()?;

    // Case 1: Pre-existing `session.lock` MUST stay linked on partial failure (`TooDeep`),
    // proving `session.lock` is not unlinked before sibling entries are removed.
    let p_existing = dir.path().join("existing_lock");
    let s_existing = p_existing.join(".kalita/sessions/s1");
    fs::create_dir_all(&s_existing)?;
    let existing_lock = s_existing.join("session.lock");
    fs::write(&existing_lock, b"keep-me")?;
    create_overly_deep_tree(&s_existing)?;

    let err = clean_project(
        &p_existing,
        CleanOptions {
            sessions: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("expected TooDeep with pre-existing lock");
    assert!(matches!(
        err,
        CleanError::TooDeep {
            max_depth: MAX_CLEAN_DEPTH,
            ..
        }
    ));
    assert!(
        existing_lock.is_file(),
        "pre-existing session.lock must remain linked after partial failure"
    );

    // Case 2: When no `session.lock` existed beforehand, partial failure MUST clean up the
    // newly created `session.lock` so no spurious lock file is left behind.
    let p_created = dir.path().join("created_lock");
    let s_created = p_created.join(".kalita/sessions/s1");
    fs::create_dir_all(&s_created)?;
    create_overly_deep_tree(&s_created)?;
    let created_lock = s_created.join("session.lock");
    assert!(!created_lock.exists());

    let err2 = clean_project(
        &p_created,
        CleanOptions {
            sessions: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("expected TooDeep without pre-existing lock");
    assert!(matches!(
        err2,
        CleanError::TooDeep {
            max_depth: MAX_CLEAN_DEPTH,
            ..
        }
    ));
    assert!(
        !created_lock.exists(),
        "newly created session.lock must not be left behind on partial failure"
    );
    Ok(())
}

#[test]
fn clean_error_display_sanitizes_ansi_and_bidi_controls() {
    let nasty = PathBuf::from("/tmp/repo_\x1b[31mred\x1b]52;c;ZGF0YQ==\x07\u{202e}bidi");
    let errors = [
        CleanError::Symlink {
            path: nasty.clone(),
        },
        CleanError::NotDirectory {
            path: nasty.clone(),
        },
        CleanError::TooDeep {
            path: nasty.clone(),
            max_depth: MAX_CLEAN_DEPTH,
        },
        CleanError::Io {
            path: nasty,
            source: io::Error::other("boom"),
        },
    ];

    for err in errors {
        let rendered = err.to_string();
        assert!(!rendered.contains('\x1b'), "raw ESC leaked in: {rendered}");
        assert!(!rendered.contains("[31m"), "CSI leaked in: {rendered}");
        assert!(!rendered.contains("ZGF0YQ=="), "OSC leaked in: {rendered}");
        assert!(
            !rendered.contains('\u{202e}'),
            "BiDi control leaked in: {rendered}"
        );
        assert!(
            rendered.contains("repo_redbidi"),
            "safe text missing from: {rendered}"
        );
    }
}

#[test]
fn session_lock_directory_fails_closed_and_preserves_session() -> TestResult {
    let dir = tempdir()?;
    let session = dir.path().join(".kalita/sessions/s_dir_lock");
    fs::create_dir_all(session.join("session.lock"))?;
    let sentinel = session.join("keep.txt");
    fs::write(&sentinel, b"untouched")?;

    let err = clean_project(
        dir.path(),
        CleanOptions {
            sessions: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("directory session.lock must fail closed");
    assert!(matches!(
        err,
        CleanError::Io { ref source, .. } if source.kind() == io::ErrorKind::InvalidInput
    ));
    assert!(session.is_dir());
    assert_eq!(fs::read(&sentinel)?, b"untouched");
    Ok(())
}

#[test]
fn invalid_project_root_file_and_missing_root_return_typed_errors() -> TestResult {
    let dir = tempdir()?;
    let file_root = dir.path().join("not_a_dir");
    fs::write(&file_root, b"regular file")?;

    let file_err = clean_project(
        &file_root,
        CleanOptions {
            all: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("regular-file project_root must fail");
    assert!(matches!(file_err, CleanError::NotDirectory { .. }));

    let missing_root = dir.path().join("does_not_exist");
    let missing_err = clean_project(
        &missing_root,
        CleanOptions {
            all: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("missing project_root must fail");
    assert!(matches!(
        missing_err,
        CleanError::Io { ref source, .. } if source.kind() == io::ErrorKind::NotFound
    ));
    Ok(())
}

#[test]
fn read_only_files_and_subdirs_clean_cleanly_while_readonly_session_without_lock_fails_closed()
-> TestResult {
    let dir = tempdir()?;

    // 1. Read-only (`0400`) files and (`0500`) subdirectories inside `cache/` and
    // unlocked `sessions/<id>/home/` (like Go module caches) clean cleanly.
    let project = dir.path().join("ro_clean");
    let ro_cache_sub = project.join(".kalita/cache/ro_sub");
    fs::create_dir_all(&ro_cache_sub)?;
    let ro_cache_file = ro_cache_sub.join("mod.a");
    fs::write(&ro_cache_file, b"readonly-cache")?;
    fs::set_permissions(&ro_cache_file, fs::Permissions::from_mode(0o400))?;
    fs::set_permissions(&ro_cache_sub, fs::Permissions::from_mode(0o500))?;

    let ro_home_sub = project.join(".kalita/sessions/s_ro/home/go_mod");
    fs::create_dir_all(&ro_home_sub)?;
    let ro_home_file = ro_home_sub.join("pkg.go");
    fs::write(&ro_home_file, b"package p")?;
    fs::set_permissions(&ro_home_file, fs::Permissions::from_mode(0o400))?;
    fs::set_permissions(&ro_home_sub, fs::Permissions::from_mode(0o500))?;

    let report = clean_project(
        &project,
        CleanOptions {
            all: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        report,
        CleanReport {
            removed_cache: true,
            removed_sessions: vec!["s_ro".to_owned()],
            skipped_active_sessions: Vec::new(),
        }
    );
    assert!(!project.join(".kalita/cache").exists());
    assert!(!project.join(".kalita/sessions").exists());

    // 2. A `0500` session dir WITHOUT `session.lock` must fail closed with PermissionDenied
    // rather than `fchmod`ing before acquiring `session.lock` (skipped under root where
    // `CAP_DAC_OVERRIDE` permits `O_CREAT` on `0o500`).
    if !rustix::process::geteuid().is_root() {
        let ro_session_proj = dir.path().join("ro_session_no_lock");
        let ro_session = ro_session_proj.join(".kalita/sessions/s_no_lock");
        fs::create_dir_all(&ro_session)?;
        let keep = ro_session.join("data.txt");
        fs::write(&keep, b"still-here")?;
        fs::set_permissions(&ro_session, fs::Permissions::from_mode(0o500))?;
        let _restore = RestoreModeGuard(ro_session.clone());

        let err = clean_project(
            &ro_session_proj,
            CleanOptions {
                sessions: true,
                ..CleanOptions::default()
            },
        )
        .expect_err("0500 session dir without session.lock must fail closed");
        assert!(matches!(
            err,
            CleanError::Io { ref source, .. } if source.kind() == io::ErrorKind::PermissionDenied
        ));
        assert!(ro_session.is_dir());
        assert_eq!(fs::read(&keep)?, b"still-here");
    }
    Ok(())
}

/// RAII guard that stops and joins a background worker thread even on early exit.
struct WorkerGuard {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl WorkerGuard {
    fn join(mut self) -> TestResult {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take()
            && handle.join().is_err()
        {
            return Err("opener thread panicked".into());
        }
        Ok(())
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn concurrent_journal_open_and_clean_project_tolerates_races_and_cleans_siblings() -> TestResult {
    let dir = tempdir()?;
    let root = dir.path().to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let worker_root = root.clone();

    let opener = WorkerGuard {
        stop,
        handle: Some(thread::spawn(move || {
            while !stop_worker.load(Ordering::Acquire) {
                if let Ok(layout) = SessionLayout::prepare(&worker_root, "sess_raced") {
                    let _ = Journal::open(&layout);
                }
            }
        })),
    };

    for i in 0..25 {
        let sibling = format!("sess_idle_{i}");
        let _ = SessionLayout::prepare(&root, &sibling)?;
        let report = clean_project(
            &root,
            CleanOptions {
                sessions: true,
                ..CleanOptions::default()
            },
        )?;
        assert!(
            report.removed_sessions.contains(&sibling),
            "iteration {i}: idle sibling {sibling} should be removed despite concurrent opener, got {report:?}"
        );
    }

    opener.join()
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_filenames_inside_cache_and_sessions_clean_cleanly() -> TestResult {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let dir = tempdir()?;
    let bad_file = OsStr::from_bytes(b"bad_\xff_\xfe.bin");
    let bad_subdir = OsStr::from_bytes(b"sub_\x80_\xff");
    let bad_session = OsStr::from_bytes(b"sess_\xff_raw");
    let bad_stray = OsStr::from_bytes(b"stray_\xfe");

    let cache_sub = dir.path().join(".kalita/cache").join(bad_subdir);
    fs::create_dir_all(&cache_sub)?;
    fs::write(cache_sub.join(bad_file), b"bytes")?;

    let sessions_dir = dir.path().join(".kalita/sessions");
    let raw_session_dir = sessions_dir.join(bad_session);
    fs::create_dir_all(&raw_session_dir)?;
    fs::write(raw_session_dir.join(bad_file), b"session-bytes")?;
    fs::write(sessions_dir.join(bad_stray), b"stray")?;

    let report = clean_project(
        dir.path(),
        CleanOptions {
            all: true,
            ..CleanOptions::default()
        },
    )?;
    assert!(report.removed_cache);
    assert_eq!(report.removed_sessions.len(), 1);
    assert_eq!(report.skipped_active_sessions, Vec::<String>::new());
    assert!(!dir.path().join(".kalita/cache").exists());
    assert!(!dir.path().join(".kalita/sessions").exists());
    Ok(())
}
