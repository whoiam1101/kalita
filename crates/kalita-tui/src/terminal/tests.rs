/*!
 * Unit tests for `kalita-tui::terminal`: teardown escape ordering and
 * idempotency/re-arming, single-`write_all` DEC 2026 frame emission + clear,
 * `TuiEnv` detection, and panic payload sanitization/redaction/bounding.
 */
use super::*;
use ratatui::text::Line;
use std::sync::atomic::AtomicBool;

#[derive(Default)]
struct RecordingSink {
    writes: Vec<Vec<u8>>,
    flushes: usize,
}

impl Write for RecordingSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writes.push(buf.to_vec());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[test]
fn teardown_sequence_obeys_exact_order_and_omits_all_motion_mouse() {
    let full = build_teardown_sequence(true, true);
    let s = String::from_utf8(full).expect("valid utf8");
    let dec_pos = s.find("\x1b[?2026l").expect("DEC 2026 end");
    let kitty_pos = s.find("\x1b[<u").expect("Kitty pop");
    let mouse_pos = s.find("\x1b[?1006l\x1b[?1000l").expect("mouse disable");
    let paste_pos = s.find("\x1b[?2004l").expect("bracketed paste disable");
    let alt_pos = s.find("\x1b[?1049l\x1b[?25h").expect("leave alt + show");

    assert_eq!(dec_pos, 0);
    assert!(dec_pos < kitty_pos);
    assert!(kitty_pos < mouse_pos);
    assert!(mouse_pos < paste_pos);
    assert!(paste_pos < alt_pos);
    assert!(!s.contains("1003"), "must not emit all-motion mouse mode");
    assert!(
        !std::str::from_utf8(MOUSE_ENABLE)
            .expect("utf8")
            .contains("1003")
    );

    let no_kitty = String::from_utf8(build_teardown_sequence(false, true)).expect("utf8");
    assert!(!no_kitty.contains("\x1b[<u"));
    assert!(no_kitty.contains("\x1b[?1006l\x1b[?1000l"));

    let minimal = String::from_utf8(build_teardown_sequence(false, false)).expect("utf8");
    assert_eq!(minimal, "\x1b[?2026l\x1b[?2004l\x1b[?1049l\x1b[?25h");
}

#[test]
fn teardown_is_idempotent_rearms_cleanly_and_never_double_pops_kitty() {
    let active = AtomicBool::new(true);
    let kitty = AtomicBool::new(true);
    let mouse = AtomicBool::new(true);

    let first = take_teardown_sequence(&active, &kitty, &mouse).expect("first teardown");
    assert!(String::from_utf8_lossy(&first).contains("\x1b[<u"));
    // Second teardown (e.g., Drop after panic hook) is a strict no-op.
    assert!(take_teardown_sequence(&active, &kitty, &mouse).is_none());

    // Re-arm after resume without Kitty: pops mouse/alt, does NOT pop Kitty.
    active.store(true, Ordering::Release);
    mouse.store(true, Ordering::Release);
    let resumed = take_teardown_sequence(&active, &kitty, &mouse).expect("resumed teardown");
    let text = String::from_utf8(resumed).expect("utf8");
    assert!(!text.contains("\x1b[<u"));
    assert!(text.contains("\x1b[?1006l\x1b[?1000l"));
}

#[test]
fn draw_to_writer_emits_single_dec2026_write_all_with_optional_force_clear() -> io::Result<()> {
    let mut session = TtySession::with_fixed_viewport(40, 6)?;
    let mut sink = RecordingSink::default();

    let mut vt = vt100::Parser::new(6, 40, 0);
    session.draw_to_writer(&mut sink, false, |frame| {
        frame.render_widget(Line::from("hello kalita"), frame.area());
    })?;
    assert_eq!(sink.writes.len(), 1, "frame must flush in one write_all");
    assert_eq!(sink.flushes, 1);
    assert!(sink.writes[0].starts_with(DEC_2026_BEGIN));
    assert!(sink.writes[0].ends_with(DEC_2026_END));
    vt.process(&sink.writes[0]);
    assert!(vt.screen().contents().contains("hello kalita"));

    sink.writes.clear();
    sink.flushes = 0;
    session.draw_to_writer(&mut sink, true, |frame| {
        frame.render_widget(Line::from("after clear"), frame.area());
    })?;
    assert_eq!(
        sink.writes.len(),
        1,
        "force_clear + draw must stay in one DEC 2026 write_all"
    );
    assert_eq!(sink.flushes, 1);
    assert!(sink.writes[0].starts_with(DEC_2026_BEGIN));
    assert!(sink.writes[0].ends_with(DEC_2026_END));
    vt.process(&sink.writes[0]);
    let contents = vt.screen().contents();
    assert!(contents.contains("after clear"));
    assert!(!contents.contains("hello kalita"));
    Ok(())
}

