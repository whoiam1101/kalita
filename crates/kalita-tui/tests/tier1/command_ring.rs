/*!
 * Tier-1 tests verifying strict `CommandRing` `<= 256`-line and `<= 64 KiB`
 * combined completed + partial-line bounds under hostile and oversized floods.
 */
use super::support::*;
use kalita_core::{Record, RunStatus, Stop, ports::Event};
use kalita_tui::{
    BlockKind, CommandRing, MAX_CMD_BYTES, MAX_CMD_LINES, TuiOptions, UiEvent, UiState,
};
use ratatui::crossterm::event::KeyCode;
use std::fmt::Write as _;

#[test]
fn command_ring_enforces_256_line_cap_with_sgr_and_cr_overwrite() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("flood", true, 1),
                ask_record(0),
                reply_record(
                    "",
                    vec![bash_call("c1", "flood", Some("flood"))],
                    usage(1_000, 1_000, 0, Some(0.01)),
                ),
                Record::Begin {
                    ticket: 1,
                    out: "out/1".to_owned(),
                },
            ],
        },
        10,
    );

    let mut chunk = String::new();
    for i in 0..400 {
        let _ = writeln!(chunk, "\x1b[32mprogress 50%\rline-{i:03}");
    }
    ui.handle_event(
        UiEvent::CommandOutput {
            ticket: 1,
            chunk,
            truncated_bytes: 128,
        },
        20,
    );

    let cmd = ui
        .blocks()
        .iter()
        .find_map(|b| match &b.kind {
            BlockKind::Command(c) => Some(c),
            _ => None,
        })
        .expect("command block");
    assert!(cmd.ring.buffered_len() <= MAX_CMD_LINES);
    assert!(cmd.ring.total_bytes() <= MAX_CMD_BYTES);
    assert!(cmd.ring.evicted_lines() >= 144);
    assert!(cmd.ring.truncated_bytes() >= 128);
    let plain = cmd.ring.plain_text();
    assert!(!plain.contains("progress 50%"));
    assert!(plain.contains("line-399"));
    assert!(!plain.contains("line-000"));
}

#[test]
fn byte_cap_evicts_oldest_lines_even_when_line_count_under_256() {
    let mut ring = CommandRing::new(false);
    // 100 lines x 1024 bytes = 100 KiB (> 64 KiB) with < 256 lines.
    for i in 0..100 {
        let line = format!("{i:04}-{}\n", "x".repeat(1019));
        ring.push(&line, 0);
    }
    assert!(ring.buffered_len() < MAX_CMD_LINES);
    assert!(ring.total_bytes() <= MAX_CMD_BYTES);
    assert!(ring.evicted_lines() > 0);
    assert!(ring.truncated_bytes() > 0);
    let plain = ring.plain_text();
    assert!(plain.contains("0099-"));
    assert!(!plain.contains("0000-"));
}

#[test]
fn single_oversized_multibyte_utf8_line_truncates_cleanly_at_64_kib() {
    let mut ring = CommandRing::new(false);
    let mut big = String::from("a");
    while big.len() <= MAX_CMD_BYTES + 200 {
        big.push('🦀');
    }
    big.push('\n');
    ring.push(&big, 0);
    assert_eq!(ring.buffered_len(), 1);
    assert!(ring.total_bytes() <= MAX_CMD_BYTES);
    assert!(ring.truncated_bytes() > 0);
}

#[test]
fn combined_256_completed_lines_plus_partial_line_never_exceeds_256() {
    let mut ring = CommandRing::new(false);
    for i in 0..MAX_CMD_LINES {
        ring.push(&format!("line-{i:03}\n"), 0);
    }
    assert_eq!(ring.buffered_len(), MAX_CMD_LINES);

    // Push an unterminated partial line: oldest completed line must be evicted.
    ring.push("partial-tail", 0);
    assert_eq!(ring.buffered_len(), MAX_CMD_LINES);
    assert!(ring.total_bytes() <= MAX_CMD_BYTES);
    assert_eq!(ring.evicted_lines(), 1);
    let plain = ring.plain_text();
    assert!(plain.contains("partial-tail"));
    assert!(!plain.contains("line-000"));
}

