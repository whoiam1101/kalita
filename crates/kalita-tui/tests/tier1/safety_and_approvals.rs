/*!
 * Tier-1 operator safety tests: non-stealing `manual` approval queue, 400 ms
 * queue-swap & card-switch guard, `Esc` collapse without `Deny`, pastejacking
 * defense on `Approval` and `TrustPrompt`, Cyrillic modal choices, and
 * `Stop::Crash` (`RunStatus::Unknown`) recovery banner.
 */
use super::support::*;
use kalita_core::Record;
use kalita_tui::{
    ApprovalOutcome, ApprovalPromptDto, ApproveDecision, FocusMode, QUEUE_SWAP_GUARD_MS,
    TrustPromptDto, TuiOptions, UiAction, UiEvent, UiState,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

fn key_ex(code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind,
        state: KeyEventState::NONE,
    }
}

fn approval_dto(id: u64, ticket: u64, cmd: &str) -> ApprovalPromptDto {
    ApprovalPromptDto {
        approval_id: id,
        ticket,
        command: cmd.to_owned(),
        hidden_chars: false,
        reason: "manual mode".to_owned(),
        truncated: false,
    }
}

#[test]
fn approval_arrival_never_steals_focus_on_empty_or_non_empty_composer() {
    // Case 1: empty composer — typing 'y' must NEVER approve!
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(UiEvent::Meta(manual_meta()), 10);
    assert!(ui.composer().is_empty());

    ui.handle_event(
        UiEvent::ApprovalRequested(approval_dto(1, 1, "rm -rf build/")),
        20,
    );
    assert_eq!(ui.effective_focus(), FocusMode::Composer);

    let fx = ui.handle_key(key(KeyCode::Char('y')), 30);
    assert!(fx.actions.is_empty(), "empty composer 'y' must not approve");
    assert_eq!(ui.composer().text(), "y");
    assert_eq!(ui.approvals().len(), 1);

    // Compact pending banner renders above status bar.
    let text = buffer_text(&render_to_buffer(&mut ui, 90, 20));
    assert!(text.contains("[APPROVAL 1/1]"));
    assert!(text.contains("rm -rf build/"));
    assert!(text.contains("Ctrl+R review"));

    // Case 2: non-empty composer — second arrival still never steals focus.
    ui.handle_event(
        UiEvent::ApprovalRequested(approval_dto(2, 2, "git push --force")),
        40,
    );
    assert_eq!(ui.effective_focus(), FocusMode::Composer);
    let fx2 = ui.handle_key(key(KeyCode::Char('e')), 50);
    assert_eq!(fx2.actions, Vec::<UiAction>::new());
    assert_eq!(ui.composer().text(), "ye");
}

#[test]
fn approval_review_esc_collapses_without_denying_and_wysiwyg_escapes_hidden_chars() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(UiEvent::Meta(manual_meta()), 10);
    // Inject raw ESC and BiDi RLO to verify defensive WYSIWYG re-escaping.
    let mut dto = approval_dto(10, 3, "echo \x1b[31mhi\u{202e}bye");
    dto.truncated = true;
    ui.handle_event(UiEvent::ApprovalRequested(dto), 20);

    // Open review card explicitly via Cyrillic Ctrl+К ('Ctrl+R').
    ui.handle_key(ctrl('к'), 30);
    assert_eq!(ui.effective_focus(), FocusMode::ApprovalReview);

    let card_buf = render_to_buffer(&mut ui, 100, 20);
    assert_buffer_has_no_forbidden_chars(&card_buf);
    let card_text = buffer_text(&card_buf);
    assert!(card_text.contains("[APPROVAL 1/1]"));
    assert!(card_text.contains("[! hidden chars]"));
    assert!(card_text.contains("[truncated]"));
    assert!(card_text.contains("\\x1b"));
    assert!(card_text.contains("\\u{202e}"));

    // Pastejacking attempt in ApprovalReview is completely ignored.
    let paste_fx = ui.handle_paste("y\nn\n\x1b[201~y", 40);
    assert_eq!(paste_fx.actions, Vec::<UiAction>::new());
    assert_eq!(ui.approvals().len(), 1);
    assert!(ui.composer().is_empty());

    // Esc collapses card back to Composer WITHOUT emitting Deny.
    let esc_fx = ui.handle_key(key(KeyCode::Esc), 50);
    assert_eq!(esc_fx.actions, Vec::<UiAction>::new());
    assert_eq!(ui.effective_focus(), FocusMode::Composer);
    assert_eq!(ui.approvals().len(), 1);

    // Reopen and Deny via Cyrillic 'т' ('n').
    ui.handle_key(ctrl('r'), 60);
    let deny_fx = ui.handle_key(key(KeyCode::Char('т')), 70);
    assert_eq!(
        deny_fx.actions,
        vec![UiAction::Approve {
            approval_id: 10,
            decision: ApproveDecision::Deny
        }]
    );
    assert_eq!(ui.effective_focus(), FocusMode::Composer);
}

