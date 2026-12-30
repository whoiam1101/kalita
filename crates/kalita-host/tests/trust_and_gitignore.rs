/*!
 * Integration tests for `kalita_host::trust` (external XDG trust store,
 * unfamiliar `.kalita/` inspection, interactive and fail-closed non-TTY
 * trust gating, symlink/FIFO/size/corruption rejection) and `.kalita/.gitignore`
 * initialization in `kalita_host::layout`.
 */
use kalita_host::{
    MAX_TRUST_FILE_BYTES, SessionLayout, TrustDecision, TrustError, TrustOutcome, TrustStatus,
    TrustStore, ensure_kalita_gitignore, inspect_project_kalita, trust_store_path_from,
};
use std::{
    ffi::OsStr,
    fs, io,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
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
fn trust_store_path_follows_xdg_state_rules() {
    let xdg = trust_store_path_from(Some(OsStr::new("/xdg/state")), Some(OsStr::new("/home/u")))
        .expect("xdg state path");
    assert_eq!(xdg, PathBuf::from("/xdg/state/kalita/trusted_repos.toml"));

    let empty_xdg = trust_store_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/u")))
        .expect("fallback on empty xdg");
    assert_eq!(
        empty_xdg,
        PathBuf::from("/home/u/.local/state/kalita/trusted_repos.toml")
    );

    let rel_xdg = trust_store_path_from(Some(OsStr::new("rel/state")), Some(OsStr::new("/home/u")))
        .expect("fallback on relative xdg");
    assert_eq!(
        rel_xdg,
        PathBuf::from("/home/u/.local/state/kalita/trusted_repos.toml")
    );

    assert!(matches!(
        trust_store_path_from(None, None),
        Err(TrustError::MissingHomeDir)
    ));
}

#[test]
fn trust_store_persists_atomically_with_0700_0600_and_canonicalizes_aliases() -> io::Result<()> {
    let dir = tempdir()?;
    let state_dir = dir.path().join("xdg_state/kalita");
    let store_path = state_dir.join("trusted_repos.toml");
    let store = TrustStore::new(&store_path).expect("store");

    let repo = dir.path().join("my_repo");
    fs::create_dir(&repo)?;
    let repo_alias = dir.path().join("repo_alias");
    symlink(&repo, &repo_alias)?;

    assert!(!store.is_trusted(&repo).expect("empty store"));
    assert!(store.list().expect("empty list").is_empty());

    let recorded = store.record(&repo_alias).expect("record trust");
    assert_eq!(recorded, fs::canonicalize(&repo)?);

    // Permissions enforced: 0700 on state dir, 0600 on trust file, no leftover temp files.
    assert_eq!(mode_bits(&state_dir)?, 0o700);
    assert_eq!(mode_bits(&store_path)?, 0o600);
    let tmp_leftovers = fs::read_dir(&state_dir)?
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().starts_with(".trust.tmp."));
    assert!(!tmp_leftovers, "temporary trust file left behind");

    // Both canonical path and symlink alias resolve to trusted.
    assert!(store.is_trusted(&repo).expect("trusted via real path"));
    assert!(store.is_trusted(&repo_alias).expect("trusted via alias"));

    // Idempotent second record keeps single entry.
    store.record(&repo).expect("idempotent record");
    assert_eq!(store.list().expect("list").len(), 1);
    Ok(())
}

