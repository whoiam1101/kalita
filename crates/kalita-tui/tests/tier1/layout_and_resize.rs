/*!
 * Tier-1 tests for status-bar priority truncation, small-pane degradation,
 * `SIGWINCH` resize anchor preservation, `NO_COLOR`, and hostile-input buffer
 * sanitization guarantees.
 */
use super::support::*;
use kalita_core::{
    Record, Stop,
    ports::{Event, Live},
};
use kalita_tui::{
    ApprovalPromptDto, FocusMode, SessionMetaDto, TrustPromptDto, TuiOptions, UiAction, UiEvent,
    UiState,
};
use ratatui::{
    crossterm::event::KeyCode,
    style::{Color, Modifier},
};

fn state_with_metrics(manual: bool, missed_cache: bool) -> UiState {
    let mut meta = default_meta();
    meta.manual_mode = manual;
    let mut replay = vec![
        Record::Open(sample_session()),
        user_record("turn 1", true, 10),
        ask_record(0),
        reply_record("ok 1", vec![], usage(34_000, 10_000, 9_400, Some(0.19))),
        Record::Stop {
            why: Stop::Done,
            detail: String::new(),
        },
    ];
    if missed_cache {
        replay.extend([
            user_record("turn 2", true, 20),
            ask_record(1),
            reply_record("ok 2", vec![], usage(34_000, 10_000, 1_000, Some(0.05))),
            Record::Stop {
                why: Stop::Done,
                detail: String::new(),
            },
        ]);
    }
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(UiEvent::SessionLoaded { meta, replay }, 100);
    ui
}

#[test]
fn status_bar_truncates_strictly_right_to_left_at_40_60_80_140_cols() {
    let mut ui = state_with_metrics(false, true);
    assert!(ui.core().missed > 0);

    // 140 cols: P0 + P1 + P2 + P4 all fit.
    let wide_140 = buffer_lines(&render_to_buffer(&mut ui, 140, 24))[22].clone();
    assert!(wide_140.contains("AUTO · Idle"), "140: {wide_140}");
    assert!(
        wide_140.contains("$0.24/$5.00 · 1/40t [miss!]"),
        "140: {wide_140}"
    );
    assert!(wide_140.contains("ctx 17%"), "140: {wide_140}");
    assert!(wide_140.contains("claude-sonnet · main"), "140: {wide_140}");

    // 80 cols: P0 + P1 + P2 fit; P4 drops cleanly.
    let med_80 = buffer_lines(&render_to_buffer(&mut ui, 80, 24))[22].clone();
    assert!(med_80.contains("AUTO · Idle"), "80: {med_80}");
    assert!(
        med_80.contains("$0.24/$5.00 · 1/40t [miss!]"),
        "80: {med_80}"
    );
    assert!(med_80.contains("ctx 17%"), "80: {med_80}");
    assert!(!med_80.contains("claude-sonnet"), "80: {med_80}");

    // 60 cols: P0 + P1 fit; AUTO and [miss!] preserved.
    let compact_60 = buffer_lines(&render_to_buffer(&mut ui, 60, 24))[22].clone();
    assert!(compact_60.contains("AUTO · Idle"), "60: {compact_60}");
    assert!(
        compact_60.contains("$0.24/$5.00 · 1/40t [miss!]"),
        "60: {compact_60}"
    );
    assert!(!compact_60.contains("claude-sonnet"), "60: {compact_60}");

    // 40 cols: P0 + [miss!] preserved even when full P1 does not fit.
    let narrow_40 = buffer_lines(&render_to_buffer(&mut ui, 40, 24))[22].clone();
    assert!(narrow_40.contains("AUTO · Idle"), "40: {narrow_40}");
    assert!(narrow_40.contains("[miss!]"), "40: {narrow_40}");

    // MANUAL mode never vanishes at 40 cols.
    let mut manual_ui = state_with_metrics(true, true);
    let m40 = buffer_lines(&render_to_buffer(&mut manual_ui, 40, 24))[22].clone();
    assert!(m40.contains("MANUAL"), "manual 40: {m40}");
    assert!(m40.contains("[miss!]"), "manual 40: {m40}");
}