#[test]
fn approval_queue_swap_and_arrow_switch_enforce_400ms_guard() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(UiEvent::Meta(manual_meta()), 10);
    ui.handle_event(
        UiEvent::ApprovalRequested(approval_dto(1, 1, "cmd-one")),
        20,
    );
    ui.handle_event(
        UiEvent::ApprovalRequested(approval_dto(2, 2, "cmd-two")),
        21,
    );
    ui.handle_event(
        UiEvent::ApprovalRequested(approval_dto(3, 3, "cmd-three")),
        22,
    );

    ui.handle_key(ctrl('r'), 100);
    assert_eq!(ui.effective_focus(), FocusMode::ApprovalReview);
    assert_eq!(ui.approvals().current().expect("card 1").approval_id, 1);

    // Card 1 resolves externally (timeout) -> shifts to card 2 and arms 400 ms guard!
    ui.handle_event(
        UiEvent::ApprovalResolved {
            approval_id: 1,
            outcome: ApprovalOutcome::TimedOut,
        },
        1000,
    );
    assert_eq!(ui.approvals().current().expect("card 2").approval_id, 2);
    assert!(ui.needs_animation());

    // At +0 ms and +399 ms, both 'y' and 'n' are disarmed.
    assert_eq!(
        ui.handle_key(key(KeyCode::Char('y')), 1000).actions,
        Vec::<UiAction>::new()
    );
    assert_eq!(
        ui.handle_key(key(KeyCode::Char('n')), 1000 + QUEUE_SWAP_GUARD_MS - 1)
            .actions,
        Vec::<UiAction>::new()
    );
    assert_eq!(ui.approvals().len(), 2);

    // Switch cards with Right arrow at t = 2000 -> arms a fresh 400 ms guard on card 3.
    ui.handle_key(key(KeyCode::Right), 2000);
    assert_eq!(ui.approvals().current().expect("card 3").approval_id, 3);
    assert_eq!(
        ui.handle_key(key(KeyCode::Char('н')), 2000 + QUEUE_SWAP_GUARD_MS - 1)
            .actions,
        Vec::<UiAction>::new()
    );

    // At +400 ms, Cyrillic 'н' ('y') succeeds for card 3.
    let allow_fx = ui.handle_key(key(KeyCode::Char('н')), 2000 + QUEUE_SWAP_GUARD_MS);
    assert_eq!(
        allow_fx.actions,
        vec![UiAction::Approve {
            approval_id: 3,
            decision: ApproveDecision::AllowOnce
        }]
    );
    assert_eq!(ui.approvals().len(), 1);
    assert_eq!(ui.approvals().current().expect("card 2").approval_id, 2);
}