#[test]
fn combined_64_kib_completed_plus_partial_line_stays_within_64_kib() {
    let mut ring = CommandRing::new(false);
    // 64 lines of 1024 bytes each = exactly 64 KiB.
    for i in 0..64 {
        let line = format!("{i:02}-{}\n", "a".repeat(1021));
        ring.push(&line, 0);
    }
    assert_eq!(ring.total_bytes(), MAX_CMD_BYTES);

    ring.push(&"z".repeat(2048), 0);
    assert!(ring.total_bytes() <= MAX_CMD_BYTES);
    assert!(ring.buffered_len() <= MAX_CMD_LINES);
    assert!(ring.evicted_lines() >= 2);
}

#[test]
fn unterminated_oversized_single_chunk_stays_bounded_below_64_kib() {
    let mut ring = CommandRing::new(false);
    let flood = "Ж".repeat(MAX_CMD_BYTES); // 128 KiB with no newline
    ring.push(&flood, 0);
    assert!(ring.total_bytes() <= MAX_CMD_BYTES);
    assert!(ring.buffered_len() <= MAX_CMD_LINES);
    assert!(ring.truncated_bytes() > 0);
    ring.finish();
    assert!(ring.total_bytes() <= MAX_CMD_BYTES);
    assert!(ring.buffered_len() <= MAX_CMD_LINES);
}

#[test]
fn overlong_partial_line_preserves_inflight_osc_and_csi_sanitization() {
    let mut ring = CommandRing::new(false);
    // Exceed 64 KiB and end mid-OSC 52 sequence before next chunk completes it.
    let mut chunk1 = "a".repeat(MAX_CMD_BYTES + 1);
    chunk1.push_str("\x1b]52;c;");
    ring.push(&chunk1, 0);
    ring.push("?\x07ok\n", 0);

    let plain1 = ring.plain_text();
    assert!(!plain1.contains('\x1b'));
    assert!(!plain1.contains("52;c;"));
    assert!(!plain1.contains('?'));
    assert!(plain1.contains("ok"));
    assert!(ring.total_bytes() <= MAX_CMD_BYTES);
    assert!(ring.buffered_len() <= MAX_CMD_LINES);

    // Also split a disallowed CSI sequence right across an overlong >64 KiB boundary.
    let mut chunk2 = "b".repeat(MAX_CMD_BYTES + 1);
    chunk2.push_str("\x1b[38;5;");
    ring.push(&chunk2, 0);
    ring.push("196mclean\n", 0);

    let plain2 = ring.plain_text();
    assert!(!plain2.contains('\x1b'));
    assert!(!plain2.contains("196m"));
    assert!(plain2.contains("clean"));
    assert!(ring.total_bytes() <= MAX_CMD_BYTES);
    assert!(ring.buffered_len() <= MAX_CMD_LINES);
}

#[test]
fn invalid_record_surfaces_problem_and_stale_command_events_are_ignored() {
    let mut ui = UiState::new(TuiOptions::default());
    // Record::Ask before Record::Open is illegal -> surfaces sanitized Problem without panic.
    ui.handle_event(UiEvent::Core(Event::Saved(vec![ask_record(0)])), 10);
    let err_text = buffer_text(&render_to_buffer(&mut ui, 90, 16));
    assert!(err_text.contains("! journal state error:"));

    // Setup a finished Ok command (ticket 1) + a skipped NotRun command (ticket None).
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("go", true, 10),
                ask_record(0),
                reply_record(
                    "",
                    vec![
                        bash_call("c1", "echo done", Some("done cmd")),
                        bash_call("c2", "echo skip", Some("skip cmd")),
                    ],
                    usage(1_000, 1_000, 0, Some(0.01)),
                ),
                Record::Begin {
                    ticket: 1,
                    out: "out/1".to_owned(),
                },
                end_record(RunStatus::Ok),
                end_record(RunStatus::NotRun),
            ],
        },
        100,
    );

    // Late CommandOutput on finished ticket 1 and ticket 0 (must not hit NotRun) are ignored.
    ui.handle_event(
        UiEvent::CommandOutput {
            ticket: 1,
            chunk: "LATE_LEAK\n".to_owned(),
            truncated_bytes: 0,
        },
        110,
    );
    ui.handle_event(
        UiEvent::CommandOutput {
            ticket: 0,
            chunk: "NOTRUN_LEAK\n".to_owned(),
            truncated_bytes: 0,
        },
        115,
    );
    ui.handle_event(
        UiEvent::CommandFinished {
            ticket: 0,
            exit_summary: "BAD_FINISH".to_owned(),
            elapsed_ms: 999,
            total_lines: 99,
        },
        120,
    );

    for block in ui.blocks() {
        if let BlockKind::Command(cmd) = &block.kind {
            assert!(!cmd.ring.plain_text().contains("LATE_LEAK"));
            assert!(!cmd.ring.plain_text().contains("NOTRUN_LEAK"));
            if cmd.status == Some(RunStatus::NotRun) {
                assert!(cmd.ticket.is_none());
                assert!(cmd.exit_summary.is_none());
            }
        }
    }
}

