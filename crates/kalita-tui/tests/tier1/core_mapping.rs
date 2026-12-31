/*!
 * Tier-1 tests verifying `kalita-core` event and journal record mapping into
 * `UiState` and rendered `TestBackend` frames.
 */
use super::support::*;
use kalita_core::{
    Json, Plan, Record, RunStatus, Stop,
    ports::{Event, Live},
};
use kalita_tui::{TuiOptions, UiEvent, UiState};

#[test]
fn live_text_filters_stale_tickets_and_live_reset_clears_buffer() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![Record::Open(sample_session()), user_record("hi", true, 100)],
        },
        100,
    );
    ui.handle_event(UiEvent::Core(Event::Saved(vec![ask_record(0)])), 200);

    // Stale ticket (99) is dropped; active ticket (0) is accepted and sanitized.
    ui.handle_event(
        UiEvent::Core(Event::Live(99, Live::Text("STALE_LEAK".to_owned()))),
        210,
    );
    ui.handle_event(
        UiEvent::Core(Event::Live(0, Live::Text("First attempt\x1b[".to_owned()))),
        220,
    );
    let buf1 = render_to_buffer(&mut ui, 80, 20);
    let txt1 = buffer_text(&buf1);
    assert!(!txt1.contains("STALE_LEAK"));
    assert!(txt1.contains("First attempt"));

    // Live::Reset drops uncommitted streaming text, resets sanitizer, marks retry.
    ui.handle_event(UiEvent::Core(Event::Live(0, Live::Reset)), 250);
    ui.handle_event(
        UiEvent::Core(Event::Live(0, Live::Text("31mRetry reply".to_owned()))),
        260,
    );
    let buf2 = render_to_buffer(&mut ui, 80, 20);
    let txt2 = buffer_text(&buf2);
    assert!(!txt2.contains("First attempt"));
    assert!(txt2.contains("↻ retry"));
    assert!(txt2.contains("31mRetry reply"));
    assert_buffer_has_no_forbidden_chars(&buf2);
}

#[test]
fn renders_all_run_statuses_on_replay_without_fake_metrics() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("run checks", true, 100),
                ask_record(0),
                reply_record(
                    "",
                    vec![
                        bash_call("c1", "cargo test", Some("cargo test")),
                        bash_call("c2", "false", Some("failing cmd")),
                        bash_call("c3", "rm -rf /", Some("denied cmd")),
                        bash_call("c4", "sleep 99", Some("slow cmd")),
                        bash_call("c5", "echo skipped", Some("skipped cmd")),
                    ],
                    usage(10_000, 10_000, 9_000, Some(0.10)),
                ),
                Record::Begin {
                    ticket: 1,
                    out: "out/1".to_owned(),
                },
                end_record(RunStatus::Ok),
                Record::Begin {
                    ticket: 2,
                    out: "out/2".to_owned(),
                },
                end_record(RunStatus::Error),
                Record::Begin {
                    ticket: 3,
                    out: "out/3".to_owned(),
                },
                end_record(RunStatus::Denied),
                Record::Begin {
                    ticket: 4,
                    out: "out/4".to_owned(),
                },
                end_record(RunStatus::Interrupted),
                end_record(RunStatus::NotRun),
            ],
        },
        1000,
    );

    let buf = render_to_buffer(&mut ui, 100, 24);
    let text = buffer_text(&buf);
    // On replay without CommandFinished, Ok renders cleanly without fake 0.0s / 0L.
    assert!(text.contains("✓ cargo test"));
    assert!(!text.contains("✓ cargo test · 0.0s"));
    assert!(text.contains("✗ failing cmd"));
    assert!(text.contains("✗ denied cmd · denied"));
    assert!(text.contains("⊘ slow cmd · interrupted"));
    assert!(text.contains("· skipped cmd · not run"));
}

#[test]
fn live_ok_collapses_with_metrics_while_live_error_stays_expanded() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("run live", true, 100),
            ],
        },
        1000,
    );
    ui.handle_event(UiEvent::Core(Event::Saved(vec![ask_record(0)])), 1100);
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![reply_record(
            "",
            vec![bash_call("c6", "echo ok", Some("live ok"))],
            usage(12_000, 12_000, 10_000, Some(0.05)),
        )])),
        1200,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![Record::Begin {
            ticket: 1,
            out: "out/1".to_owned(),
        }])),
        1300,
    );
    ui.handle_event(
        UiEvent::CommandOutput {
            ticket: 1,
            chunk: "line 1\nline 2\n".to_owned(),
            truncated_bytes: 0,
        },
        1500,
    );
    ui.handle_event(
        UiEvent::CommandFinished {
            ticket: 1,
            exit_summary: "ok".to_owned(),
            elapsed_ms: 1800,
            total_lines: 64,
        },
        3100,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![end_record(RunStatus::Ok)])),
        3100,
    );

    let live_buf = render_to_buffer(&mut ui, 100, 24);
    let live_text = buffer_text(&live_buf);
    assert!(live_text.contains("✓ live ok · 1.8s · 64L"));
    assert!(!live_text.contains("│ line 1"));

    // Error stays expanded by default, showing trailing command output.
    ui.handle_event(UiEvent::Core(Event::Saved(vec![ask_record(2)])), 3200);
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![reply_record(
            "",
            vec![bash_call("c7", "cargo check", Some("live err"))],
            usage(13_000, 13_000, 10_000, Some(0.05)),
        )])),
        3300,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![Record::Begin {
            ticket: 3,
            out: "out/3".to_owned(),
        }])),
        3400,
    );
    ui.handle_event(
        UiEvent::CommandOutput {
            ticket: 3,
            chunk: "error[E0308]: mismatched types\n".to_owned(),
            truncated_bytes: 0,
        },
        3500,
    );
    ui.handle_event(
        UiEvent::Core(Event::Saved(vec![end_record(RunStatus::Error)])),
        3600,
    );
    let err_text = buffer_text(&render_to_buffer(&mut ui, 100, 24));
    assert!(err_text.contains("✗ live err"));
    assert!(err_text.contains("error[E0308]: mismatched types"));
}