#[test]
fn trust_store_rejects_symlinks_fifos_oversized_and_corrupt_files() -> io::Result<()> {
    let dir = tempdir()?;
    let repo = dir.path().join("repo");
    fs::create_dir(&repo)?;

    // Symlinked state directory rejected on both read and write.
    let outside_dir = dir.path().join("outside_state");
    fs::create_dir(&outside_dir)?;
    let sym_state_dir = dir.path().join("sym_kalita");
    symlink(&outside_dir, &sym_state_dir)?;
    let sym_dir_store = TrustStore::new(sym_state_dir.join("trusted_repos.toml")).unwrap();
    assert!(matches!(
        sym_dir_store.list(),
        Err(TrustError::Symlink { .. })
    ));
    assert!(matches!(
        sym_dir_store.record(&repo),
        Err(TrustError::Symlink { .. })
    ));

    // Symlinked trust file rejected on both read and write without touching target.
    let state_dir = dir.path().join("real_state/kalita");
    fs::create_dir_all(&state_dir)?;
    let target = dir.path().join("target.toml");
    fs::write(&target, b"untouched")?;
    let store_path = state_dir.join("trusted_repos.toml");
    symlink(&target, &store_path)?;
    let store = TrustStore::new(&store_path).unwrap();
    assert!(matches!(store.list(), Err(TrustError::Symlink { .. })));
    assert!(matches!(
        store.record(&repo),
        Err(TrustError::Symlink { .. })
    ));
    assert_eq!(fs::read(&target)?, b"untouched");
    fs::remove_file(&store_path)?;

    // FIFO rejected without blocking.
    mkfifo(&store_path)?;
    assert!(matches!(
        store.list(),
        Err(TrustError::NotRegularFile { .. })
    ));
    fs::remove_file(&store_path)?;

    // Directory occupying trust file rejected.
    fs::create_dir(&store_path)?;
    assert!(matches!(
        store.list(),
        Err(TrustError::NotRegularFile { .. })
    ));
    fs::remove_dir(&store_path)?;

    // Oversized file rejected.
    fs::write(&store_path, vec![b' '; MAX_TRUST_FILE_BYTES + 1])?;
    assert!(matches!(store.list(), Err(TrustError::TooLarge { .. })));

    // Corrupt TOML, unknown version, unknown field, and relative repo path rejected.
    for bad in [
        "not = [valid toml",
        "version = 2\nrepos = []\n",
        "version = 1\nrepos = []\nextra = true\n",
        "version = 1\nrepos = [\"relative/path\"]\n",
    ] {
        fs::write(&store_path, bad)?;
        assert!(
            matches!(store.list(), Err(TrustError::Corrupt { .. })),
            "expected Corrupt for trust file:\n{bad}"
        );
    }
    Ok(())
}

#[test]
fn inspect_project_kalita_categorizes_entries_and_flags_symlinks_without_following()
-> io::Result<()> {
    let dir = tempdir()?;

    // Fresh repo without `.kalita` -> None.
    let fresh = dir.path().join("fresh");
    fs::create_dir(&fresh)?;
    assert!(inspect_project_kalita(&fresh).expect("fresh").is_none());

    // Symlinked `.kalita` (live and dangling) rejected.
    let live_target = dir.path().join("foreign_kalita");
    fs::create_dir(&live_target)?;
    let sym_repo = dir.path().join("sym_repo");
    fs::create_dir(&sym_repo)?;
    symlink(&live_target, sym_repo.join(".kalita"))?;
    assert!(matches!(
        inspect_project_kalita(&sym_repo),
        Err(TrustError::Symlink { .. })
    ));

    let dangling_repo = dir.path().join("dangling_repo");
    fs::create_dir(&dangling_repo)?;
    symlink(
        dir.path().join("missing_target"),
        dangling_repo.join(".kalita"),
    )?;
    assert!(matches!(
        inspect_project_kalita(&dangling_repo),
        Err(TrustError::Symlink { .. })
    ));

    // Regular file `.kalita` rejected as NotDirectory.
    let file_repo = dir.path().join("file_repo");
    fs::create_dir(&file_repo)?;
    fs::write(file_repo.join(".kalita"), b"file")?;
    assert!(matches!(
        inspect_project_kalita(&file_repo),
        Err(TrustError::NotDirectory { .. })
    ));

    // Populated `.kalita/` with config, memory, sessions, teams, extra file, and symlinks.
    let repo = dir.path().join("populated");
    let dot = repo.join(".kalita");
    fs::create_dir_all(dot.join("memory"))?;
    fs::create_dir_all(dot.join("sessions"))?;
    fs::create_dir_all(dot.join("teams"))?;
    fs::write(dot.join(".gitignore"), b"*\n")?;
    fs::write(dot.join("notes.txt"), b"hi")?;
    // Symlinked config.toml and dangling symlink inside `.kalita/`.
    let secret = dir.path().join("secret.toml");
    fs::write(&secret, b"mode = \"auto\"\n")?;
    symlink(&secret, dot.join("config.toml"))?;
    symlink(dir.path().join("does_not_exist"), dot.join("dangling_link"))?;

    let info = inspect_project_kalita(&repo)
        .expect("inspect")
        .expect("some unfamiliar kalita");
    assert_eq!(info.project_root, fs::canonicalize(&repo)?);
    assert!(info.has_config);
    assert!(info.has_memory);
    assert!(info.has_sessions);
    assert!(info.has_teams);
    assert!(!info.is_empty());
    assert_eq!(
        info.other_entries,
        vec![".gitignore", "dangling_link", "notes.txt"]
    );
    assert_eq!(info.symlinks, vec!["config.toml", "dangling_link"]);
    let display = info.to_string();
    assert!(display.contains("config.toml"));
    assert!(display.contains("memory/"));
    assert!(display.contains("sessions/"));
    assert!(display.contains("teams/"));
    assert!(display.contains("symlinks:"));
    Ok(())
}

