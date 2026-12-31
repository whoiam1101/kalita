/*!
 * Unit tests for `tui_run`: `TuiOptions` construction from user config +
 * `TuiEnv`, `build_trust_prompt_dto`, `resolve_trust_in_tui` (`Abort`/`Quit`/
 * disconnect/`TrustOnce`/`TrustPersist` with canonical `TempDir`),
 * `establish_fresh_kalita_tui`, and `resolve_final_exit_code` precedence.
 */
use super::{trust::build_trust_prompt_dto, *};
use kalita_host::UnfamiliarKalita;
use kalita_tui::TrustChoice;
use std::{fs, path::PathBuf};
use tempfile::TempDir;

#[test]
fn build_tui_options_gates_subtle_tint_on_truecolor_and_propagates_no_color() {
    let cfg = TuiConfig {
        mouse_capture: false,
        osc52: false,
        subtle_tint: true,
        max_prose_width: 88,
    };

    let no_tc = build_tui_options(
        cfg,
        TuiEnv {
            no_color: true,
            truecolor: false,
            in_tmux: false,
            is_apple_terminal: false,
        },
    );
    assert!(!no_tc.mouse_capture);
    assert!(!no_tc.osc52);
    assert!(!no_tc.subtle_tint, "subtle_tint requires truecolor/24bit");
    assert_eq!(no_tc.max_prose_width, 88);
    assert!(no_tc.no_color);

    let with_tc = build_tui_options(
        cfg,
        TuiEnv {
            no_color: false,
            truecolor: true,
            in_tmux: true,
            is_apple_terminal: false,
        },
    );
    assert!(with_tc.subtle_tint);
    assert!(!with_tc.no_color);
}

#[test]
fn build_trust_prompt_dto_formats_all_discovered_entries_and_summaries() {
    let info = UnfamiliarKalita {
        project_root: PathBuf::from("/tmp/example-repo"),
        has_config: true,
        has_sessions: true,
        has_memory: true,
        has_teams: true,
        other_entries: vec!["extra.txt".to_owned()],
        symlinks: vec!["evil_link".to_owned()],
        truncated_entries: 4,
    };
    let dto = build_trust_prompt_dto(&info);
    assert_eq!(dto.repo_path, "/tmp/example-repo");
    assert_eq!(
        dto.entries,
        vec![
            "config.toml",
            "sessions/",
            "memory/",
            "teams/",
            "extra.txt",
            "symlink: evil_link",
            "... and 4 more",
        ]
    );
    assert!(dto.config_summary.contains("may only tighten limits"));
    assert!(dto.config_summary.contains("will not auto-resume"));

    let no_cfg = UnfamiliarKalita {
        project_root: PathBuf::from("/tmp/empty-repo"),
        ..UnfamiliarKalita::default()
    };
    let dto2 = build_trust_prompt_dto(&no_cfg);
    assert_eq!(dto2.entries, Vec::<String>::new());
    assert!(dto2.config_summary.contains("No .kalita/config.toml"));
}

#[test]
fn resolve_trust_in_tui_handles_all_decisions_and_persists_canonical_root()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = fs::canonicalize(dir.path())?;
    let store = TrustStore::new(root.join("state").join("trusted_repos.toml"))?;
    let repo = root.join("repo");
    fs::create_dir_all(repo.join(".kalita"))?;
    let canonical_repo = fs::canonicalize(&repo)?;

    let status = store.check(&canonical_repo)?;
    assert!(matches!(status, TrustStatus::Untrusted(_)));

    // 1. Fresh and Trusted short-circuit without emitting TrustPrompt.
    let (ui_tx, ui_rx) = mpsc::channel();
    let (_act_tx, act_rx) = mpsc::channel();
    assert!(matches!(
        resolve_trust_in_tui(TrustStatus::Fresh, &store, &ui_tx, &act_rx),
        Ok(TrustOutcome::Fresh)
    ));
    assert!(matches!(
        resolve_trust_in_tui(TrustStatus::Trusted, &store, &ui_tx, &act_rx),
        Ok(TrustOutcome::Trusted)
    ));
    assert!(ui_rx.try_recv().is_err());

    // 2. Abort, Quit, and disconnected channel all refuse cleanly.
    for action in [
        Some(UiAction::TrustDecision(TrustChoice::Abort)),
        Some(UiAction::Quit),
        None,
    ] {
        let (tx, rx) = mpsc::channel();
        let (a_tx, a_rx) = mpsc::channel();
        if let Some(act) = action {
            a_tx.send(act)?;
        }
        drop(a_tx);
        let res = resolve_trust_in_tui(status.clone(), &store, &tx, &a_rx);
        assert!(matches!(res, Err(TrustFlowAbort::Refused)));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::TrustPrompt(_))));
    }

    // 3. TrustOnce permits run without persisting to trust store (ignores Suspend first).
    {
        let (tx, rx) = mpsc::channel();
        let (a_tx, a_rx) = mpsc::channel();
        a_tx.send(UiAction::Suspend)?;
        a_tx.send(UiAction::TrustDecision(TrustChoice::TrustOnce))?;
        let res = resolve_trust_in_tui(status.clone(), &store, &tx, &a_rx);
        assert!(matches!(res, Ok(TrustOutcome::TrustedOnce)));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::TrustPrompt(_))));
        assert!(!store.is_trusted(&canonical_repo)?);
    }

    // 4. TrustPersist records canonical repo root in trust store.
    {
        let (tx, rx) = mpsc::channel();
        let (a_tx, a_rx) = mpsc::channel();
        a_tx.send(UiAction::TrustDecision(TrustChoice::TrustPersist))?;
        let res = resolve_trust_in_tui(status, &store, &tx, &a_rx);
        assert!(matches!(res, Ok(TrustOutcome::TrustedAndPersisted)));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::TrustPrompt(_))));
        assert!(store.is_trusted(&canonical_repo)?);
    }
    Ok(())
}