#[test]
fn renders_problem_revert_unload_non_human_and_all_stop_variants() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("hello human", true, 10),
                user_record("[memory] 3 nodes attached (1 stale)", false, 11),
                user_record("harness notice: context trimmed", false, 12),
                Record::Edit {
                    head: 0,
                    tail: 0,
                    items: vec![],
                },
                ask_record(0),
                Record::Revert {
                    note: Json::String("reverted".to_owned()),
                },
                Record::Stop {
                    why: Stop::Done,
                    detail: "DONE_SHOULD_BE_SILENT".to_owned(),
                },
            ],
        },
        100,
    );
    ui.handle_event(
        UiEvent::Core(Event::Unload {
            plan: Plan {
                from: 1,
                freed: 14_200,
                paid: 0.05,
                price: 0.02,
            },
            applied: true,
        }),
        110,
    );
    ui.handle_event(
        UiEvent::Core(Event::Unload {
            plan: Plan {
                from: 1,
                freed: 500,
                paid: 0.01,
                price: 0.0,
            },
            applied: false,
        }),
        120,
    );
    ui.handle_event(
        UiEvent::Core(Event::Problem("cache miss detected".to_owned())),
        130,
    );

    let buf = render_to_buffer(&mut ui, 100, 24);
    let text = buffer_text(&buf);
    assert!(text.contains("❯ hello human"));
    assert!(text.contains("↳ [memory] 3 nodes attached (1 stale)"));
    assert!(text.contains("· [harness] harness notice: context trimmed"));
    assert!(text.contains("↺ transcript edit reverted by provider"));
    assert!(text.contains("↳ unload: -14.2k tok (~$0.03, applied)"));
    assert!(text.contains("↳ unload: -500 tok (~$0.01, dry-run)"));
    assert!(text.contains("! cache miss detected"));
    assert!(!text.contains("DONE_SHOULD_BE_SILENT"));

    // Verify every non-Done Stop variant renders its status line.
    for (why, expected) in [
        (Stop::Truncated, "truncated: max tokens"),
        (Stop::Refused, "refused: policy"),
        (Stop::Interrupted, "interrupted: operator"),
        (Stop::Limit, "limit: turns reached"),
        (Stop::Overflow, "overflow: window full"),
        (Stop::Fault, "fault: upstream 500"),
        (Stop::Crash, "crash: sigkill"),
    ] {
        let mut s = UiState::new(TuiOptions::default());
        s.handle_event(
            UiEvent::SessionLoaded {
                meta: default_meta(),
                replay: vec![
                    Record::Open(sample_session()),
                    user_record("go", true, 1),
                    Record::Stop {
                        why,
                        detail: expected.split(": ").nth(1).unwrap_or("").to_owned(),
                    },
                ],
            },
            10,
        );
        let rendered = buffer_text(&render_to_buffer(&mut s, 90, 16));
        assert!(
            rendered.contains(expected),
            "missing stop line '{expected}' in:\n{rendered}"
        );
    }
}

#[test]
fn unknown_cost_shows_em_dash_and_missed_cache_shows_miss_badge() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("turn 1", true, 10),
                ask_record(0),
                reply_record("first", vec![], usage(34_000, 10_000, 0, None)),
                Record::Stop {
                    why: Stop::Done,
                    detail: String::new(),
                },
                user_record("turn 2", true, 20),
                ask_record(1),
                // same_start == true and cached (2_000) < last.input (10_000) => missed = 8_000.
                reply_record("second", vec![], usage(40_000, 12_000, 2_000, None)),
                Record::Stop {
                    why: Stop::Done,
                    detail: String::new(),
                },
            ],
        },
        30,
    );

    assert!(ui.core().total.cost.is_none());
    assert_eq!(ui.core().missed, 8_000);

    let buf = render_to_buffer(&mut ui, 120, 24);
    let text = buffer_text(&buf);
    assert!(text.contains("$—"), "expected $— in:\n{text}");
    assert!(
        !text.contains("$0.00"),
        "must never fabricate $0.00:\n{text}"
    );
    assert!(text.contains("[miss!]"), "expected [miss!] in:\n{text}");
}

#[test]
fn session_loaded_resets_state_and_seeds_human_composer_history() {
    let mut ui = UiState::new(TuiOptions::default());
    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("old prompt", true, 1),
            ],
        },
        10,
    );
    ui.handle_event(
        UiEvent::Core(Event::Problem("stale problem".to_owned())),
        20,
    );
    assert!(ui.blocks().len() >= 2);

    ui.handle_event(
        UiEvent::SessionLoaded {
            meta: default_meta(),
            replay: vec![
                Record::Open(sample_session()),
                user_record("first human", true, 100),
                user_record("[memory] ignored in history", false, 101),
                user_record("second human", true, 102),
            ],
        },
        200,
    );

    let text = buffer_text(&render_to_buffer(&mut ui, 80, 20));
    assert!(!text.contains("old prompt"));
    assert!(!text.contains("stale problem"));
    assert!(text.contains("first human"));
    assert!(text.contains("second human"));
    assert_eq!(
        ui.composer().history(),
        &["first human".to_owned(), "second human".to_owned()]
    );
}
