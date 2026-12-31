/*!
 * Tier-1 tests for write-only `OSC 52` clipboard builder (`kalita_tui::osc52`).
 */
use kalita_tui::{MAX_OSC52_BYTES, build_osc52, encode_base64};

#[test]
fn rfc4648_base64_vectors() {
    let vectors = [
        ("", ""),
        ("f", "Zg=="),
        (concat!("f", "o"), "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
        ("Привет", "0J/RgNC40LLQtdGC"),
    ];
    for (input, expected) in vectors {
        assert_eq!(encode_base64(input.as_bytes()), expected);
    }
}

#[test]
fn write_only_osc52_never_emits_read_query_and_sanitizes_hostile_input() {
    let hostile = "hello\x1b]52;c;?\x07\x1b[31m\u{202e}\u{e0001} world";
    let res = build_osc52(hostile, true, false, false);
    assert!(!res.truncated);
    assert_eq!(res.copied_bytes, "hello world".len());
    assert!(res.notice.is_none());

    let seq = res.sequence.expect("osc52 sequence");
    assert_eq!(
        seq,
        format!("\x1b]52;c;{}\x07", encode_base64(b"hello world"))
    );
    assert!(!seq.contains("52;c;?"));

    // Even copying literal "?" base64-encodes it and never emits a read query.
    let q = build_osc52("?", true, false, false);
    let q_seq = q.sequence.expect("question mark sequence");
    assert_eq!(q_seq, "\x1b]52;c;Pw==\x07");
    assert!(!q_seq.contains("52;c;?"));
}

#[test]
fn truncates_on_utf8_boundary_at_64_kib_and_emits_notice() {
    // 4-byte emoji repeated past 64 KiB so max_bytes falls inside a char if unaligned.
    let mut payload = String::from("a");
    while payload.len() <= MAX_OSC52_BYTES + 20 {
        payload.push('🦀');
    }
    let res = build_osc52(&payload, true, false, false);
    assert!(res.truncated);
    assert!(res.copied_bytes <= MAX_OSC52_BYTES);
    assert!(res.copied_bytes >= MAX_OSC52_BYTES - 3);
    assert!(
        res.notice
            .as_deref()
            .is_some_and(|n| n.contains("truncated") && n.contains("64 KiB"))
    );
    assert!(res.sequence.is_some());
}

#[test]
fn wraps_in_tmux_dcs_passthrough_and_reports_apple_terminal_notice() {
    let tmux_res = build_osc52("abc", true, true, false);
    assert_eq!(
        tmux_res.sequence.as_deref(),
        Some("\x1bPtmux;\x1b\x1b]52;c;YWJj\x07\x1b\\")
    );
    assert!(tmux_res.notice.is_none());

    let apple_res = build_osc52("abc", true, false, true);
    assert_eq!(apple_res.sequence.as_deref(), Some("\x1b]52;c;YWJj\x07"));
    assert!(
        apple_res
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("Terminal.app"))
    );

    let big_apple = build_osc52(&"x".repeat(MAX_OSC52_BYTES + 10), true, true, true);
    assert!(big_apple.truncated);
    let notice = big_apple.notice.expect("combined notice");
    assert!(notice.contains("truncated") && notice.contains("Terminal.app"));
}

#[test]
fn disabled_flag_emits_no_sequence_and_returns_notice() {
    let res = build_osc52("secret text", false, false, false);
    assert!(res.sequence.is_none());
    assert!(!res.truncated);
    assert_eq!(res.copied_bytes, 0);
    assert!(
        res.notice
            .as_deref()
            .is_some_and(|n| n.contains("disabled"))
    );
}