#[test]
fn establish_fresh_kalita_tui_creates_dir_and_records_trust()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = fs::canonicalize(dir.path())?;
    let store = TrustStore::new(root.join("state").join("trusted_repos.toml"))?;
    let repo = root.join("fresh_repo");
    fs::create_dir_all(&repo)?;
    let canonical_repo = fs::canonicalize(&repo)?;

    let user_cfg = kalita_host::parse_user_config(
        r#"
default_endpoint = "local"
[endpoint.local]
format = "anthropic"
base_url = "http://127.0.0.1:8080"
model = "test-model"
window = 100000
"#,
    )?;
    let resolved = kalita_host::resolve_config(&user_cfg, None, None)?;
    let mut eff = EffectiveConfig {
        resolved,
        mode: ApprovalMode::Auto,
    };
    let (ui_tx, _ui_rx) = mpsc::channel();
    let (_act_tx, act_rx) = mpsc::channel();

    let res = establish_fresh_kalita_tui(
        &canonical_repo,
        &store,
        &RunOptions::default(),
        &mut eff,
        &ui_tx,
        &act_rx,
    );
    assert!(res.is_ok());
    assert!(canonical_repo.join(".kalita").is_dir());
    assert!(store.is_trusted(&canonical_repo)?);
    Ok(())
}

#[test]
fn establish_fresh_kalita_tui_fails_closed_on_preexisting_untrusted_dir_race()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = fs::canonicalize(dir.path())?;
    let store = TrustStore::new(root.join("state").join("trusted_repos.toml"))?;
    let repo = root.join("raced_repo");
    fs::create_dir_all(repo.join(".kalita"))?;
    let canonical_repo = fs::canonicalize(&repo)?;

    let user_cfg = kalita_host::parse_user_config(
        r#"
default_endpoint = "local"
[endpoint.local]
format = "anthropic"
base_url = "http://127.0.0.1:8080"
model = "test-model"
window = 100000
"#,
    )?;
    let resolved = kalita_host::resolve_config(&user_cfg, None, None)?;

    // Both explicit Abort and closed action channel fail closed and leave repo untrusted.
    for send_abort in [true, false] {
        let mut eff = EffectiveConfig {
            resolved: resolved.clone(),
            mode: ApprovalMode::Auto,
        };
        let (ui_tx, ui_rx) = mpsc::channel();
        let (act_tx, act_rx) = mpsc::channel();
        if send_abort {
            act_tx.send(UiAction::TrustDecision(TrustChoice::Abort))?;
        }
        drop(act_tx);

        let res = establish_fresh_kalita_tui(
            &canonical_repo,
            &store,
            &RunOptions::default(),
            &mut eff,
            &ui_tx,
            &act_rx,
        );
        assert!(matches!(res, Err(TrustFlowAbort::Refused)));
        assert!(matches!(ui_rx.try_recv(), Ok(UiEvent::TrustPrompt(_))));
        assert!(!store.is_trusted(&canonical_repo)?);
    }
    Ok(())
}

#[test]
fn resolve_final_exit_code_prioritizes_tty_errors_panics_and_signals() {
    // 1. Terminal I/O error beats shutdown-induced EXIT_REFUSED during TrustPrompt.
    let tty_err: io::Result<TuiExit> = Err(io::Error::other("broken tty"));
    let (code, msg) = resolve_final_exit_code(&tty_err, Some(EXIT_REFUSED), None, false);
    assert_eq!(code, EXIT_ERROR);
    assert!(msg.as_deref().is_some_and(|m| m.contains("broken tty")));

    // 2. SIGTERM/SIGHUP beats shutdown-induced EXIT_REFUSED during TrustPrompt.
    let term = Ok(TuiExit::Terminated(15));
    let (code, msg) = resolve_final_exit_code(&term, Some(EXIT_REFUSED), None, false);
    assert_eq!(code, 143);
    assert!(msg.is_none());

    // 3. Background orchestrator panic NEVER returns EXIT_OK (always EXIT_ERROR = 1).
    let (code, msg) = resolve_final_exit_code(&Ok(TuiExit::ChannelClosed), None, None, true);
    assert_eq!(code, EXIT_ERROR);
    assert!(msg.as_deref().is_some_and(|m| m.contains("panicked")));
    let (code2, _) = resolve_final_exit_code(&Ok(TuiExit::Quit), None, None, true);
    assert_eq!(code2, EXIT_ERROR);

    // 4. Explicit operator Abort or Quit during TrustPrompt preserves EXIT_REFUSED (2).
    assert_eq!(
        resolve_final_exit_code(&Ok(TuiExit::ChannelClosed), Some(EXIT_REFUSED), None, false),
        (EXIT_REFUSED, None)
    );
    assert_eq!(
        resolve_final_exit_code(&Ok(TuiExit::Quit), Some(EXIT_REFUSED), None, false),
        (EXIT_REFUSED, None)
    );

    // 5. Orchestrator error surfaces EXIT_ERROR + error message.
    assert_eq!(
        resolve_final_exit_code(
            &Ok(TuiExit::ChannelClosed),
            Some(EXIT_ERROR),
            Some("bad config"),
            false,
        ),
        (EXIT_ERROR, Some("bad config".to_owned()))
    );

    // 6. Clean Quit returns EXIT_OK (0).
    assert_eq!(
        resolve_final_exit_code(&Ok(TuiExit::Quit), None, None, false),
        (EXIT_OK, None)
    );
}
