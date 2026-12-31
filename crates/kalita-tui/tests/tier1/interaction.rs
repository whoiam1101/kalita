/*!
 * Tier-1 interaction tests: Stream Browse Mode (`Ctrl+X` / Cyrillic `Ctrl+Ч`,
 * single-key bindings), smart auto-scroll (`↓ new output`), `State.inbox`
 * `[queued: N]`, double-`Ctrl+C`, `Ctrl+Z`, `F2`, `Ctrl+L`, mouse wheel/click,
 * `Ctrl+Y` `OSC 52`, and 0 FPS idle (`needs_animation() == false`).
 */
use super::support::*;
use kalita_core::{Record, RunStatus, Stop, ports::Event};
use kalita_tui::{FocusMode, TuiOptions, UiAction, UiEvent, UiState, encode_base64};
use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn stream_browse_mode_supports_qwerty_and_cyrillic_keys_expand_and_osc52_copy() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("run test", true, 10),
                ask_record(0),
                reply_record(
                    "Running tests now.",
                    vec![bash_call("c1", "cargo test", Some("cargo test"))],
                    usage(10_000, 10_000, 9_000, Some(0.04)),
                ),
                Record::Begin {
                    ticket: 1,
                    out: "out/1".to_owned(),
                },
            ],
        },
        100,
    );
    ui.handle_event(
        UiEvent::CommandOutput {
            ticket: 1,
            chunk: "test alpha ... ok\ntest beta ... ok\n".to_owned(),
            truncated_bytes: 0,
        },
        120,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![
            end_record(RunStatus::Ok),
            Record::Stop {
                why: Stop::Done,
                detail: String::new(),
            },
        ])),
        150,
    );

    // Command block is collapsed on Ok.
    let before = buffer_text(&render_to_buffer(&mut ui, 80, 20));
    assert!(!before.contains("test alpha ... ok"));

    // Enter Stream Browse via Cyrillic Ctrl+Ч.
    ui.handle_key(ctrl('ч'), 200);
    assert_eq!(ui.effective_focus(), FocusMode::StreamBrowse);

    // Last block is the command block; toggle expand via Cyrillic 'у' ('e').
    ui.handle_key(key(KeyCode::Char('у')), 210);
    let expanded = buffer_text(&render_to_buffer(&mut ui, 80, 20));
    assert!(expanded.contains("test alpha ... ok"));
    assert!(expanded.contains("▎ "));

    // Copy selected command block via Cyrillic 'н' ('y').
    let copy_fx = ui.handle_key(key(KeyCode::Char('н')), 220);
    let seq = copy_fx.osc52.expect("osc52 sequence from browse y");
    assert!(seq.starts_with("\x1b]52;c;"));
    assert!(!seq.contains("52;c;?"));

    // Navigate up to assistant reply via Cyrillic 'л' ('k') and down via 'о' ('j').
    let cmd_id = ui.browse_selected().expect("selected cmd");
    ui.handle_key(key(KeyCode::Char('л')), 230);
    let prev_id = ui.browse_selected().expect("selected prev");
    assert!(prev_id < cmd_id);
    ui.handle_key(key(KeyCode::Char('о')), 240);
    assert_eq!(ui.browse_selected(), Some(cmd_id));

    // Jump top ('п'/'g') and bottom ('П'/'G'), then exit with Cyrillic 'ш' ('i').
    ui.handle_key(key(KeyCode::Char('п')), 250);
    assert_eq!(ui.browse_selected(), Some(ui.blocks()[0].id));
    ui.handle_key(key(KeyCode::Char('П')), 260);
    assert_eq!(
        ui.browse_selected(),
        Some(ui.blocks().last().expect("last").id)
    );
    ui.handle_key(key(KeyCode::Char('ш')), 270);
    assert_eq!(ui.effective_focus(), FocusMode::Composer);
}

