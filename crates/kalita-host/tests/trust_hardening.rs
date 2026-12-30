/*!
 * Hardening and regression tests for `kalita_host::trust` and `.kalita/.gitignore`:
 * multi-repo persistence, concurrent `record()` and `.gitignore` creation,
 * fail-closed `record()` against corrupt/FIFO/dir/oversized stores, permission
 * tightening, empty `.kalita/` gating, terminal escape sanitization, and entry
 * inspection caps.
 */
use kalita_host::{
    MAX_INSPECTED_ENTRIES, MAX_TRUST_FILE_BYTES, SessionLayout, TrustDecision, TrustError,
    TrustStore, ensure_kalita_gitignore, inspect_project_kalita,
};
use std::{
    fs, io,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Barrier},
    thread,
};
use tempfile::tempdir;

fn mode_bits(path: &Path) -> io::Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

fn mkfifo(path: &Path) -> io::Result<()> {
    let status = Command::new("mkfifo").arg(path).status()?;
    assert!(status.success(), "mkfifo failed for {}", path.display());
    Ok(())
}

#[test]
fn trust_store_multi_repo_persistence_permission_tightening_and_non_dir_state() -> io::Result<()> {
    let dir = tempdir()?;

    // Non-directory state_dir fails closed on both list() and record().
    let file_state = dir.path().join("not_a_dir");
    fs::write(&file_state, b"blocker")?;
    let bad_store = TrustStore::new(file_state.join("trusted_repos.toml")).unwrap();
    let repo_a = dir.path().join("repo_a");
    fs::create_dir(&repo_a)?;
    assert!(matches!(
        bad_store.list(),
        Err(TrustError::NotDirectory { .. })
    ));
    assert!(matches!(
        bad_store.record(&repo_a),
        Err(TrustError::NotDirectory { .. })
    ));

    // Pre-existing permissive 0755 state_dir is tightened to 0700 on record().
    let state_dir = dir.path().join("state/kalita");
    fs::create_dir_all(&state_dir)?;
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o755))?;
    let store_path = state_dir.join("trusted_repos.toml");
    let store = TrustStore::new(&store_path).unwrap();

    let repo_b = dir.path().join("repo_b");
    let repo_c = dir.path().join("repo_c");
    fs::create_dir(&repo_b)?;
    fs::create_dir(&repo_c)?;

    store.record(&repo_a).unwrap();
    store.record(&repo_b).unwrap();
    store.record(&repo_c).unwrap();
    assert_eq!(mode_bits(&state_dir)?, 0o700);
    assert_eq!(mode_bits(&store_path)?, 0o600);

    let listed = store.list().unwrap();
    assert_eq!(listed.len(), 3);
    assert!(listed.contains(&fs::canonicalize(&repo_a)?));
    assert!(listed.contains(&fs::canonicalize(&repo_b)?));
    assert!(listed.contains(&fs::canonicalize(&repo_c)?));

    // Re-recording an already-trusted repo tightens overly permissive 0644 file mode to 0600.
    fs::set_permissions(&store_path, fs::Permissions::from_mode(0o644))?;
    store.record(&repo_a).unwrap();
    assert_eq!(mode_bits(&store_path)?, 0o600);
    Ok(())
}

#[test]
fn trust_store_record_fails_closed_without_clobbering_bad_store_files() -> io::Result<()> {
    let dir = tempdir()?;
    let state_dir = dir.path().join("state/kalita");
    fs::create_dir_all(&state_dir)?;
    let store_path = state_dir.join("trusted_repos.toml");
    let store = TrustStore::new(&store_path).unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo)?;

    // Corrupt TOML, wrong schema version, and invalid UTF-8 are NOT overwritten by record().
    for payload in [
        b"not = [valid".as_slice(),
        b"version = 99\nrepos = []\n".as_slice(),
        &[0xff, 0xfe, 0xfd],
    ] {
        fs::write(&store_path, payload)?;
        assert!(matches!(
            store.record(&repo),
            Err(TrustError::Corrupt { .. })
        ));
        assert_eq!(fs::read(&store_path)?, payload);
    }

    // Oversized store file is NOT overwritten.
    let big = vec![b' '; MAX_TRUST_FILE_BYTES + 1];
    fs::write(&store_path, &big)?;
    assert!(matches!(
        store.record(&repo),
        Err(TrustError::TooLarge { .. })
    ));
    assert_eq!(fs::metadata(&store_path)?.len() as usize, big.len());
    fs::remove_file(&store_path)?;

    // FIFO and directory occupying trust file fail closed without hanging or overwriting.
    mkfifo(&store_path)?;
    assert!(matches!(
        store.record(&repo),
        Err(TrustError::NotRegularFile { .. })
    ));
    fs::remove_file(&store_path)?;

    fs::create_dir(&store_path)?;
    assert!(matches!(
        store.record(&repo),
        Err(TrustError::NotRegularFile { .. })
    ));
    assert!(store_path.is_dir());
    Ok(())
}