#[test]
fn trust_gate_fails_closed_non_tty_and_honors_interactive_decisions() -> io::Result<()> {
    let dir = tempdir()?;
    let store = TrustStore::new(dir.path().join("state/kalita/trusted_repos.toml")).unwrap();

    // Fresh repo passes in both non-TTY and TTY without invoking confirmer.
    let fresh = dir.path().join("fresh");
    fs::create_dir(&fresh)?;
    let called = AtomicBool::new(false);
    let outcome = store
        .enforce(&fresh, false, |_| {
            called.store(true, Ordering::SeqCst);
            TrustDecision::Abort
        })
        .expect("fresh proceeds");
    assert_eq!(outcome, TrustOutcome::Fresh);
    assert!(!called.load(Ordering::SeqCst));

    // Pre-existing `.kalita/` (even empty) in untrusted repo fails closed when !is_tty.
    let repo = dir.path().join("foreign");
    fs::create_dir_all(repo.join(".kalita"))?;
    fs::write(repo.join(".kalita/config.toml"), b"mode = \"manual\"\n")?;

    let err = store
        .enforce(&repo, false, |_| {
            called.store(true, Ordering::SeqCst);
            TrustDecision::TrustPersist
        })
        .expect_err("non-tty must fail closed");
    assert!(matches!(
        err,
        TrustError::UntrustedNonInteractive(ref info) if info.has_config
    ));
    assert!(!called.load(Ordering::SeqCst));

    // Interactive Abort fails closed and does not persist.
    let abort_err = store
        .enforce(&repo, true, |_| TrustDecision::Abort)
        .expect_err("abort must fail");
    assert!(matches!(abort_err, TrustError::Rejected(_)));
    assert!(!store.is_trusted(&repo).unwrap());

    // Interactive TrustOnce allows once without persisting.
    let once = store
        .enforce(&repo, true, |info| {
            assert!(info.has_config);
            TrustDecision::TrustOnce
        })
        .expect("trust once");
    assert_eq!(once, TrustOutcome::TrustedOnce);
    assert!(matches!(
        store.check(&repo).unwrap(),
        TrustStatus::Untrusted(_)
    ));

    // Interactive TrustPersist writes canonical root to store; subsequent non-TTY calls pass.
    let persisted = store
        .enforce(&repo, true, |_| TrustDecision::TrustPersist)
        .expect("trust persist");
    assert_eq!(persisted, TrustOutcome::TrustedAndPersisted);
    assert_eq!(store.check(&repo).unwrap(), TrustStatus::Trusted);

    let trusted_non_tty = store
        .enforce(&repo, false, |_| {
            called.store(true, Ordering::SeqCst);
            TrustDecision::Abort
        })
        .expect("trusted repo passes without tty");
    assert_eq!(trusted_non_tty, TrustOutcome::Trusted);
    assert!(!called.load(Ordering::SeqCst));

    // Even for a previously trusted repo, replacing `.kalita` with a symlink fails closed.
    let outside = dir.path().join("outside");
    fs::create_dir(&outside)?;
    fs::remove_dir_all(repo.join(".kalita"))?;
    symlink(&outside, repo.join(".kalita"))?;
    assert!(matches!(
        store.enforce(&repo, false, |_| TrustDecision::TrustOnce),
        Err(TrustError::Symlink { .. })
    ));
    Ok(())
}