#[test]
fn small_pane_degradation_50x15_and_tiny_20x5_keep_esc_and_ctrl_c_active() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("work", true, 10),
                ask_record(0),
            ],
        },
        100,
    );
    // Multiline draft to verify composer height clamps to <= 4 rows on 50x15.
    ui.handle_paste("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8", 110);

    let buf_compact = render_to_buffer(&mut ui, 50, 15);
    let lines_compact = buffer_lines(&buf_compact);
    // height < 20 omits the full-width decorative separator row.
    assert!(
        !lines_compact.iter().any(|l| l == &"─".repeat(50)),
        "expected no separator row on height=15:\n{}",
        lines_compact.join("\n")
    );
    // Status row sits above clamped composer (<= 4 rows -> status at row >= 10).
    let status_row = lines_compact
        .iter()
        .position(|l| l.contains("AUTO · Ask"))
        .expect("status row present on 50x15");
    assert!(
        15 - (status_row + 1) <= 4,
        "composer exceeded 30% clamp on 50x15"
    );

    // Tiny pane (< 24x6): single status line, zero panics, Esc & Ctrl+C still work.
    for (w, h) in [(20, 5), (23, 10), (40, 5), (10, 2)] {
        let tiny_buf = render_to_buffer(&mut ui, w, h);
        let tiny_text = buffer_text(&tiny_buf);
        assert!(tiny_text.contains("AUTO"), "tiny {w}x{h}: {tiny_text}");
        assert_buffer_has_no_forbidden_chars(&tiny_buf);
    }

    let esc_fx = ui.handle_key(key(KeyCode::Esc), 200);
    assert_eq!(esc_fx.actions, vec![UiAction::Interrupt]);

    let c1 = ui.handle_key(ctrl('c'), 300);
    assert!(!c1.quit);
    let c2 = ui.handle_key(ctrl('c'), 400);
    assert!(c2.quit);
    assert_eq!(c2.actions, vec![UiAction::Quit]);
}

#[test]
fn sigwinch_resize_preserves_block_id_and_line_offset_anchor() {
    let mut ui = UiState::new(TuiOptions::default());
    let mut replay = vec![Record::Open(sample_session())];
    for i in 0..80u64 {
        replay.push(user_record(
            &format!(
                "Prompt number {i} with enough words to wrap cleanly across narrow panes and test virtualization"
            ),
            true,
            i * 10,
        ));
    }
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay,
        },
        300,
    );

    // Virtualization: initial tail render at 80x16 only lays out visible tail blocks.
    let _ = render_to_buffer(&mut ui, 80, 16);
    assert!(
        ui.blocks()[0].cache.is_none(),
        "off-screen block 0 should not be laid out eagerly"
    );
    assert!(ui.blocks().last().expect("last").cache.is_some());

    // Scroll up 1 line on narrow 40-col pane so anchor lands inside a wrapped block (line_offset > 0).
    let _ = render_to_buffer(&mut ui, 40, 16);
    ui.handle_key(key(KeyCode::PageUp), 310);
    let _ = render_to_buffer(&mut ui, 40, 16);
    assert!(!ui.scroll().stuck_to_bottom);
    let anchor_before = ui.scroll().anchor.expect("anchor after PageUp");
    assert!(
        anchor_before.line_offset > 0,
        "expected mid-block line_offset > 0 on narrow wrapped pane: {anchor_before:?}"
    );

    // Resize wider (120x16) and back narrower (40x16): block_id anchor stays preserved,
    // and off-screen block 0 remains uncached.
    ui.handle_resize(120, 16);
    let buf_wide = render_to_buffer(&mut ui, 120, 16);
    let anchor_wide = ui.scroll().anchor.expect("anchor after wide resize");
    assert_eq!(anchor_wide.block_id, anchor_before.block_id);
    assert!(ui.blocks()[0].cache.is_none());
    assert_buffer_has_no_forbidden_chars(&buf_wide);

    ui.handle_resize(40, 16);
    let buf_narrow = render_to_buffer(&mut ui, 40, 16);
    let anchor_narrow = ui.scroll().anchor.expect("anchor after narrow resize");
    assert_eq!(anchor_narrow.block_id, anchor_before.block_id);
    assert_buffer_has_no_forbidden_chars(&buf_narrow);
}

