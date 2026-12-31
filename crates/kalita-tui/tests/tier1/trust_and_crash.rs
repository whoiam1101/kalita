/*!
 * Tier-1 tests for unfamiliar `.kalita/` `TrustPrompt` modal isolation and
 * `Stop::Crash` (`RunStatus::Unknown`) crash-recovery replay banners.
 */
use super::support::*;
use kalita_core::{Record, RunStatus, Stop};
use kalita_tui::{FocusMode, TrustChoice, TrustPromptDto, TuiOptions, UiAction, UiEvent, UiState};
use ratatui::crossterm::event::KeyCode;

#[test]
fn trust_prompt_blocks_input_ignores_paste_and_handles_cyrillic_choices() {
    let dto = TrustPromptDto {
        repo_path: "/tmp/unfamiliar-repo".to_owned(),
        entries: vec![
            "config.toml".to_owned(),
            "sessions/".to_owned(),
            "memory/ [symlink!]".to_owned(),
        ],
        config_summary: "Project config cannot alter secrets, osc52, or $EDITOR.".to_owned(),
    };

    for (input_key, expected) in [
        (key(KeyCode::Char('o')), TrustChoice::TrustOnce),
        (key(KeyCode::Char('щ')), TrustChoice::TrustOnce),
        (key(KeyCode::Char('p')), TrustChoice::TrustPersist),
        (key(KeyCode::Char('з')), TrustChoice::TrustPersist),
        (key(KeyCode::Char('a')), TrustChoice::Abort),
        (key(KeyCode::Char('ф')), TrustChoice::Abort),
        (key(KeyCode::Esc), TrustChoice::Abort),
    ] {
        let mut ui = UiState::new(TuiOptions::default());
        ui.handle_event(UiEvent::TrustPrompt(dto.clone()), 10);
        assert_eq!(ui.effective_focus(), FocusMode::TrustPrompt);

        let rendered = buffer_text(&render_to_buffer(&mut ui, 90, 20));
        assert!(rendered.contains("UNFAMILIAR .kalita/"));
        assert!(rendered.contains("/tmp/unfamiliar-repo"));
        assert!(rendered.contains("memory/ [symlink!]"));

        // Bracketed Paste is completely ignored on TrustPrompt.
        let paste_fx = ui.handle_paste("p\no\na\n", 20);
        assert_eq!(paste_fx.actions, Vec::<UiAction>::new());
        assert!(ui.trust_prompt().is_some());

        let fx = ui.handle_key(input_key, 30);
        assert_eq!(fx.actions, vec![UiAction::TrustDecision(expected)]);
        assert!(ui.trust_prompt().is_none());
        assert_eq!(ui.effective_focus(), FocusMode::Composer);
    }

    // Double-Ctrl+C exits cleanly even from TrustPrompt.
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(UiEvent::TrustPrompt(dto), 10);
    assert!(!ui.handle_key(ctrl('c'), 100).quit);
    let q = ui.handle_key(ctrl('c'), 500);
    assert!(q.quit);
    assert_eq!(q.actions, vec![UiAction::Quit]);
}

#[test]
fn crash_recovery_replay_restores_unknown_command_and_crash_banner() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("deploy", true, 10),
                ask_record(0),
                reply_record(
                    "Running deploy script.",
                    vec![bash_call("c1", "./deploy.sh --prod", Some("deploy.sh"))],
                    usage(8_000, 8_000, 0, Some(0.03)),
                ),
                Record::Begin {
                    ticket: 1,
                    out: "out/1".to_owned(),
                },
                end_record(RunStatus::Unknown),
                Record::Stop {
                    why: Stop::Crash,
                    detail: "process terminated by SIGKILL".to_owned(),
                },
            ],
        },
        100,
    );

    let banner = ui.crash_banner().expect("crash banner restored on replay");
    assert_eq!(banner.command.as_deref(), Some("deploy.sh"));
    assert_eq!(banner.out.as_deref(), Some("out/1"));
    assert!(!ui.needs_animation());

    let buf = render_to_buffer(&mut ui, 100, 24);
    assert_buffer_has_no_forbidden_chars(&buf);
    let text = buffer_text(&buf);
    assert!(text.contains("? deploy.sh · unknown (crash — not rerun · out/1)"));
    assert!(text.contains("[CRASH] deploy.sh: unknown (crash — not rerun) · out/1"));
}