#[test]
fn pre_ctrl_r_resolve_race_and_decide_current_arm_400ms_guard() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(UiEvent::Meta(manual_meta()), 10);
    ui.handle_event(UiEvent::ApprovalRequested(approval_dto(1, 1, "first")), 20);
    ui.handle_event(UiEvent::ApprovalRequested(approval_dto(2, 2, "second")), 21);
    ui.handle_event(UiEvent::ApprovalRequested(approval_dto(3, 3, "third")), 22);

    // Card 1 resolves BEFORE operator opens Ctrl+R: guard arms unconditionally,
    // while calm Idle outside ApprovalReview stays 0 FPS!
    ui.handle_event(
        UiEvent::ApprovalResolved {
            approval_id: 1,
            outcome: ApprovalOutcome::TimedOut,
        },
        1000,
    );
    assert_eq!(ui.effective_focus(), FocusMode::Composer);
    assert!(!ui.needs_animation());

    // Operator opens Ctrl+R 100 ms later and hits 'y': still disarmed by 400 ms guard!
    ui.handle_key(ctrl('r'), 1100);
    assert!(ui.needs_animation());
    assert_eq!(
        ui.handle_key(key(KeyCode::Char('y')), 1150).actions,
        Vec::<UiAction>::new()
    );
    assert_eq!(ui.approvals().len(), 2);

    // At 1400 ms guard expires -> approving card 2 succeeds AND arms guard for card 3!
    let ok2 = ui.handle_key(key(KeyCode::Char('y')), 1400);
    assert_eq!(
        ok2.actions,
        vec![UiAction::Approve {
            approval_id: 2,
            decision: ApproveDecision::AllowOnce
        }]
    );
    assert_eq!(
        ui.handle_key(key(KeyCode::Char('y')), 1799).actions,
        Vec::<UiAction>::new()
    );
    let ok3 = ui.handle_key(key(KeyCode::Char('y')), 1800);
    assert_eq!(
        ok3.actions,
        vec![UiAction::Approve {
            approval_id: 3,
            decision: ApproveDecision::AllowOnce
        }]
    );
    assert_eq!(ui.effective_focus(), FocusMode::Composer);
}

#[test]
fn approval_removed_other_left_wrap_empty_ctrl_r_and_outcome_notices() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(UiEvent::Meta(manual_meta()), 10);

    // Ctrl+R on empty queue stays in Composer with factual notice.
    ui.handle_key(ctrl('r'), 20);
    assert_eq!(ui.effective_focus(), FocusMode::Composer);
    assert_eq!(ui.active_notice(), Some("no pending approvals"));

    ui.handle_event(UiEvent::ApprovalRequested(approval_dto(10, 1, "c1")), 30);
    ui.handle_event(UiEvent::ApprovalRequested(approval_dto(20, 2, "c2")), 31);
    ui.handle_event(UiEvent::ApprovalRequested(approval_dto(30, 3, "c3")), 32);
    ui.handle_key(ctrl('r'), 40);

    // Left from index 0 wraps to last card (30); then Right wraps to 10; then Right -> 20.
    ui.handle_key(key(KeyCode::Left), 50);
    assert_eq!(ui.approvals().current().expect("30").approval_id, 30);
    ui.handle_key(key(KeyCode::Right), 60);
    assert_eq!(ui.approvals().current().expect("10").approval_id, 10);
    ui.handle_key(key(KeyCode::Right), 70);
    assert_eq!(ui.approvals().current().expect("20").approval_id, 20);

    // Removing card BEFORE selected (10) keeps selected on 20; removing AFTER (30) keeps 20.
    ui.handle_event(
        UiEvent::ApprovalResolved {
            approval_id: 10,
            outcome: ApprovalOutcome::Cancelled,
        },
        500,
    );
    assert_eq!(ui.approvals().current().expect("still 20").approval_id, 20);
    assert_eq!(ui.active_notice(), Some("approval cancelled"));

    ui.handle_event(
        UiEvent::ApprovalResolved {
            approval_id: 30,
            outcome: ApprovalOutcome::Exited,
        },
        600,
    );
    assert_eq!(ui.approvals().current().expect("still 20").approval_id, 20);
    assert_eq!(ui.active_notice(), Some("approval closed"));

    // Resolving final card returns to Composer with notice.
    ui.handle_event(
        UiEvent::ApprovalResolved {
            approval_id: 20,
            outcome: ApprovalOutcome::TimedOut,
        },
        700,
    );
    assert_eq!(ui.effective_focus(), FocusMode::Composer);
    assert_eq!(ui.active_notice(), Some("approval timed out"));
}