#[test]
fn no_color_disables_ansi_colors_and_never_uses_dark_gray() {
    let opts = TuiOptions {
        no_color: true,
        ..TuiOptions::default()
    };
    let mut ui = UiState::new(opts);
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: manual_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("check mono", true, 10),
                ask_record(0),
                reply_record(
                    "Reply with **bold** and `code`",
                    vec![],
                    usage(20_000, 10_000, 9_000, Some(0.12)),
                ),
            ],
        },
        100,
    );
    ui.handle_event(UiEvent::Core(Event::Problem("warn".to_owned())), 110);

    let buf = render_to_buffer(&mut ui, 100, 24);
    let mut saw_bold_or_dim = false;
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            let cell = buf.cell((x, y)).expect("cell");
            assert_eq!(cell.fg, Color::Reset, "NO_COLOR leaked fg at ({x}, {y})");
            assert_eq!(cell.bg, Color::Reset, "NO_COLOR leaked bg at ({x}, {y})");
            if cell.modifier.intersects(Modifier::BOLD | Modifier::DIM) {
                saw_bold_or_dim = true;
            }
        }
    }
    assert!(saw_bold_or_dim);

    // Also verify default color theme never paints DarkGray for secondary metadata.
    let mut color_ui = state_with_metrics(false, false);
    let color_buf = render_to_buffer(&mut color_ui, 120, 24);
    for y in 0..color_buf.area.height {
        for x in 0..color_buf.area.width {
            let cell = color_buf.cell((x, y)).expect("cell");
            assert_ne!(cell.fg, Color::DarkGray, "DarkGray forbidden at ({x}, {y})");
        }
    }
}

#[test]
fn hostile_sequences_never_leak_raw_controls_into_test_backend_buffer() {
    let payload = "ok\x1b[31m\x1b]52;c;?\x07\x1b]8;;https://evil\x07\u{009b}2J\u{009d}0;x\x07\x00\x07\x7f\u{202e}\u{e0001}end";

    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: SessionMetaDto {
                model: payload.to_owned(),
                manual_mode: true,
                branch: Some(payload.to_owned()),
                turns_limit: 10,
                cost_limit: 1.0,
                window_limit: 100_000,
                timeout_s: 30,
            },
            replay: vec![
                Record::Open(sample_session()),
                user_record(payload, true, 10),
                ask_record(0),
                reply_record(
                    payload,
                    vec![bash_call("c1", payload, Some(payload))],
                    usage(1_000, 1_000, 0, Some(0.01)),
                ),
                Record::Begin {
                    ticket: 1,
                    out: payload.to_owned(),
                },
            ],
        },
        100,
    );
    ui.handle_event(
        UiEvent::CommandOutput {
            ticket: 1,
            chunk: payload.to_owned(),
            truncated_bytes: 0,
        },
        110,
    );
    ui.handle_event(UiEvent::Core(Event::Problem(payload.to_owned())), 120);
    ui.handle_paste(payload, 130);

    let main_buf = render_to_buffer(&mut ui, 100, 24);
    assert_buffer_has_no_forbidden_chars(&main_buf);

    // Approval review overlay with raw hostile command.
    ui.handle_event(
        UiEvent::ApprovalRequested(ApprovalPromptDto {
            approval_id: 1,
            ticket: 1,
            command: payload.to_owned(),
            hidden_chars: false,
            reason: payload.to_owned(),
            truncated: true,
        }),
        140,
    );
    ui.handle_key(ctrl('r'), 150);
    assert_eq!(ui.effective_focus(), FocusMode::ApprovalReview);
    let approval_buf = render_to_buffer(&mut ui, 100, 24);
    assert_buffer_has_no_forbidden_chars(&approval_buf);

    // TrustPrompt overlay with hostile paths and entries.
    ui.handle_event(
        UiEvent::TrustPrompt(TrustPromptDto {
            repo_path: payload.to_owned(),
            entries: vec![payload.to_owned()],
            config_summary: payload.to_owned(),
        }),
        160,
    );
    let trust_buf = render_to_buffer(&mut ui, 100, 24);
    assert_buffer_has_no_forbidden_chars(&trust_buf);

    // Live streaming hostile chunk split across boundary.
    let mut live_ui = UiState::new(TuiOptions::default());
    live_ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("go", true, 1),
                ask_record(0),
            ],
        },
        10,
    );
    live_ui.handle_event(
        UiEvent::Core(Event::Live(0, Live::Text("a\x1b]52;c;".to_owned()))),
        20,
    );
    live_ui.handle_event(
        UiEvent::Core(Event::Live(0, Live::Text("?\x07b".to_owned()))),
        30,
    );
    let live_buf = render_to_buffer(&mut live_ui, 80, 20);
    assert_buffer_has_no_forbidden_chars(&live_buf);
}