#[test]
fn trust_store_concurrent_records_lose_no_entries_and_leave_no_temps() -> io::Result<()> {
    let dir = tempdir()?;
    let state_dir = dir.path().join("state/kalita");
    let store_path = state_dir.join("trusted_repos.toml");
    let store = Arc::new(TrustStore::new(&store_path).unwrap());

    let n = 8usize;
    let mut repos: Vec<PathBuf> = Vec::with_capacity(n);
    for i in 0..n {
        let p = dir.path().join(format!("repo_{i}"));
        fs::create_dir(&p)?;
        repos.push(fs::canonicalize(&p)?);
    }

    let barrier = Arc::new(Barrier::new(n));
    let handles: Vec<_> = repos
        .iter()
        .cloned()
        .map(|repo| {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                store.record(&repo).expect("concurrent record");
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker joined");
    }

    let listed = store.list().unwrap();
    assert_eq!(listed.len(), n);
    for repo in &repos {
        assert!(listed.contains(repo), "missing repo {}", repo.display());
    }
    assert_eq!(mode_bits(&state_dir)?, 0o700);
    assert_eq!(mode_bits(&store_path)?, 0o600);
    let tmp_leftovers = fs::read_dir(&state_dir)?
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().starts_with(".trust.tmp."));
    assert!(!tmp_leftovers, "temporary trust file left behind");
    Ok(())
}

#[test]
fn inspect_empty_kalita_sanitizes_terminal_escapes_and_caps_entries() -> io::Result<()> {
    let dir = tempdir()?;
    let store = TrustStore::new(dir.path().join("state/kalita/trusted_repos.toml")).unwrap();

    // Truly empty `.kalita/` reports is_empty(), "empty directory", and fails closed non-TTY.
    let empty_repo = dir.path().join("empty_repo");
    fs::create_dir_all(empty_repo.join(".kalita"))?;
    let empty_info = inspect_project_kalita(&empty_repo)
        .expect("inspect empty")
        .expect("present");
    assert!(empty_info.is_empty());
    assert!(empty_info.to_string().contains("empty directory"));
    assert!(matches!(
        store.enforce(&empty_repo, false, |_| TrustDecision::TrustOnce),
        Err(TrustError::UntrustedNonInteractive(ref info)) if info.is_empty()
    ));

    // Terminal escape sequences (ANSI CSI, OSC, CR/LF, DEL, C1, Unicode bidi) are sanitized
    // in both `project_root` and `.kalita/` filenames.
    let nasty_repo = dir.path().join("repo_\x1b[31mred\u{202e}bidi");
    let nasty_dot = nasty_repo.join(".kalita");
    fs::create_dir_all(&nasty_dot)?;
    fs::write(nasty_dot.join("csi_\x1b[2J\x1b[H"), b"")?;
    fs::write(nasty_dot.join("osc_\x1b]52;c;ZGF0YQ==\x07"), b"")?;
    fs::write(nasty_dot.join("ctrl_\r\n\x7f\u{0085}\u{2066}x"), b"")?;
    symlink(
        dir.path().join("missing"),
        nasty_dot.join("link_\x1b[32m\u{202e}"),
    )?;

    let nasty_info = inspect_project_kalita(&nasty_repo)
        .expect("inspect nasty")
        .expect("present");
    let rendered = nasty_info.to_string();
    assert!(!rendered.chars().any(|c| {
        let code = c as u32;
        code < 0x20
            || code == 0x7f
            || (0x80..=0x9f).contains(&code)
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    }));
    assert!(!rendered.contains('\x1b'));
    assert!(!rendered.contains("[31m"));
    assert!(!rendered.contains("[2J"));
    assert!(!rendered.contains("ZGF0YQ=="));
    assert!(rendered.contains("repo_redbidi"));

    // TrustError::Display also sanitizes untrusted paths (e.g. symlinked `.kalita` in a path
    // containing ANSI CSI and Unicode bidi escapes).
    let nasty_sym_repo = dir.path().join("sym_\x1b[31m\u{202e}");
    fs::create_dir(&nasty_sym_repo)?;
    symlink(dir.path().join("missing"), nasty_sym_repo.join(".kalita"))?;
    let sym_err = inspect_project_kalita(&nasty_sym_repo).unwrap_err();
    let sym_err_msg = sym_err.to_string();
    assert!(!sym_err_msg.contains('\x1b'));
    assert!(!sym_err_msg.contains('\u{202e}'));
    assert!(!sym_err_msg.contains("[31m"));
    assert!(sym_err_msg.contains("sym_"));

    // Bounded inspection cap keeps `other_entries` capped at MAX_INSPECTED_ENTRIES and
    // records omitted entries in `truncated_entries` without missing `config.toml`.
    let big_repo = dir.path().join("big_repo");
    let big_dot = big_repo.join(".kalita");
    fs::create_dir_all(&big_dot)?;
    let overflow = 20usize;
    for i in 0..(MAX_INSPECTED_ENTRIES + overflow) {
        fs::write(big_dot.join(format!("entry_{i:04}.txt")), b"")?;
    }
    fs::write(big_dot.join("config.toml"), b"mode = \"manual\"\n")?;

    let big_info = inspect_project_kalita(&big_repo)
        .expect("inspect big")
        .expect("present");
    assert!(big_info.has_config);
    assert_eq!(big_info.other_entries.len(), MAX_INSPECTED_ENTRIES);
    assert_eq!(big_info.truncated_entries, overflow);
    assert!(!big_info.is_empty());
    assert!(
        big_info
            .to_string()
            .contains(&format!("... and {overflow} more"))
    );

    // Symlink entries present in both `other_entries` and `symlinks` are NOT double-counted
    // in `truncated_entries` when both exceed MAX_INSPECTED_ENTRIES.
    let sym_flood_repo = dir.path().join("sym_flood_repo");
    let sym_flood_dot = sym_flood_repo.join(".kalita");
    fs::create_dir_all(&sym_flood_dot)?;
    let sym_overflow = 16usize;
    for i in 0..(MAX_INSPECTED_ENTRIES + sym_overflow) {
        symlink(
            dir.path().join("missing"),
            sym_flood_dot.join(format!("link_{i:04}")),
        )?;
    }
    let sym_flood_info = inspect_project_kalita(&sym_flood_repo)
        .expect("inspect sym flood")
        .expect("present");
    assert_eq!(sym_flood_info.other_entries.len(), MAX_INSPECTED_ENTRIES);
    assert_eq!(sym_flood_info.symlinks.len(), MAX_INSPECTED_ENTRIES);
    assert_eq!(sym_flood_info.truncated_entries, sym_overflow);
    Ok(())
}

