/*!
 * Tier-1 tests for composer cursor mapping, wide-terminal prose/code wrapping,
 * `subtle_tint` vs `no_color`, short-stream & live-tail scrolling, zero-sized
 * renders, status-bar edge cases, and input edge cases.
 */
use super::support::*;
use kalita_core::{
    Record, Stop,
    ports::{Event, Live},
};
use kalita_tui::{
    ApprovalPromptDto, FocusMode, SessionMetaDto, TuiOptions, UiAction, UiEvent, UiState,
    render_into_buffer,
};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind},
    layout::Rect,
    style::Color,
};
use std::fmt::Write as _;

fn mouse_wheel(kind: MouseEventKind) -> MouseEvent {
    MouseEvent {
        kind,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn render_into_buffer_cursor_matches_ascii_wide_exact_width_wrapped_multiline_and_unfocused() {
    // Width = 24 => prefix "❯ " (2 cols) + content_w = 22 cols.
    let mut ui = UiState::new(TuiOptions::default());
    let area = Rect::new(0, 0, 24, 24);
    let mut buf24 = Buffer::empty(area);

    // ASCII cursor at col 5 -> x = 2 + 5 = 7, y = 23.
    ui.handle_paste("hello", 10);
    let c_ascii = render_into_buffer(&mut buf24, area, &mut ui);
    assert_eq!(c_ascii, Some((7, 23)));

    // Wide CJK chars ("你好" = 4 cells) -> x = 2 + 4 = 6.
    ui.handle_key(ctrl('c'), 20);
    ui.handle_paste("你好", 25);
    let c_wide = render_into_buffer(&mut buf24, area, &mut ui);
    assert_eq!(c_wide, Some((6, 23)));

    // Exact-width line (22 chars = content_w): stays on 1-line row without scrolling off-screen!
    ui.handle_key(ctrl('c'), 30);
    ui.handle_paste(&"a".repeat(22), 35);
    let c_exact = render_into_buffer(&mut buf24, area, &mut ui);
    assert_eq!(c_exact, Some((23, 23)));
    let exact_text = buffer_text(&buf24);
    assert!(exact_text.contains(&"a".repeat(22)));

    // Wrapped boundary: 23 chars wraps onto 2 visual rows; moving Left once lands on row 1 col 0 (x=2).
    ui.handle_key(key(KeyCode::Char('Z')), 40);
    ui.handle_key(key(KeyCode::Left), 45);
    let c_wrap = render_into_buffer(&mut buf24, area, &mut ui);
    assert_eq!(c_wrap, Some((2, 23)));

    // >8 lines clamps composer height to 8 rows and keeps cursor visible at bottom row.
    ui.handle_key(ctrl('c'), 50);
    ui.handle_paste("1\n2\n3\n4\n5\n6\n7\n8\n9\n10", 55);
    let c_tall = render_into_buffer(&mut buf24, area, &mut ui);
    assert_eq!(c_tall, Some((4, 23)));

    // Unfocused (StreamBrowse): cursor returns None.
    ui.handle_key(ctrl('x'), 60);
    assert_eq!(ui.effective_focus(), FocusMode::StreamBrowse);
    assert_eq!(render_into_buffer(&mut buf24, area, &mut ui), None);
}

#[test]
fn wide_terminal_wraps_prose_at_max_prose_width_and_keeps_code_full_width() {
    let mut ui = UiState::new(TuiOptions::default());
    let long_prose = "word ".repeat(30);
    let long_code = "x".repeat(120);
    let md = format!("{long_prose}\n\n```\n{long_code}\n```");
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("show code", true, 10),
                ask_record(0),
                reply_record(&md, vec![], usage(2_000, 2_000, 0, Some(0.01))),
                Record::Stop {
                    why: Stop::Done,
                    detail: String::new(),
                },
            ],
        },
        100,
    );

    let buf = render_to_buffer(&mut ui, 140, 24);
    let lines = buffer_lines(&buf);
    let prose_line = lines
        .iter()
        .find(|l| l.starts_with("word "))
        .expect("prose");
    assert!(
        prose_line.len() <= 100,
        "prose not capped: {}",
        prose_line.len()
    );
    let code_line = lines.iter().find(|l| l.contains("│ xxxx")).expect("code");
    assert!(
        code_line.len() > 110,
        "code line was unexpectedly capped: {}",
        code_line.len()
    );
}