#[test]
fn narrow_30_col_approval_badges_modal_scroll_clamping_and_repeat_ignored() {
    let mut ui = UiState::new(TuiOptions::default());
    let mut dto = approval_dto(1, 1, &format!("echo \x1b[31m\n{}", "line\n".repeat(3)));
    dto.truncated = true;
    ui.handle_event(UiEvent::ApprovalRequested(dto), 10);
    ui.handle_key(ctrl('r'), 20);

    // At 30 cols, BOTH [! hidden chars] and [truncated] remain visible on dedicated header line.
    let narrow = buffer_text(&render_to_buffer(&mut ui, 30, 14));
    assert!(narrow.contains("[! hidden chars]"), "{narrow}");
    assert!(narrow.contains("[truncated]"), "{narrow}");

    // Overshooting scroll_down clamps cleanly against rendered max_scroll (no dead scroll).
    for _ in 0..20 {
        ui.handle_key(key(KeyCode::PageDown), 30);
    }
    assert!(ui.approvals().scroll() <= 4);

    // KeyEventKind::Repeat on 'y' in ApprovalReview is ignored.
    let rep_y = key_ex(KeyCode::Char('y'), KeyModifiers::NONE, KeyEventKind::Repeat);
    assert_eq!(ui.handle_key(rep_y, 500).actions, Vec::<UiAction>::new());
    assert_eq!(ui.approvals().len(), 1);

    // TrustPrompt wrapped entries scroll beyond entries.len() on narrow panes and ignore Repeat.
    ui.handle_event(
        UiEvent::TrustPrompt(TrustPromptDto {
            repo_path: "/repo".to_owned(),
            entries: vec!["a".repeat(90), "b".repeat(90)],
            config_summary: "summary".to_owned(),
        }),
        600,
    );
    let _ = render_to_buffer(&mut ui, 30, 10);
    ui.handle_key(key(KeyCode::Down), 610);
    ui.handle_key(key(KeyCode::Down), 620);
    assert!(ui.trust_prompt().expect("trust").scroll >= 2);

    let rep_o = key_ex(KeyCode::Char('o'), KeyModifiers::NONE, KeyEventKind::Repeat);
    assert_eq!(ui.handle_key(rep_o, 630).actions, Vec::<UiAction>::new());
    assert!(ui.trust_prompt().is_some());
}

#[test]
fn approval_24_col_two_line_badges_and_payload_update_guard() {
    let mut ui = UiState::new(TuiOptions::default());
    let mut dto = approval_dto(7, 1, "echo \x1b[31mhi\nline2\nline3\nline4");
    dto.truncated = true;
    ui.handle_event(UiEvent::ApprovalRequested(dto.clone()), 10);
    ui.handle_key(ctrl('r'), 20);
    ui.handle_key(key(KeyCode::Down), 25);

    // At 24x6 (even with a transient notice active), both dedicated badge lines remain visible.
    ui.handle_key(ctrl('c'), 30);
    let buf24 = render_to_buffer(&mut ui, 24, 6);
    assert_buffer_has_no_forbidden_chars(&buf24);
    let text24 = buffer_text(&buf24);
    assert!(text24.contains("[! hidden chars]"), "{text24}");
    assert!(text24.contains("[truncated]"), "{text24}");

    // Updating selected approval_id's payload resets scroll and arms 400 ms guard.
    let mut updated = dto;
    updated.command = "rm -rf /tmp/changed".to_owned();
    ui.handle_event(UiEvent::ApprovalRequested(updated), 1000);
    assert_eq!(ui.approvals().scroll(), 0);
    assert_eq!(
        ui.handle_key(key(KeyCode::Char('y')), 1399).actions,
        Vec::<UiAction>::new()
    );
    assert_eq!(
        ui.handle_key(key(KeyCode::Char('n')), 1400).actions,
        vec![UiAction::Approve {
            approval_id: 7,
            decision: ApproveDecision::Deny
        }]
    );
}