#[test]
fn gitignore_concurrent_init_tightens_0600_and_reports_invalid_input() -> io::Result<()> {
    let dir = tempdir()?;

    // Concurrent ensure_kalita_gitignore + SessionLayout::prepare on a fresh repo.
    let race_repo = dir.path().join("race_repo");
    fs::create_dir(&race_repo)?;
    let threads = 8usize;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let repo = race_repo.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                if i % 2 == 0 {
                    ensure_kalita_gitignore(&repo).expect("concurrent ensure_kalita_gitignore");
                } else {
                    SessionLayout::prepare(&repo, &format!("s_{i}")).expect("concurrent prepare");
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("worker joined");
    }

    let gi = race_repo.join(".kalita/.gitignore");
    assert_eq!(fs::read(&gi)?, b"*\n");
    assert_eq!(mode_bits(&gi)?, 0o600);
    let tmp_leftovers = fs::read_dir(race_repo.join(".kalita"))?
        .filter_map(Result::ok)
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".gitignore.tmp.")
        });
    assert!(!tmp_leftovers, "temporary .gitignore file left behind");

    // Existing custom `.gitignore` with 0644 is preserved in content AND tightened to 0600.
    fs::write(&gi, b"*\n!config.toml\n")?;
    fs::set_permissions(&gi, fs::Permissions::from_mode(0o644))?;
    ensure_kalita_gitignore(&race_repo)?;
    assert_eq!(fs::read(&gi)?, b"*\n!config.toml\n");
    assert_eq!(mode_bits(&gi)?, 0o600);

    // Symlinked `.gitignore`, FIFO `.gitignore`, dir `.gitignore`, symlinked `.kalita`,
    // and regular-file `.kalita` all fail with ErrorKind::InvalidInput.
    let outside = dir.path().join("outside");
    fs::create_dir(&outside)?;

    let sym_dot = dir.path().join("sym_dot");
    fs::create_dir(&sym_dot)?;
    symlink(&outside, sym_dot.join(".kalita"))?;
    let err = ensure_kalita_gitignore(&sym_dot).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    let file_dot = dir.path().join("file_dot");
    fs::create_dir(&file_dot)?;
    fs::write(file_dot.join(".kalita"), b"file")?;
    let err = ensure_kalita_gitignore(&file_dot).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    let sym_gi = dir.path().join("sym_gi");
    fs::create_dir_all(sym_gi.join(".kalita"))?;
    symlink(
        dir.path().join("missing"),
        sym_gi.join(".kalita/.gitignore"),
    )?;
    let err = ensure_kalita_gitignore(&sym_gi).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    let fifo_gi = dir.path().join("fifo_gi");
    fs::create_dir_all(fifo_gi.join(".kalita"))?;
    mkfifo(&fifo_gi.join(".kalita/.gitignore"))?;
    let err = ensure_kalita_gitignore(&fifo_gi).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    let dir_gi = dir.path().join("dir_gi");
    fs::create_dir_all(dir_gi.join(".kalita/.gitignore"))?;
    let err = ensure_kalita_gitignore(&dir_gi).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    Ok(())
}