#[test]
fn ensure_kalita_gitignore_creates_0600_preserves_edits_and_rejects_symlinks_and_fifos()
-> io::Result<()> {
    let dir = tempdir()?;

    // 1. Fresh `SessionLayout::prepare` creates `.kalita/.gitignore` with `*\n` and mode `0600`.
    let repo_a = dir.path().join("repo_a");
    fs::create_dir(&repo_a)?;
    let _layout = SessionLayout::prepare(&repo_a, "sess1")?;
    let gi_a = repo_a.join(".kalita/.gitignore");
    assert_eq!(fs::read(&gi_a)?, b"*\n");
    assert_eq!(mode_bits(&gi_a)?, 0o600);

    // 2. Existing user-edited `.gitignore` is verified and NOT clobbered.
    let custom = b"*\n!config.toml\n";
    fs::write(&gi_a, custom)?;
    let _layout2 = SessionLayout::prepare(&repo_a, "sess2")?;
    assert_eq!(fs::read(&gi_a)?, custom);
    let returned = ensure_kalita_gitignore(&repo_a)?;
    assert_eq!(returned, gi_a);
    assert_eq!(fs::read(&gi_a)?, custom);

    // 3. Standalone `ensure_kalita_gitignore` creates `.kalita/` (0700) and `.gitignore` (0600).
    let repo_b = dir.path().join("repo_b");
    fs::create_dir(&repo_b)?;
    let gi_b = ensure_kalita_gitignore(&repo_b)?;
    assert_eq!(mode_bits(&repo_b.join(".kalita"))?, 0o700);
    assert_eq!(mode_bits(&gi_b)?, 0o600);
    assert_eq!(fs::read(&gi_b)?, b"*\n");

    // 4. Symlinked `.gitignore` (live target) rejected without modifying target.
    let repo_sym_live = dir.path().join("repo_sym_live");
    fs::create_dir_all(repo_sym_live.join(".kalita"))?;
    let outside = dir.path().join("outside_gi.txt");
    fs::write(&outside, b"keep-me")?;
    symlink(&outside, repo_sym_live.join(".kalita/.gitignore"))?;
    assert!(ensure_kalita_gitignore(&repo_sym_live).is_err());
    assert!(SessionLayout::prepare(&repo_sym_live, "s1").is_err());
    assert_eq!(fs::read(&outside)?, b"keep-me");

    // 5. Dangling symlink at `.gitignore` rejected without creating target.
    let repo_sym_dangling = dir.path().join("repo_sym_dangling");
    fs::create_dir_all(repo_sym_dangling.join(".kalita"))?;
    let missing_target = dir.path().join("should_not_exist");
    symlink(
        &missing_target,
        repo_sym_dangling.join(".kalita/.gitignore"),
    )?;
    assert!(ensure_kalita_gitignore(&repo_sym_dangling).is_err());
    assert!(SessionLayout::prepare(&repo_sym_dangling, "s1").is_err());
    assert!(!missing_target.exists());

    // 6. Directory or FIFO at `.gitignore` rejected without hanging.
    let repo_dir = dir.path().join("repo_dir");
    fs::create_dir_all(repo_dir.join(".kalita/.gitignore"))?;
    assert!(ensure_kalita_gitignore(&repo_dir).is_err());

    let repo_fifo = dir.path().join("repo_fifo");
    fs::create_dir_all(repo_fifo.join(".kalita"))?;
    mkfifo(&repo_fifo.join(".kalita/.gitignore"))?;
    assert!(ensure_kalita_gitignore(&repo_fifo).is_err());
    assert!(SessionLayout::prepare(&repo_fifo, "s1").is_err());
    Ok(())
}
