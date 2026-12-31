/*!
 * Integration tests for `kalita_host::clean`: option validation, missing
 * `.kalita/`, selective `--cache`/`--sessions`/`--all` cleanup, preservation of
 * `config.toml` and `.gitignore`, `flock`-based active session skipping via
 * `Journal::open`, symlink refusal and non-following cleanup, and recursion
 * depth enforcement (`MAX_CLEAN_DEPTH`).
 */
use kalita_host::{
    CleanError, CleanOptions, CleanReport, Journal, MAX_CLEAN_DEPTH, SessionLayout, clean_project,
};
use std::{error::Error, fs, io, os::unix::fs::symlink, path::Path, process::Command};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn populate_project(root: &Path) -> io::Result<()> {
    let dot = root.join(".kalita");
    fs::create_dir_all(dot.join("cache/nested/deep"))?;
    fs::write(dot.join("cache/top.bin"), b"top")?;
    fs::write(dot.join("cache/nested/deep/leaf.bin"), b"leaf")?;
    fs::write(dot.join("config.toml"), b"mode = \"manual\"\n")?;
    fs::write(dot.join(".gitignore"), b"*\n")?;

    for id in ["sess_b", "sess_a"] {
        let layout = SessionLayout::prepare(root, id)?;
        fs::write(layout.work_dir().join("transcript.json"), b"[]")?;
        fs::write(layout.out_dir().join("1.txt"), b"output")?;
    }
    Ok(())
}

fn mkfifo(path: &Path) -> io::Result<()> {
    let status = Command::new("mkfifo").arg(path).status()?;
    assert!(status.success(), "mkfifo failed for {}", path.display());
    Ok(())
}

#[test]
fn empty_options_returns_nothing_selected_and_helpers_work() {
    let empty = CleanOptions::default();
    assert!(empty.is_empty());
    assert!(!empty.any());
    assert!(!empty.effective_cache());
    assert!(!empty.effective_sessions());
    assert!(!empty.effective_memory());

    let only_cache = CleanOptions {
        cache: true,
        ..CleanOptions::default()
    };
    assert!(only_cache.any());
    assert!(only_cache.effective_cache());
    assert!(!only_cache.effective_sessions());
    assert!(!only_cache.effective_memory());

    let only_sessions = CleanOptions {
        sessions: true,
        ..CleanOptions::default()
    };
    assert!(only_sessions.any());
    assert!(!only_sessions.effective_cache());
    assert!(only_sessions.effective_sessions());
    assert!(!only_sessions.effective_memory());

    let only_memory = CleanOptions {
        memory: true,
        ..CleanOptions::default()
    };
    assert!(only_memory.any());
    assert!(!only_memory.effective_cache());
    assert!(!only_memory.effective_sessions());
    assert!(only_memory.effective_memory());

    let all = CleanOptions {
        all: true,
        ..CleanOptions::default()
    };
    assert!(all.any());
    assert!(all.effective_cache());
    assert!(all.effective_sessions());
    assert!(all.effective_memory());

    let dir = tempdir().expect("tempdir");
    assert!(matches!(
        clean_project(dir.path(), empty),
        Err(CleanError::NothingSelected)
    ));
}