#[test]
fn smart_auto_scroll_unsticks_shows_new_output_pill_and_resticks_at_bottom() {
    let mut ui = UiState::new(TuiOptions::default());
    let mut replay = vec![Record::Open(sample_session())];
    for i in 0..30u64 {
        replay.push(user_record(&format!("message {i}"), true, i * 10));
    }
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay,
        },
        400,
    );

    let _ = render_to_buffer(&mut ui, 80, 16);
    assert!(ui.scroll().stuck_to_bottom);

    // Scroll up: unsticks auto-scroll.
    ui.handle_key(key(KeyCode::PageUp), 410);
    assert!(!ui.scroll().stuck_to_bottom);
    assert!(!ui.scroll().has_new_output);

    // New output arrives while unstuck: shows `↓ new output`.
    ui.handle_event(
        UiEvent::Core(Event::Problem("new event arrived".to_owned())),
        420,
    );
    assert!(ui.scroll().has_new_output);
    let unstuck_text = buffer_text(&render_to_buffer(&mut ui, 80, 16));
    assert!(unstuck_text.contains("↓ new output"));

    // Scroll back down to bottom via mouse wheel: re-sticks and clears pill.
    for _ in 0..10 {
        ui.handle_mouse(mouse(MouseEventKind::ScrollDown, 10, 5), 430);
    }
    assert!(ui.scroll().stuck_to_bottom);
    assert!(!ui.scroll().has_new_output);
    let restuck_text = buffer_text(&render_to_buffer(&mut ui, 80, 16));
    assert!(!restuck_text.contains("↓ new output"));
    assert!(restuck_text.contains("new event arrived"));

    // Mouse wheel up also unsticks cleanly.
    ui.handle_mouse(mouse(MouseEventKind::ScrollUp, 10, 5), 440);
    assert!(!ui.scroll().stuck_to_bottom);
}

#[test]
fn queued_inbox_displays_count_and_latest_preview_while_busy() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("initial task", true, 10),
                ask_record(0),
            ],
        },
        100,
    );

    // Typing and submitting while Asking emits SubmitText; core Save puts it in inbox.
    ui.handle_paste("follow up task", 110);
    let submit_fx = ui.handle_key(key(KeyCode::Enter), 120);
    assert_eq!(
        submit_fx.actions,
        vec![UiAction::SubmitText {
            text: "follow up task".to_owned()
        }]
    );

    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![user_record("follow up task", true, 125)])),
        125,
    );
    assert_eq!(ui.queued_count(), 1);
    let busy_text = buffer_text(&render_to_buffer(&mut ui, 80, 20));
    assert!(busy_text.contains("[queued: 1] follow up task"));

    // Settling via Reply + Ask clears the queued indicator.
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![
            reply_record("done first", vec![], usage(5_000, 5_000, 0, Some(0.01))),
            ask_record(1),
        ])),
        200,
    );
    assert_eq!(ui.queued_count(), 0);
    let settled_text = buffer_text(&render_to_buffer(&mut ui, 80, 20));
    assert!(!settled_text.contains("[queued:"));
}

#[test]
fn double_ctrl_c_window_clears_composer_first_and_exits_within_2000ms() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_paste("unsent draft", 10);
    assert!(!ui.composer().is_empty());

    // First Ctrl+C clears non-empty composer and shows notice without quitting.
    let fx1 = ui.handle_key(ctrl('c'), 1000);
    assert!(!fx1.quit);
    assert_eq!(fx1.actions, Vec::<UiAction>::new());
    assert!(ui.composer().is_empty());
    assert_eq!(ui.active_notice(), Some("Press Ctrl+C again to exit"));

    // Second Ctrl+C after 2001 ms does NOT quit (window expired).
    let fx2 = ui.handle_key(ctrl('c'), 3001);
    assert!(!fx2.quit);
    assert_eq!(fx2.actions, Vec::<UiAction>::new());

    // Typing any other key disarms pending window.
    ui.handle_key(key(KeyCode::Char('x')), 3100);
    let fx3 = ui.handle_key(ctrl('c'), 3200);
    assert!(!fx3.quit);
    assert!(ui.composer().is_empty());

    // Second Ctrl+C (Cyrillic Ctrl+С) within 2000 ms emits Quit.
    let fx4 = ui.handle_key(ctrl('с'), 4500);
    assert!(fx4.quit);
    assert_eq!(fx4.actions, vec![UiAction::Quit]);
}