#[test]
fn subtle_tint_applies_bg_and_no_color_overrides_subtle_tint() {
    let tinted_opts = TuiOptions {
        subtle_tint: true,
        no_color: false,
        ..TuiOptions::default()
    };
    let mut ui_tint = UiState::new(tinted_opts);
    let buf_tint = render_to_buffer(&mut ui_tint, 80, 20);
    let composer_cell = buf_tint.cell((0, 19)).expect("composer cell");
    assert_ne!(composer_cell.bg, Color::Reset);

    let mono_opts = TuiOptions {
        subtle_tint: true,
        no_color: true,
        ..TuiOptions::default()
    };
    let mut ui_mono = UiState::new(mono_opts);
    let buf_mono = render_to_buffer(&mut ui_mono, 80, 20);
    for y in 0..buf_mono.area.height {
        for x in 0..buf_mono.area.width {
            let cell = buf_mono.cell((x, y)).expect("cell");
            assert_eq!(cell.fg, Color::Reset);
            assert_eq!(cell.bg, Color::Reset);
        }
    }
}

#[test]
fn short_stream_scroll_up_stays_stuck_and_tall_live_tail_scrolls_accurately() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("short", true, 1),
            ],
        },
        10,
    );
    let _ = render_to_buffer(&mut ui, 80, 20);
    assert!(ui.scroll().stuck_to_bottom);

    // Wheel up and PgUp on a short stream keep stuck_to_bottom == true.
    ui.handle_mouse(mouse_wheel(MouseEventKind::ScrollUp), 20);
    assert!(ui.scroll().stuck_to_bottom);
    ui.handle_key(key(KeyCode::PageUp), 30);
    assert!(ui.scroll().stuck_to_bottom);

    // Tall live tail (> viewport rows): PgUp unsticks and PgDn re-sticks accounting for tail.
    ui.handle_event(UiEvent::Core(Event::Saved(vec![ask_record(0)])), 40);
    let mut tall_live = String::new();
    for i in 0..25 {
        let _ = write!(tall_live, "live line {i}\n\n");
    }
    ui.handle_event(UiEvent::Core(Event::Live(0, Live::Text(tall_live))), 50);
    let _ = render_to_buffer(&mut ui, 80, 14);
    ui.handle_key(key(KeyCode::PageUp), 60);
    assert!(!ui.scroll().stuck_to_bottom);
    for _ in 0..20 {
        ui.handle_key(key(KeyCode::PageDown), 70);
    }
    assert!(ui.scroll().stuck_to_bottom);
}

#[test]
fn status_bar_shows_pending_badge_run_timer_omits_none_branch_and_zero_areas_do_not_panic() {
    let mut ui = UiState::new(TuiOptions::default());
    let meta = SessionMetaDto {
        model: "claude".to_owned(),
        manual_mode: true,
        branch: None,
        turns_limit: 40,
        cost_limit: 5.0,
        window_limit: 200_000,
        timeout_s: 60,
    };
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta,
            replay: vec![
                Record::Open(sample_session()),
                user_record("go", true, 10),
                ask_record(0),
                reply_record(
                    "",
                    vec![bash_call("c1", "sleep 20", Some("sleep 20"))],
                    usage(34_000, 10_000, 9_400, Some(0.19)),
                ),
            ],
        },
        1_000,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![Record::Begin {
            ticket: 1,
            out: "out/1".to_owned(),
        }])),
        1_000,
    );
    ui.handle_event(
        UiEvent::ApprovalRequested(ApprovalPromptDto {
            approval_id: 1,
            ticket: 1,
            command: "a".repeat(120),
            hidden_chars: false,
            reason: "manual".to_owned(),
            truncated: false,
        }),
        2_000,
    );
    ui.tick(13_000);

    // 140 cols: MANUAL [!1] · Run 12s, branch omitted cleanly, long approval keeps Ctrl+R review.
    let buf140 = render_to_buffer(&mut ui, 140, 24);
    let text140 = buffer_text(&buf140);
    assert!(text140.contains("MANUAL [!1] · Run 12s"));
    assert!(text140.contains("claude"));
    assert!(!text140.contains("claude ·"));
    assert!(text140.contains("Ctrl+R review"));

    // 80 cols with 120-char approval command still preserves `Ctrl+R review`.
    let buf80 = render_to_buffer(&mut ui, 80, 24);
    assert!(buffer_text(&buf80).contains("Ctrl+R review"));

    // 40 cols drops P2 (`ctx`) while keeping MANUAL [!1] · Run 12s.
    let bar40 = buffer_lines(&render_to_buffer(&mut ui, 40, 24))[22].clone();
    assert!(bar40.contains("MANUAL [!1] · Run 12s"));
    assert!(!bar40.contains("ctx "));

    // Zero and tiny rects never panic.
    for (w, h) in [(0, 0), (0, 24), (80, 0), (1, 1)] {
        let mut b = Buffer::empty(Rect::new(0, 0, w, h));
        let _ = render_into_buffer(&mut b, Rect::new(0, 0, w, h), &mut ui);
    }
}