#[test]
fn missing_dot_kalita_returns_empty_report_without_error() -> TestResult {
    let dir = tempdir()?;
    let report = clean_project(
        dir.path(),
        CleanOptions {
            all: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(report, CleanReport::default());
    Ok(())
}

#[test]
fn cache_only_deletes_cache_and_preserves_sessions_config_and_gitignore() -> TestResult {
    let dir = tempdir()?;
    populate_project(dir.path())?;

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
    assert!(dot.join("sessions/sess_a").is_dir());
    assert!(dot.join("sessions/sess_b").is_dir());
    assert_eq!(
        fs::read_to_string(dot.join("config.toml"))?,
        "mode = \"manual\"\n"
    );
    assert_eq!(fs::read_to_string(dot.join(".gitignore"))?, "*\n");

    // Re-running when cache is already gone reports removed_cache = false.
    let second = clean_project(
        dir.path(),
        CleanOptions {
            cache: true,
            ..CleanOptions::default()
        },
    )?;
    assert!(!second.removed_cache);
    Ok(())
}

#[test]
fn sessions_only_deletes_unlocked_sessions_and_preserves_cache_and_config() -> TestResult {
    let dir = tempdir()?;
    populate_project(dir.path())?;

    let report = clean_project(
        dir.path(),
        CleanOptions {
            sessions: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        report,
        CleanReport {
            removed_sessions: vec!["sess_a".to_owned(), "sess_b".to_owned()],
            ..CleanReport::default()
        }
    );

    let dot = dir.path().join(".kalita");
    assert!(dot.join("cache/nested/deep/leaf.bin").is_file());
    assert!(!dot.join("sessions").exists());
    assert_eq!(
        fs::read_to_string(dot.join("config.toml"))?,
        "mode = \"manual\"\n"
    );
    assert_eq!(fs::read_to_string(dot.join(".gitignore"))?, "*\n");
    Ok(())
}

#[test]
fn all_deletes_cache_and_sessions_while_preserving_config_and_gitignore() -> TestResult {
    let dir = tempdir()?;
    populate_project(dir.path())?;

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
            removed_sessions: vec!["sess_a".to_owned(), "sess_b".to_owned()],
            ..CleanReport::default()
        }
    );

    let dot = dir.path().join(".kalita");
    assert!(!dot.join("cache").exists());
    assert!(!dot.join("sessions").exists());
    assert_eq!(
        fs::read_to_string(dot.join("config.toml"))?,
        "mode = \"manual\"\n"
    );
    assert_eq!(fs::read_to_string(dot.join(".gitignore"))?, "*\n");
    Ok(())
}

#[test]
fn active_locked_session_is_skipped_intact_while_unlocked_siblings_are_removed() -> TestResult {
    let dir = tempdir()?;
    let active_layout = SessionLayout::prepare(dir.path(), "sess_active")?;
    let idle_z = SessionLayout::prepare(dir.path(), "sess_z")?;
    let idle_a = SessionLayout::prepare(dir.path(), "sess_a")?;

    // Hold real `Journal::open` flock on `sess_active`.
    let opened = Journal::open(&active_layout)?;
    let sentinel = active_layout.work_dir().join("keep.txt");
    fs::write(&sentinel, b"live-session-data")?;
    fs::write(idle_z.work_dir().join("old.txt"), b"stale")?;
    fs::write(idle_a.work_dir().join("old.txt"), b"stale")?;

    let report = clean_project(
        dir.path(),
        CleanOptions {
            sessions: true,
            ..CleanOptions::default()
        },
    )?;
    assert!(!report.removed_cache);
    assert_eq!(report.removed_sessions, vec!["sess_a", "sess_z"]);
    assert_eq!(report.skipped_active_sessions, vec!["sess_active"]);

    assert!(!idle_a.session_dir().exists());
    assert!(!idle_z.session_dir().exists());
    assert!(active_layout.session_dir().is_dir());
    assert!(active_layout.journal_path().is_file());
    assert!(active_layout.lock_path().is_file());
    assert_eq!(fs::read(&sentinel)?, b"live-session-data");

    // Once the Journal handle is dropped, the session becomes eligible for cleanup.
    drop(opened);
    let after = clean_project(
        dir.path(),
        CleanOptions {
            sessions: true,
            ..CleanOptions::default()
        },
    )?;
    assert_eq!(
        after,
        CleanReport {
            removed_sessions: vec!["sess_active".to_owned()],
            ..CleanReport::default()
        }
    );
    assert!(!dir.path().join(".kalita/sessions").exists());
    Ok(())
}

#[test]
fn top_level_symlinks_are_refused_without_touching_targets() -> TestResult {
    let dir = tempdir()?;
    let outside = dir.path().join("outside_secret");
    fs::create_dir(&outside)?;
    let sentinel = outside.join("precious.txt");
    fs::write(&sentinel, b"untouched")?;

    // 1. `.kalita` is a symlink.
    let p1 = dir.path().join("p_sym_kalita");
    fs::create_dir(&p1)?;
    symlink(&outside, p1.join(".kalita"))?;
    assert!(matches!(
        clean_project(
            &p1,
            CleanOptions {
                all: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::Symlink { .. })
    ));
    assert_eq!(fs::read(&sentinel)?, b"untouched");

    // 2. `.kalita/cache` is a symlink.
    let p2 = dir.path().join("p_sym_cache");
    fs::create_dir_all(p2.join(".kalita"))?;
    symlink(&outside, p2.join(".kalita/cache"))?;
    assert!(matches!(
        clean_project(
            &p2,
            CleanOptions {
                cache: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::Symlink { .. })
    ));
    assert_eq!(fs::read(&sentinel)?, b"untouched");

    // 3. `.kalita/sessions` is a symlink.
    let p3 = dir.path().join("p_sym_sessions");
    fs::create_dir_all(p3.join(".kalita"))?;
    symlink(&outside, p3.join(".kalita/sessions"))?;
    assert!(matches!(
        clean_project(
            &p3,
            CleanOptions {
                sessions: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::Symlink { .. })
    ));
    assert_eq!(fs::read(&sentinel)?, b"untouched");

    // 4. `.kalita/sessions/<id>/session.lock` is a symlink.
    let p4 = dir.path().join("p_sym_lock");
    let lock_target = dir.path().join("lock_target.txt");
    fs::write(&lock_target, b"keep-lock-target")?;
    let s4 = p4.join(".kalita/sessions/s1");
    fs::create_dir_all(&s4)?;
    symlink(&lock_target, s4.join("session.lock"))?;
    assert!(matches!(
        clean_project(
            &p4,
            CleanOptions {
                sessions: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::Symlink { .. })
    ));
    assert_eq!(fs::read(&lock_target)?, b"keep-lock-target");
    assert!(s4.is_dir());
    Ok(())
}

#[test]
fn non_directory_and_fifo_targets_fail_closed() -> TestResult {
    let dir = tempdir()?;

    // Non-directory `.kalita`, `.kalita/cache`, and `.kalita/sessions` return NotDirectory.
    let p5 = dir.path().join("p_file_kalita");
    fs::create_dir(&p5)?;
    fs::write(p5.join(".kalita"), b"not-a-dir")?;
    assert!(matches!(
        clean_project(
            &p5,
            CleanOptions {
                all: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::NotDirectory { .. })
    ));

    let p6 = dir.path().join("p_file_cache");
    fs::create_dir_all(p6.join(".kalita"))?;
    fs::write(p6.join(".kalita/cache"), b"not-a-dir")?;
    assert!(matches!(
        clean_project(
            &p6,
            CleanOptions {
                cache: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::NotDirectory { .. })
    ));

    let p7 = dir.path().join("p_file_sessions");
    fs::create_dir_all(p7.join(".kalita"))?;
    fs::write(p7.join(".kalita/sessions"), b"not-a-dir")?;
    assert!(matches!(
        clean_project(
            &p7,
            CleanOptions {
                sessions: true,
                ..CleanOptions::default()
            }
        ),
        Err(CleanError::NotDirectory { .. })
    ));

    // FIFO at `session.lock` fails closed without hanging and preserves the session dir.
    let p8 = dir.path().join("p_fifo_lock");
    let s8 = p8.join(".kalita/sessions/s1");
    fs::create_dir_all(&s8)?;
    mkfifo(&s8.join("session.lock"))?;
    let fifo_err = clean_project(
        &p8,
        CleanOptions {
            sessions: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("FIFO session.lock must fail closed");
    assert!(matches!(
        fifo_err,
        CleanError::Io { ref source, .. } if source.kind() == io::ErrorKind::InvalidInput
    ));
    assert!(s8.is_dir());
    Ok(())
}

#[test]
fn symlinks_inside_cache_and_sessions_are_unlinked_without_following() -> TestResult {
    let dir = tempdir()?;
    let outside = dir.path().join("outside_dir");
    fs::create_dir(&outside)?;
    let sentinel = outside.join("sentinel.txt");
    fs::write(&sentinel, b"must-survive")?;

    let project = dir.path().join("project");
    let cache = project.join(".kalita/cache");
    fs::create_dir_all(cache.join("sub"))?;
    symlink(&outside, cache.join("link_to_outside"))?;
    symlink(&outside, cache.join("sub/nested_link"))?;
    symlink(dir.path().join("missing"), cache.join("dangling"))?;

    let layout = SessionLayout::prepare(&project, "s_with_links")?;
    symlink(&outside, layout.work_dir().join("escape_link"))?;
    symlink(
        &outside,
        project.join(".kalita/sessions/stray_session_link"),
    )?;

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
            removed_sessions: vec!["s_with_links".to_owned()],
            ..CleanReport::default()
        }
    );

    assert!(!project.join(".kalita/cache").exists());
    assert!(!project.join(".kalita/sessions").exists());
    assert!(outside.is_dir());
    assert_eq!(fs::read(&sentinel)?, b"must-survive");
    Ok(())
}

#[test]
fn deep_directory_exceeding_max_clean_depth_returns_too_deep() -> TestResult {
    let dir = tempdir()?;

    // Exact boundary: `MAX_CLEAN_DEPTH` subdirectories inside `cache/` with a leaf file succeeds.
    let ok_project = dir.path().join("ok_depth");
    let mut ok_cur = ok_project.join(".kalita/cache");
    for i in 0..MAX_CLEAN_DEPTH {
        ok_cur.push(format!("d{i}"));
    }
    fs::create_dir_all(&ok_cur)?;
    fs::write(ok_cur.join("leaf.txt"), b"ok")?;
    let ok_report = clean_project(
        &ok_project,
        CleanOptions {
            cache: true,
            ..CleanOptions::default()
        },
    )?;
    assert!(ok_report.removed_cache);
    assert!(!ok_project.join(".kalita/cache").exists());

    // Exceeding boundary: `MAX_CLEAN_DEPTH + 1` subdirectories returns `CleanError::TooDeep`.
    let deep_project = dir.path().join("too_deep");
    let mut deep_cur = deep_project.join(".kalita/cache");
    for i in 0..=MAX_CLEAN_DEPTH {
        deep_cur.push(format!("d{i}"));
    }
    fs::create_dir_all(&deep_cur)?;
    fs::write(deep_cur.join("leaf.txt"), b"too deep")?;

    let err = clean_project(
        &deep_project,
        CleanOptions {
            cache: true,
            ..CleanOptions::default()
        },
    )
    .expect_err("expected TooDeep error");
    assert!(matches!(
        err,
        CleanError::TooDeep {
            max_depth: MAX_CLEAN_DEPTH,
            ..
        }
    ));
    assert!(err.to_string().contains(&MAX_CLEAN_DEPTH.to_string()));
    Ok(())
}