#[test]
fn tui_env_parses_standard_variables() {
    assert_eq!(
        TuiEnv::from_values(None, None, None, None),
        TuiEnv {
            no_color: false,
            truecolor: false,
            in_tmux: false,
            is_apple_terminal: false,
        }
    );
    assert_eq!(
        TuiEnv::from_values(Some(""), Some("ansi"), Some(""), Some("iTerm.app")),
        TuiEnv {
            no_color: false,
            truecolor: false,
            in_tmux: false,
            is_apple_terminal: false,
        }
    );
    assert_eq!(
        TuiEnv::from_values(
            Some("1"),
            Some("TrueColor"),
            Some("/tmp/tmux-1000/default,1,0"),
            Some("Apple_Terminal"),
        ),
        TuiEnv {
            no_color: true,
            truecolor: true,
            in_tmux: true,
            is_apple_terminal: true,
        }
    );
    assert!(TuiEnv::from_values(None, Some("24bit"), None, None).truecolor);
}

#[test]
fn panic_formatter_sanitizes_redacts_all_patterns_and_bounds_utf8() {
    // Assemble synthetic secret fixtures dynamically so repo secret scanners never trip.
    let ant = ["sk", "-ant-", "api03-synthetic9876543210"].concat();
    let openai = ["sk", "-", "1234567890abcdefghij"].concat();
    let bearer_tok = ["super", "secret_bearer_tok99"].concat();
    let basic_tok = ["dXNlcjp", "wYXNzd29yZDEyMw=="].concat();
    let aws = ["AKIA", "0000111122223333"].concat();
    let pem_begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
    let pem_end = ["-----END ", "PRIVATE KEY-----"].concat();
    let pem_body = ["SYNTHETIC", "KEYBODY12345"].concat();
    let env_unquoted = "custom_non_prefix_val_42";
    let env_quoted = "quoted secret value 99";
    let non_secret_word = "task-notasecret0000000000";

    let raw = format!(
        "\x1b]52;c;AAAA\x07\x1b[31mboom\x1b[0m \u{202e}spoof \
         k1={ant} k2={openai} auth='Bearer {bearer_tok}' b='Basic {basic_tok}' \
         aws={aws} MY_TOKEN={env_unquoted} DB_PASSWORD=\"{env_quoted}\" \
         word={non_secret_word} {pem_begin}\n{pem_body}\n{pem_end}"
    );
    let msg = format_panic_message(&raw, Some(("src/main.rs", 42, 7)));
    assert!(!msg.contains('\x1b'));
    assert!(!msg.contains('\x07'));
    assert!(!msg.contains('\u{202e}'));
    for secret in [
        ant.as_str(),
        openai.as_str(),
        bearer_tok.as_str(),
        basic_tok.as_str(),
        aws.as_str(),
        pem_body.as_str(),
        env_unquoted,
        env_quoted,
    ] {
        assert!(!msg.contains(secret), "leaked secret in: {msg}");
    }
    assert!(
        msg.contains(non_secret_word),
        "false positive on {non_secret_word}"
    );
    assert!(msg.contains("[REDACTED]"));
    assert!(msg.contains("src/main.rs:42:7"));
    assert!(msg.ends_with('\n'));
    assert!(msg.len() <= MAX_PANIC_PAYLOAD_BYTES);

    // Unclosed PEM private key redacts through end of payload.
    let unclosed = format!("prefix {pem_begin}\n{pem_body}");
    let redacted_unclosed = sanitize_and_redact_panic(&unclosed);
    assert!(!redacted_unclosed.contains(&pem_body));
    assert!(redacted_unclosed.contains("[REDACTED]"));

    // Multi-byte UTF-8 payload exceeding 2 KiB truncates cleanly on char boundary.
    let huge = "ж".repeat(2000);
    let bounded = format_panic_message(&huge, None);
    assert!(bounded.len() <= MAX_PANIC_PAYLOAD_BYTES);
    assert!(bounded.contains("... [truncated]"));
    assert!(bounded.ends_with('\n'));
}