#[test]
fn release_key_ignored_esc_only_interrupts_when_busy_and_ctrl_y_edge_cases() {
    let opts = TuiOptions {
        osc52: false,
        ..TuiOptions::default()
    };
    let mut ui = UiState::new(opts);

    // KeyEventKind::Release is completely ignored.
    let rel = KeyEvent {
        code: KeyCode::Char('a'),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Release,
        state: ratatui::crossterm::event::KeyEventState::NONE,
    };
    ui.handle_key(rel, 10);
    assert!(ui.composer().is_empty());

    // Esc in Idle emits nothing.
    assert_eq!(
        ui.handle_key(key(KeyCode::Esc), 20).actions,
        Vec::<UiAction>::new()
    );

    // Ctrl+Y with no reply shows factual notice.
    let no_reply = ui.handle_key(ctrl('y'), 30);
    assert!(no_reply.osc52.is_none());
    assert_eq!(ui.active_notice(), Some("no reply to copy"));

    // Ctrl+Y with a reply when osc52 == false emits no sequence and disabled notice.
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("hi", true, 40),
                ask_record(0),
                reply_record("hello", vec![], usage(100, 100, 0, Some(0.01))),
                Record::Stop {
                    why: Stop::Done,
                    detail: String::new(),
                },
            ],
        },
        50,
    );
    let disabled_fx = ui.handle_key(ctrl('y'), 60);
    assert!(disabled_fx.osc52.is_none());
    assert!(ui.active_notice().is_some_and(|n| n.contains("disabled")));

    // Paste resets pending double-Ctrl+C window.
    let c1 = ui.handle_key(ctrl('c'), 1000);
    assert!(!c1.quit);
    ui.handle_paste("new text", 1100);
    let c2 = ui.handle_key(ctrl('c'), 1200);
    assert!(!c2.quit);
    assert!(ui.composer().is_empty());
}

#[test]
fn scroll_up_after_jump_to_bottom_and_appended_blocks_uses_fresh_tail_anchor() {
    let mut ui = UiState::new(TuiOptions::default());
    let mut replay = vec![Record::Open(sample_session())];
    for i in 0..30u64 {
        replay.push(user_record(&format!("initial-{i:02}"), true, i * 10));
    }
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay,
        },
        400,
    );
    let _ = render_to_buffer(&mut ui, 80, 14);

    // Jump to top via StreamBrowse (`Ctrl+X`, `g`), render so last_top_anchor is block 1,
    // then jump_to_bottom (`G`) and append 20 new blocks WITHOUT an intervening render.
    ui.handle_key(ctrl('x'), 410);
    ui.handle_key(key(KeyCode::Char('g')), 420);
    let _ = render_to_buffer(&mut ui, 80, 14);
    ui.handle_key(key(KeyCode::Char('G')), 430);
    assert!(ui.scroll().stuck_to_bottom);
    assert!(ui.scroll().last_top_anchor.is_none());

    for i in 30..50u64 {
        ui.handle_event(
            UiEvent::Core(Event::Problem(format!("appended-{i:02}"))),
            440 + i,
        );
    }

    // Immediate PageUp without prior render must step from the new tail (around block 40+),
    // NOT from stale block 1!
    ui.handle_key(key(KeyCode::PageUp), 600);
    let anchor = ui.scroll().anchor.expect("anchor after PageUp");
    assert!(
        anchor.block_id >= 25,
        "scroll_up used stale anchor instead of fresh tail: {anchor:?}"
    );
}