#[test]
fn running_command_spinner_elapsed_tail_cap_and_multiline_non_human_toggle() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("[memory] 2 nodes\nnode-alpha\nnode-beta", false, 10),
                user_record("harness header\nharness detail", false, 11),
                user_record("run", true, 12),
                ask_record(0),
                reply_record(
                    "",
                    vec![bash_call("c1", "tail -f log", Some("tail log"))],
                    usage(1_000, 1_000, 0, Some(0.01)),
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
    for i in 0..15 {
        ui.handle_event(
            UiEvent::CommandOutput {
                ticket: 1,
                chunk: format!("out-row-{i:02}\n"),
                truncated_bytes: 0,
            },
            1_100 + i * 10,
        );
    }
    ui.tick(3_500);

    // Running command shows spinner, elapsed timer (2.5s), and capped tail (<= 6 lines).
    let run_text = buffer_text(&render_to_buffer(&mut ui, 90, 22));
    assert!(run_text.contains("tail log · 2.5s"), "{run_text}");
    assert!(run_text.contains("out-row-14"));
    assert!(!run_text.contains("out-row-00"));
    assert!(!run_text.contains("node-alpha"));

    // Expand [memory] block via StreamBrowse (`Ctrl+X`, `g`, `e`).
    ui.handle_key(ctrl('x'), 3_600);
    ui.handle_key(key(KeyCode::Char('g')), 3_610);
    ui.handle_key(key(KeyCode::Char('e')), 3_620);
    let expanded_mem = buffer_text(&render_to_buffer(&mut ui, 90, 22));
    assert!(expanded_mem.contains("node-alpha"));
    // Collapse again.
    ui.handle_key(key(KeyCode::Char('e')), 3_630);
    let collapsed_mem = buffer_text(&render_to_buffer(&mut ui, 90, 22));
    assert!(!collapsed_mem.contains("node-alpha"));
}

#[test]
fn subsequent_asking_crash_does_not_misreport_prior_unknown_command_and_hostile_fields_sanitized() {
    let mut ui = UiState::new(TuiOptions::default());
    let hostile = "bad\x1b[31m\u{202e}\u{e0001}val";
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("turn 1", true, 10),
                ask_record(0),
                reply_record(
                    "",
                    vec![bash_call("c1", "./old.sh", Some("old.sh"))],
                    usage(1_000, 1_000, 0, Some(0.01)),
                ),
                Record::Begin {
                    ticket: 1,
                    out: "out/1".to_owned(),
                },
                end_record(RunStatus::Unknown),
                // Next turn begins Asking and crashes during Ask (not during old.sh).
                user_record("turn 2", true, 20),
                ask_record(2),
                Record::Stop {
                    why: Stop::Crash,
                    detail: hostile.to_owned(),
                },
                user_record(&format!("[memory] {hostile}"), false, 30),
            ],
        },
        100,
    );

    let banner = ui.crash_banner().expect("crash banner");
    assert!(
        banner.command.is_none(),
        "must not misreport old.sh on later Asking crash: {banner:?}"
    );
    let buf = render_to_buffer(&mut ui, 90, 20);
    assert_buffer_has_no_forbidden_chars(&buf);

    // Hostile CommandFinished.exit_summary also sanitized.
    ui.handle_event(UiEvent::Core(Event::Saved(vec![ask_record(3)])), 110);
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![reply_record(
            "",
            vec![bash_call("c2", "false", Some("false"))],
            usage(1_000, 1_000, 0, Some(0.01)),
        )])),
        120,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![Record::Begin {
            ticket: 4,
            out: "out/4".to_owned(),
        }])),
        130,
    );
    ui.handle_event(
        UiEvent::CommandFinished {
            ticket: 4,
            exit_summary: hostile.to_owned(),
            elapsed_ms: 100,
            total_lines: 1,
        },
        140,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![end_record(RunStatus::Error)])),
        150,
    );
    let buf2 = render_to_buffer(&mut ui, 90, 20);
    assert_buffer_has_no_forbidden_chars(&buf2);
}