#[test]
fn ctrl_z_suspend_ctrl_l_redraw_f2_mouse_toggle_ctrl_y_and_zero_fps_idle() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("hello", true, 10),
                ask_record(0),
                reply_record(
                    "Final answer",
                    vec![bash_call("c1", "echo hi", Some("echo hi"))],
                    usage(1_000, 1_000, 0, Some(0.01)),
                ),
                Record::Begin {
                    ticket: 1,
                    out: "out/1".to_owned(),
                },
            ],
        },
        100,
    );
    // While Running, needs_animation() is true.
    assert!(ui.needs_animation());

    ui.handle_event(
        UiEvent::CommandOutput {
            ticket: 1,
            chunk: "clicked output\n".to_owned(),
            truncated_bytes: 0,
        },
        110,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![
            end_record(RunStatus::Ok),
            Record::Stop {
                why: Stop::Done,
                detail: String::new(),
            },
        ])),
        120,
    );
    // In calm Idle, needs_animation() MUST be false (0 FPS).
    assert!(!ui.needs_animation());

    // Ctrl+Z (Cyrillic Ctrl+Я) requests Suspend; ResumedFromSuspend forces clear.
    let z_fx = ui.handle_key(ctrl('я'), 130);
    assert_eq!(z_fx.actions, vec![UiAction::Suspend]);
    let resume_fx = ui.handle_event(UiEvent::ResumedFromSuspend, 140);
    assert!(resume_fx.force_clear);

    // Ctrl+L (Cyrillic Ctrl+Д) requests force_clear.
    let l_fx = ui.handle_key(ctrl('д'), 150);
    assert!(l_fx.force_clear);

    // Ctrl+Y (Cyrillic Ctrl+Н) copies last assistant reply via OSC 52.
    let y_fx = ui.handle_key(ctrl('н'), 160);
    assert_eq!(
        y_fx.osc52.as_deref(),
        Some(format!("\x1b]52;c;{}\x07", encode_base64(b"Final answer")).as_str())
    );

    // Mouse left-click on collapsed command row toggles expansion.
    let buf = render_to_buffer(&mut ui, 80, 20);
    let lines = buffer_lines(&buf);
    let cmd_row = lines
        .iter()
        .position(|l| l.contains("✓ echo hi"))
        .expect("command row rendered") as u16;
    ui.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 5, cmd_row),
        170,
    );
    let after_click = buffer_text(&render_to_buffer(&mut ui, 80, 20));
    assert!(after_click.contains("clicked output"));

    // F2 toggles mouse_capture off; subsequent mouse clicks are ignored.
    let f2_off = ui.handle_key(key(KeyCode::F(2)), 180);
    assert_eq!(f2_off.mouse_capture_changed, Some(false));
    assert!(!ui.options().mouse_capture);
    ui.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 5, cmd_row),
        190,
    );
    let still_expanded = buffer_text(&render_to_buffer(&mut ui, 80, 20));
    assert!(still_expanded.contains("clicked output"));

    let f2_on = ui.handle_key(key(KeyCode::F(2)), 200);
    assert_eq!(f2_on.mouse_capture_changed, Some(true));
    assert!(ui.options().mouse_capture);

    // Tick expires transient notice cleanly while keeping 0 FPS in Idle.
    ui.tick(10_000);
    assert!(ui.active_notice().is_none());
    assert!(!ui.needs_animation());
}
