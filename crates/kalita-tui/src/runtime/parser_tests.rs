/*!
 * Negative and edge-case unit tests for `kalita-tui::runtime::input_parser`:
 * oversized Bracketed Paste with split end marker, malformed/truncated CSI
 * interrupted by `Ctrl+C`/`Esc`/Cyrillic UTF-8, overlong CSI draining without
 * replaying parameter bytes, invalid UTF-8, surrogate/out-of-range Kitty CSI-u,
 * Cyrillic Kitty CSI-u, `PageDown`, unsolicited CPR / private-prefix CSI
 * rejection, xterm `modifyOtherKeys` (`27;<mod>;13~`), and malformed SGR mouse.
 */
use super::input_parser::InputParser;
use crate::composer::MAX_PASTE_BYTES;
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
};

fn press(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

#[test]
fn oversized_bracketed_paste_with_split_end_marker_is_bounded_and_recovers() {
    let mut parser = InputParser::default();
    let mut out = Vec::new();
    let cap = MAX_PASTE_BYTES + 4096;

    parser.feed(b"\x1b[200~", &mut out);
    let block = vec![b'A'; 64 * 1024];
    for _ in 0..20 {
        parser.feed(&block, &mut out);
    }
    assert_eq!(out, Vec::<Event>::new());

    // Split end marker `\x1b[201~` across two chunks, followed by normal input.
    parser.feed(b"tail\x1b[20", &mut out);
    assert_eq!(out, Vec::<Event>::new());
    parser.feed(b"1~ok", &mut out);

    assert_eq!(out.len(), 3);
    match &out[0] {
        Event::Paste(text) => {
            assert_eq!(text.len(), cap, "paste must be capped at MAX_PASTE_CAPTURE");
            assert!(text.bytes().all(|b| b == b'A'));
        }
        other => panic!("expected Paste, got {other:?}"),
    }
    assert_eq!(out[1], press(KeyCode::Char('o'), KeyModifiers::NONE));
    assert_eq!(out[2], press(KeyCode::Char('k'), KeyModifiers::NONE));
}

#[test]
fn truncated_csi_aborts_cleanly_for_ctrl_c_esc_cyrillic_and_overlong_params() {
    let mut parser = InputParser::default();
    let mut out = Vec::new();

    // Truncated CSI interrupted by Ctrl+C (`0x03`).
    parser.feed(b"\x1b[1;2\x03", &mut out);
    assert_eq!(out, vec![press(KeyCode::Char('c'), KeyModifiers::CONTROL)]);

    // Truncated CSI interrupted by a new valid CSI (starting with Esc).
    out.clear();
    parser.feed(b"\x1b[1;\x1b[6~", &mut out);
    assert_eq!(out, vec![press(KeyCode::PageDown, KeyModifiers::NONE)]);

    // Truncated CSI interrupted by standalone Esc flushed after timeout.
    out.clear();
    parser.feed(b"\x1b[12;\x1b", &mut out);
    assert!(parser.has_pending_esc());
    parser.flush_pending_esc(&mut out);
    assert_eq!(out, vec![press(KeyCode::Esc, KeyModifiers::NONE)]);

    // Truncated CSI interrupted by multi-byte Cyrillic UTF-8 (`Ж`).
    out.clear();
    let mut bytes = b"\x1b[1;".to_vec();
    bytes.extend_from_slice("Ж".as_bytes());
    parser.feed(&bytes, &mut out);
    assert_eq!(out, vec![press(KeyCode::Char('Ж'), KeyModifiers::NONE)]);

    // Overlong CSI (>= MAX_CSI_BYTES) drains cleanly without replaying param bytes as keys.
    out.clear();
    let mut overlong = b"\x1b[".to_vec();
    overlong.extend_from_slice(&[b'1'; 70]);
    overlong.push(b'm');
    overlong.push(b'x');
    parser.feed(&overlong, &mut out);
    assert_eq!(
        out,
        vec![press(KeyCode::Char('x'), KeyModifiers::NONE)],
        "malformed CSI parameter bytes must not replay as literal keystrokes"
    );

    // Overlong CSI interrupted by Ctrl+C aborts cleanly without swallowing Ctrl+C.
    out.clear();
    let mut overlong_intr = b"\x1b[".to_vec();
    overlong_intr.extend_from_slice(&[b'2'; 70]);
    overlong_intr.push(0x03);
    parser.feed(&overlong_intr, &mut out);
    assert_eq!(out, vec![press(KeyCode::Char('c'), KeyModifiers::CONTROL)]);
}

#[test]
fn parser_rejects_invalid_utf8_bad_kitty_codepoints_and_side_button_mouse_while_keeping_cyrillic_kitty()
 {
    let mut parser = InputParser::default();
    let mut out = Vec::new();

    // Invalid UTF-8 bytes dropped cleanly without stalling subsequent valid text.
    parser.feed(&[0xff, 0xfe, b'a'], &mut out);
    assert_eq!(out, vec![press(KeyCode::Char('a'), KeyModifiers::NONE)]);

    // Surrogate (`55296`), out-of-range (`999999999`), malformed SGR mouse (missing field / overflow /
    // invalid button 3), and side-button (`btn & 128`).
    out.clear();
    parser.feed(
        b"\x1b[55296u\x1b[999999999u\x1b[<0;1M\x1b[<999999;1;1M\x1b[<3;1;1M\x1b[<128;5;5M\x1b[<130;5;5m",
        &mut out,
    );
    assert_eq!(out, Vec::<Event>::new());

    // Valid Cyrillic Kitty CSI-u (`1095` = 'ч', mod `5` = Control, plus >255 u16 mod with lock bits).
    parser.feed(b"\x1b[1095;5u\x1b[97;261u\x1b[6~", &mut out);
    assert_eq!(
        out,
        vec![
            press(KeyCode::Char('ч'), KeyModifiers::CONTROL),
            press(KeyCode::Char('a'), KeyModifiers::CONTROL),
            press(KeyCode::PageDown, KeyModifiers::NONE),
        ]
    );
}

#[test]
fn csi_rejects_unsolicited_cpr_and_private_prefixes_and_decodes_modify_other_keys() {
    let mut parser = InputParser::default();
    let mut out = Vec::new();

    // Unsolicited CPR (`CSI 24;1R`), non-1 first param (`CSI 2;1A`), private-prefix CSI
    // (`?`, `>`, `=`, `<`), and incomplete `modifyOtherKeys` must all be ignored.
    parser.feed(
        b"\x1b[24;1R\x1b[2;1A\x1b[?1;2R\x1b[>1;2A\x1b[=1;2P\x1b[<1;2Q\x1b[27~\x1b[27;2~",
        &mut out,
    );
    assert_eq!(out, Vec::<Event>::new());

    // Valid unmodified/1-param CSI (`\x1b[A`, `\x1b[1;2R`) and xterm `modifyOtherKeys`
    // (`Shift+Enter` `\x1b[27;2;13~`, `Ctrl+Enter` `\x1b[27;5;13~`) decode cleanly.
    parser.feed(b"\x1b[A\x1b[1;2R\x1b[27;2;13~\x1b[27;5;13~", &mut out);
    assert_eq!(
        out,
        vec![
            press(KeyCode::Up, KeyModifiers::NONE),
            press(KeyCode::F(3), KeyModifiers::SHIFT),
            press(KeyCode::Enter, KeyModifiers::SHIFT),
            press(KeyCode::Enter, KeyModifiers::CONTROL),
        ]
    );
}