#[test]
fn super_hyper_meta_and_repeat_modifiers_ignored_across_modes() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: manual_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("work", true, 5),
                ask_record(0),
            ],
        },
        5,
    );
    ui.handle_event(
        UiEvent::ApprovalRequested(approval_dto(7, 1, "echo hi")),
        10,
    );
    ui.handle_key(ctrl('r'), 20);

    // Ctrl+Alt+R and Repeat Ctrl+R do not dismiss ApprovalReview.
    let ctrl_alt_r = key_ex(
        KeyCode::Char('r'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
        KeyEventKind::Press,
    );
    let rep_ctrl_r = key_ex(
        KeyCode::Char('r'),
        KeyModifiers::CONTROL,
        KeyEventKind::Repeat,
    );
    ui.handle_key(ctrl_alt_r, 40);
    ui.handle_key(rep_ctrl_r, 45);
    assert_eq!(ui.effective_focus(), FocusMode::ApprovalReview);

    // SUPER/HYPER/META combined with Ctrl+C/Z/L/R/X/Y and Esc are ignored across all modes.
    let extra_mods = [KeyModifiers::SUPER, KeyModifiers::HYPER, KeyModifiers::META];
    let chords = [
        (KeyCode::Char('c'), KeyModifiers::CONTROL),
        (KeyCode::Char('z'), KeyModifiers::CONTROL),
        (KeyCode::Char('l'), KeyModifiers::CONTROL),
        (KeyCode::Char('r'), KeyModifiers::CONTROL),
        (KeyCode::Char('x'), KeyModifiers::CONTROL),
        (KeyCode::Char('y'), KeyModifiers::CONTROL),
        (KeyCode::Esc, KeyModifiers::NONE),
    ];
    for (transition, expected_focus) in [
        (None, FocusMode::ApprovalReview),
        (Some(key(KeyCode::Esc)), FocusMode::Composer),
        (Some(ctrl('x')), FocusMode::StreamBrowse),
    ] {
        if let Some(k) = transition {
            ui.handle_key(k, 100);
        }
        for extra in extra_mods {
            for (code, base) in chords {
                let fx = ui.handle_key(key_ex(code, base | extra, KeyEventKind::Press), 110);
                assert_eq!(fx, kalita_tui::UiEffects::default());
            }
        }
        assert_eq!(ui.effective_focus(), expected_focus);
    }

    // Tiny pane ignores SUPER/HYPER/META/Alt Esc; global Ctrl+C/Z ignore Repeat.
    ui.handle_resize(20, 5);
    for m in [
        KeyModifiers::SUPER,
        KeyModifiers::HYPER,
        KeyModifiers::META,
        KeyModifiers::ALT,
    ] {
        let fx = ui.handle_key(key_ex(KeyCode::Esc, m, KeyEventKind::Press), 200);
        assert_eq!(fx, kalita_tui::UiEffects::default());
    }
    assert!(!ui.handle_key(ctrl('c'), 300).quit);
    assert!(
        !ui.handle_key(
            key_ex(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
                KeyEventKind::Repeat
            ),
            350
        )
        .quit
    );
    assert_eq!(
        ui.handle_key(
            key_ex(
                KeyCode::Char('z'),
                KeyModifiers::CONTROL,
                KeyEventKind::Repeat
            ),
            400
        )
        .actions,
        Vec::<UiAction>::new()
    );
}
