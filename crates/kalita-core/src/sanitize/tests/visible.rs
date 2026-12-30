/*!
 * Unit tests for `escape_visible` and boundary-adjacent allowed Unicode characters.
 */
use super::{FORBIDDEN_UNICODE_RANGES, assert_clean_visible};
use crate::sanitize::{
    HIDDEN_CHARS_WARNING, escape_visible, sanitize_multi_line, sanitize_single_line,
};

#[test]
fn preserves_plain_ascii_unicode_empty_and_newline() {
    assert_eq!(HIDDEN_CHARS_WARNING, "[! hidden chars]");

    for clean in [
        "",
        "\n",
        "Hello, Привет, 日本語, café 🚀 — ok!",
        "echo 'Привет'\ngit status --short\n",
        r"printf '\x1b[31m\r\t\u{202e}'",
    ] {
        let vis = escape_visible(clean);
        assert_eq!(vis.text, clean);
        assert!(!vis.hidden_chars);
        assert_clean_visible(&vis.text);
    }

    let plain = "Hello, Привет, 日本語, café 🚀 — ok!";
    assert_eq!(sanitize_single_line(plain), plain);
    assert_eq!(sanitize_multi_line(plain), plain);
}

#[test]
fn preserves_boundary_adjacent_allowed_characters() {
    const ALLOWED_ADJACENT: &[char] = &[
        '\u{007e}',
        '\u{00a0}',
        '\u{00ac}',
        '\u{00ae}',
        '\u{061b}',
        '\u{061d}',
        '\u{200a}',
        '\u{2010}',
        '\u{2027}',
        '\u{202f}',
        '\u{205f}',
        '\u{2065}',
        '\u{2070}',
        '\u{fefe}',
        '\u{ff00}',
        '\u{e0080}',
    ];

    for &ch in ALLOWED_ADJACENT {
        let s = format!("a{ch}b");
        assert_eq!(sanitize_single_line(&s), s, "single-line {ch:?}");
        assert_eq!(sanitize_multi_line(&s), s, "multi-line {ch:?}");
        let vis = escape_visible(&s);
        assert_eq!(vis.text, s, "escape_visible {ch:?}");
        assert!(!vis.hidden_chars, "unexpected hidden_chars for {ch:?}");
    }
}

#[test]
fn escape_visible_escapes_every_hidden_character_individually() {
    // Every C0 control except \n (including \t -> \t, \r -> \r) and DEL.
    for byte in 0u8..=0x1fu8 {
        if byte == b'\n' {
            continue;
        }
        let ch = byte as char;
        let expected = match byte {
            b'\t' => String::from("\\t"),
            b'\r' => String::from("\\r"),
            _ => format!("\\x{byte:02x}"),
        };
        let vis = escape_visible(&ch.to_string());
        assert!(vis.hidden_chars, "C0 {byte:#x} must set hidden_chars");
        assert_eq!(vis.text, expected, "C0 {byte:#x}");
        assert_clean_visible(&vis.text);
    }

    let del = escape_visible("\x7f");
    assert!(del.hidden_chars);
    assert_eq!(del.text, "\\x7f");

    // Every 8-bit C1 control.
    for ch in '\u{0080}'..='\u{009f}' {
        let vis = escape_visible(&ch.to_string());
        assert!(vis.hidden_chars, "C1 {ch:?} must set hidden_chars");
        assert_eq!(vis.text, format!("\\u{{{:04x}}}", u32::from(ch)));
        assert_clean_visible(&vis.text);
    }

    // Every forbidden Unicode character (SHY, ALM, BiDi, separators, Cf, Tag block).
    for range in FORBIDDEN_UNICODE_RANGES {
        for ch in range {
            let vis = escape_visible(&ch.to_string());
            assert!(vis.hidden_chars, "{ch:?} must set hidden_chars");
            assert_eq!(vis.text, format!("\\u{{{:04x}}}", u32::from(ch)));
            assert_clean_visible(&vis.text);
        }
    }
}

#[test]
fn escape_visible_renders_combined_spoofing_payload() {
    let spoofing = concat!(
        "rm -rf /\t\r\x1b[31m\x00\x07\x7f",
        "\u{0080}\u{009b}\u{00ad}\u{061c}\u{200b}",
        "\u{2028}\u{202e}\u{2060}\u{2066}\u{206a}\u{feff}\u{e0001}\u{e007f}\nok"
    );
    let vis = escape_visible(spoofing);
    assert!(vis.hidden_chars);
    assert_eq!(
        vis.text,
        concat!(
            "rm -rf /\\t\\r\\x1b[31m\\x00\\x07\\x7f",
            "\\u{0080}\\u{009b}\\u{00ad}\\u{061c}\\u{200b}",
            "\\u{2028}\\u{202e}\\u{2060}\\u{2066}\\u{206a}\\u{feff}\\u{e0001}\\u{e007f}\nok"
        )
    );
    assert_clean_visible(&vis.text);
}
