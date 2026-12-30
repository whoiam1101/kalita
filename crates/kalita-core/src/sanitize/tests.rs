/*!
 * Unit and invariant tests for `kalita_core::sanitize` stream automaton.
 */
use super::*;

mod visible;

pub(super) const FORBIDDEN_UNICODE_RANGES: [std::ops::RangeInclusive<char>; 10] = [
    '\u{00ad}'..='\u{00ad}',
    '\u{061c}'..='\u{061c}',
    '\u{200b}'..='\u{200f}',
    '\u{2028}'..='\u{2029}',
    '\u{202a}'..='\u{202e}',
    '\u{2060}'..='\u{2064}',
    '\u{2066}'..='\u{2069}',
    '\u{206a}'..='\u{206f}',
    '\u{feff}'..='\u{feff}',
    '\u{e0000}'..='\u{e007f}',
];

pub(super) fn assert_clean_sanitized(mode: SanitizeMode, out: &str) {
    for ch in out.chars() {
        assert_ne!(ch, '\x1b', "raw ESC leaked in {out:?}");
        assert_ne!(ch, '\x7f', "DEL leaked in {out:?}");
        assert!(!('\u{0080}'..='\u{009f}').contains(&ch), "C1 {ch:?} leaked");
        assert!(!is_forbidden_unicode(ch), "forbidden Unicode {ch:?} leaked");
        match mode {
            SanitizeMode::SingleLine => {
                assert!(!('\u{0000}'..='\u{001f}').contains(&ch), "C0 {ch:?} leaked");
            }
            SanitizeMode::MultiLine => {
                if ch != '\n' {
                    assert!(!('\u{0000}'..='\u{001f}').contains(&ch), "C0 {ch:?} leaked");
                }
            }
        }
    }
}

pub(super) fn assert_clean_visible(out: &str) {
    for ch in out.chars() {
        assert_ne!(ch, '\x7f', "DEL leaked in {out:?}");
        assert!(!('\u{0080}'..='\u{009f}').contains(&ch), "C1 {ch:?} leaked");
        assert!(!is_forbidden_unicode(ch), "forbidden Unicode {ch:?} leaked");
        if ch != '\n' {
            assert!(!('\u{0000}'..='\u{001f}').contains(&ch), "C0 {ch:?} leaked");
        }
    }
}

fn push_char_by_char(mode: SanitizeMode, input: &str) -> String {
    let mut san = StreamSanitizer::new(mode);
    let mut out = String::new();
    let mut buf = [0u8; 4];
    for ch in input.chars() {
        san.push_str(ch.encode_utf8(&mut buf), &mut out);
    }
    out
}

#[test]
fn strips_seven_bit_csi_variants() {
    assert_eq!(sanitize_single_line("\x1b[31mred\x1b[0m"), "red");
    assert_eq!(sanitize_single_line("\x1b[?2026hsync\x1b[?2026l"), "sync");
    assert_eq!(
        sanitize_single_line("\x1b[>4;2mmod\x1b[38:2::1:2:3m!"),
        "mod!"
    );
    // Single and multiple CSI intermediates, plus final-byte endpoints `@` and `~`.
    assert_eq!(sanitize_single_line("a\x1b[2 qb"), "ab");
    assert_eq!(sanitize_single_line("a\x1b[2 !qb"), "ab");
    assert_eq!(sanitize_single_line("a\x1b[1@b\x1b[200~c\x1b[201~"), "abc");
    // Parameter after intermediate enters CsiIgnore until final byte.
    assert_eq!(sanitize_single_line("a\x1b[2 3 !mb"), "ab");
    // Embedded C0/DEL inside CSI does not let the final byte leak.
    assert_eq!(sanitize_single_line("a\x1b[31\x00\x7fmok"), "aok");
    assert_eq!(sanitize_single_line("a\x1b[2 \x00\x7fqok"), "aok");
    assert_eq!(sanitize_single_line("a\x1b[2 3\x00\x7fmok"), "aok");
}

#[test]
fn strips_osc_and_string_controls() {
    // OSC 52, OSC 8, OSC 0/2 with BEL, 7-bit ST, and 8-bit ST, including UTF-8 payload.
    assert_eq!(sanitize_single_line("a\x1b]52;c;SGVsbG8=\x07b"), "ab");
    assert_eq!(
        sanitize_single_line("a\x1b]8;;https://ex.com\x1b\\link\x1b]8;;\x1b\\"),
        "alink"
    );
    assert_eq!(sanitize_single_line("a\x1b]0;Заголовок\u{009c}b"), "ab");
    assert_eq!(sanitize_single_line("\x1b]\x1b\\ok"), "ok");

    // DCS, SOS, PM, APC terminated by 7-bit ST and 8-bit ST; BEL does NOT terminate them.
    assert_eq!(sanitize_single_line("a\x1bP1$r\x07hidden\x1b\\b"), "ab");
    assert_eq!(sanitize_single_line("a\x1bXsecret\x07still\u{009c}b"), "ab");
    assert_eq!(sanitize_single_line("a\x1b^private\x1b\\b"), "ab");
    assert_eq!(sanitize_single_line("a\x1b_app\u{009c}b"), "ab");

    // Nested tmux DCS passthrough (BEL and doubled-ESC ST variants).
    assert_eq!(
        sanitize_single_line("\x1bPtmux;\x1b\x1b]52;c;SGVsbG8=\x07\x1b\\ok"),
        "ok"
    );
    assert_eq!(
        sanitize_single_line("\x1bPtmux;\x1b\x1b]52;c;SGVsbG8=\x1b\x1b\\\x1b\\ok"),
        "ok"
    );
}

#[test]
fn strips_nf_and_two_byte_esc_sequences() {
    assert_eq!(sanitize_single_line("\x1bcreset"), "reset");
    assert_eq!(sanitize_single_line("\x1b7saved\x1b8"), "saved");
    assert_eq!(sanitize_single_line("\x1b(0graph\x1b(B"), "graph");
    assert_eq!(sanitize_single_line("\x1b#8fill\x1b !0ok"), "fillok");
    assert_eq!(sanitize_single_line("\x1b\\lone-st"), "lone-st");
    // Embedded C0/DEL inside Escape and EscIntermediate.
    assert_eq!(sanitize_single_line("a\x1b\x00\x7fcb"), "ab");
    assert_eq!(sanitize_single_line("a\x1b(\x00\x7f0b"), "ab");
}

#[test]
fn strips_eight_bit_c1_controls() {
    assert_eq!(sanitize_single_line("a\u{009b}31mb"), "ab");
    assert_eq!(sanitize_single_line("a\u{009d}52;c;abc\x07b"), "ab");
    assert_eq!(sanitize_single_line("a\u{009d}0;title\u{009c}b"), "ab");
    assert_eq!(sanitize_single_line("a\u{0090}dcs\x07more\u{009c}b"), "ab");
    assert_eq!(sanitize_single_line("a\u{0098}sos\x1b\\b"), "ab");
    assert_eq!(sanitize_single_line("a\u{009e}pm\u{009c}b"), "ab");
    assert_eq!(sanitize_single_line("a\u{009f}apc\u{009c}b"), "ab");

    // All non-introducer C1 characters are stripped in Ground.
    for ch in '\u{0080}'..='\u{009f}' {
        if matches!(
            ch,
            '\u{0090}' | '\u{0098}' | '\u{009b}' | '\u{009d}' | '\u{009e}' | '\u{009f}'
        ) {
            continue;
        }
        let s = format!("x{ch}y");
        assert_eq!(sanitize_single_line(&s), "xy", "failed for {ch:?}");
    }
}

#[test]
fn handles_interrupts_and_non_ascii_aborts() {
    // CAN and SUB abort any in-progress sequence cleanly.
    assert_eq!(sanitize_single_line("\x1b\x18ok"), "ok");
    assert_eq!(sanitize_single_line("\x1b(\x1aok"), "ok");
    assert_eq!(sanitize_single_line("\x1b[31\x18ok"), "ok");
    assert_eq!(sanitize_single_line("\x1b[2 \x1aok"), "ok");
    assert_eq!(sanitize_single_line("\x1b[2 3\x18ok"), "ok");
    assert_eq!(sanitize_single_line("\x1b]0;abc\x1aok"), "ok");
    assert_eq!(sanitize_single_line("\x1bPabc\x18ok"), "ok");

    // New ESC or C1 interrupts an in-progress sequence without leaking bytes.
    assert_eq!(sanitize_single_line("\x1b\x1b[31mok"), "ok");
    assert_eq!(sanitize_single_line("\x1b[31\x1b[32mok"), "ok");
    assert_eq!(sanitize_single_line("\x1b[31\u{009b}32mok"), "ok");
    assert_eq!(sanitize_single_line("\x1b[31\u{0085}ok"), "ok");
    assert_eq!(sanitize_single_line("\x1b]0;foo\x1b[31mok"), "ok");
    assert_eq!(sanitize_single_line("\x1bPfoo\x1b[31mok"), "ok");

    // Non-ASCII characters abort Escape/EscIntermediate/CSI and are processed in Ground.
    assert_eq!(sanitize_single_line("\x1bПривет"), "Привет");
    assert_eq!(sanitize_single_line("\x1b(Привет"), "Привет");
    assert_eq!(sanitize_single_line("\x1b[31Привет"), "Привет");
    assert_eq!(sanitize_single_line("\x1b[2 Привет"), "Привет");
    assert_eq!(sanitize_single_line("\x1b[2 3Привет"), "Привет");
    // Forbidden Unicode immediately after truncated ESC/CSI is still stripped.
    assert_eq!(sanitize_single_line("\x1b[31\u{202e}ok"), "ok");
}

#[test]
fn strips_c0_del_bidi_and_invisible_cf_and_tags() {
    // C0 (other than \t, \n, \r, ESC) and DEL.
    for byte in 0u8..=0x1fu8 {
        if matches!(byte, b'\t' | b'\n' | b'\r' | 0x1b) {
            continue;
        }
        let s = format!("a{}b", byte as char);
        assert_eq!(sanitize_single_line(&s), "ab", "single-line C0 {byte:#x}");
        assert_eq!(sanitize_multi_line(&s), "ab", "multi-line C0 {byte:#x}");
    }
    assert_eq!(sanitize_single_line("a\x7fb"), "ab");
    assert_eq!(sanitize_multi_line("a\x7fb"), "ab");

    for range in FORBIDDEN_UNICODE_RANGES {
        for ch in range {
            let s = format!("a{ch}b");
            assert_eq!(sanitize_single_line(&s), "ab", "{ch:?}");
            assert_eq!(sanitize_multi_line(&s), "ab", "{ch:?}");
        }
    }
}

#[test]
fn single_line_and_multi_line_whitespace_normalization() {
    // SingleLine: \n, \r, \r\n, \t collapse to spaces.
    assert_eq!(sanitize_single_line("a\nb\tc\rd"), "a b c d");
    assert_eq!(sanitize_single_line("a\r\nb\r\nc"), "a b c");
    assert_eq!(sanitize_single_line("a\r\rb"), "a  b");
    assert_eq!(sanitize_single_line("a\n\nb"), "a  b");
    assert_eq!(sanitize_single_line("a\r"), "a ");
    assert_eq!(sanitize_single_line("a\r\x1b[31m\nb"), "a  b");

    // MultiLine: preserves \n, normalizes \r\n -> \n, strips bare \r, expands \t -> 4 spaces.
    assert_eq!(sanitize_multi_line("a\r\nb\rc\n\td"), "a\nbc\n    d");
    assert_eq!(sanitize_multi_line("a\r\r\nb"), "a\nb");
    assert_eq!(sanitize_multi_line("\r"), "");

    // Split \r and \n across chunks in both modes.
    let mut sl = StreamSanitizer::new(SanitizeMode::SingleLine);
    let mut sl_out = sl.push("line1\r");
    sl_out.push_str(&sl.push("\nline2"));
    assert_eq!(sl_out, "line1 line2");

    let mut ml = StreamSanitizer::new(SanitizeMode::MultiLine);
    let mut ml_out = ml.push("line1\r");
    ml_out.push_str(&ml.push("\nline2\r"));
    ml_out.push_str(&ml.push("bare\t!"));
    assert_eq!(ml_out, "line1\nline2bare    !");
}

#[test]
fn chunk_splitting_and_reset_behavior() {
    let payload = concat!(
        "head\r\n",
        "\x1b]52;c;SGVsbG8=\x07",
        "\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\",
        "\x1b[38;5;196mred\x1b[0m\t",
        "\x1bPignored\x1b\\",
        "\x1b(0ok",
        "\u{009b}31m\u{009d}0;Привет\u{009c}",
        "\u{202e}\u{2066}\u{feff}\u{e0001}tail\r!"
    );

    let cases = [
        (SanitizeMode::SingleLine, "head clickred oktail !"),
        (SanitizeMode::MultiLine, "head\nclickred    oktail!"),
    ];
    for (mode, expected) in cases {
        let whole = StreamSanitizer::new(mode).push(payload);
        assert_eq!(whole, expected);
        assert_eq!(push_char_by_char(mode, payload), expected);
        assert_clean_sanitized(mode, &whole);

        // Every char boundary split (including 0 and len) plus empty chunk in between.
        let mut splits: Vec<usize> = payload.char_indices().map(|(i, _)| i).collect();
        splits.push(payload.len());
        for idx in splits {
            let (left, right) = payload.split_at(idx);
            let mut san = StreamSanitizer::new(mode);
            let mut out = String::new();
            san.push_str(left, &mut out);
            san.push_str("", &mut out);
            san.push_str(right, &mut out);
            assert_eq!(out, expected, "split at byte {idx} for {mode:?}");
        }
    }

    // push_str appends to a non-empty buffer without overwriting prior contents.
    let mut san = StreamSanitizer::new(SanitizeMode::SingleLine);
    let mut buf = String::from("prefix:");
    san.push_str("a\x1b[31mb", &mut buf);
    assert_eq!(buf, "prefix:ab");

    // Reset discards any half-open sequence or pending CR.
    assert_eq!(san.push("a\x1b]52;partial"), "a");
    san.reset();
    assert_eq!(san.push("fresh\r"), "fresh ");
    san.reset();
    assert_eq!(san.push("\nnext"), " next");
}

#[test]
fn pending_sequence_cap_bounds_unterminated_sequences_without_leaking_esc() {
    // Exactly MAX_PENDING_BYTES (256) bytes before terminator is fully stripped.
    let exact_osc = format!("\x1b]{}\x07ok", "a".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&exact_osc), "ok");
    assert_eq!(
        push_char_by_char(SanitizeMode::SingleLine, &exact_osc),
        "ok"
    );

    // One byte over MAX_PENDING_BYTES aborts to Ground; trailing ESC \ or U+009C is stripped.
    let over_osc = format!("\x1b]{}Z\x1b\\ok", "a".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&over_osc), "Zok");
    let over_st8 = format!("\x1b]{}Z\u{009c}ok", "a".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&over_st8), "Zok");

    // Forbidden characters landing at MAX_PENDING_BYTES + 1 or straddling 255 -> 257+ are stripped.
    let over_bidi = format!("\x1b]{}\u{202e}ok", "a".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&over_bidi), "ok");
    let straddle_bidi = format!("\x1b]{}\u{202e}ok", "a".repeat(MAX_PENDING_BYTES - 3));
    assert_eq!(sanitize_single_line(&straddle_bidi), "ok");
    let over_nul = format!("\x1b]{}\x00ok", "a".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&over_nul), "ok");
    let over_csi_next = format!("\x1b]{}\x1b[31mok", "a".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&over_csi_next), "ok");

    // Multi-byte printable UTF-8 crossing the 256-byte boundary inside OSC aborts cleanly to Ground.
    let utf8_edge = format!("\x1b]{}Я\x07ok", "a".repeat(MAX_PENDING_BYTES - 3));
    assert_eq!(sanitize_single_line(&utf8_edge), "Яok");

    // Unterminated CSI and DCS cannot blackhole subsequent output (exact overflow output).
    let long_csi = format!("\x1b[{}tail", "0".repeat(MAX_PENDING_BYTES));
    assert_eq!(sanitize_single_line(&long_csi), "00tail");
    let long_dcs = format!("\x1bP{}tail\x1b\\", "x".repeat(MAX_PENDING_BYTES));
    assert_eq!(sanitize_single_line(&long_dcs), "xxtail");

    // 8-bit C1 introducers (2 UTF-8 bytes each) at exact 256-byte boundary and 257-byte overflow.
    let c1_csi_exact = format!("\u{009b}{}mTAIL", "0".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&c1_csi_exact), "TAIL");
    let c1_csi_over = format!("\u{009b}{}0mTAIL", "0".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&c1_csi_over), "0mTAIL");

    let c1_osc_exact = format!("\u{009d}{}\x07TAIL", "a".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&c1_osc_exact), "TAIL");
    let c1_osc_over = format!("\u{009d}{}Z\u{009c}TAIL", "a".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&c1_osc_over), "ZTAIL");

    let c1_dcs_exact = format!("\u{0090}{}\u{009c}TAIL", "x".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&c1_dcs_exact), "TAIL");
    let c1_dcs_over = format!("\u{0090}{}Z\u{009c}TAIL", "x".repeat(MAX_PENDING_BYTES - 2));
    assert_eq!(sanitize_single_line(&c1_dcs_over), "ZTAIL");
}

#[test]
fn deterministic_adversarial_fuzz_preserves_security_invariants() {
    const ALPHABET_STR: &str = concat!(
        "a0 ;[]\\PX^_(mq\n\r\t",
        "\x00\x07\x18\x1a\x1b\x7f",
        "\u{0085}\u{0090}\u{0098}\u{009b}\u{009c}\u{009d}\u{009e}\u{009f}",
        "\u{00ad}\u{061c}\u{200b}\u{2028}\u{202e}\u{2060}\u{2066}\u{206a}\u{feff}\u{e0001}Ж"
    );
    let alphabet: Vec<char> = ALPHABET_STR.chars().collect();
    let alphabet_len = alphabet.len() as u64;

    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next_u64 = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    for _ in 0..200 {
        let len = (next_u64() % 320) as usize + 1;
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            let idx = (next_u64() % alphabet_len) as usize;
            s.push(alphabet[idx]);
        }

        for mode in [SanitizeMode::SingleLine, SanitizeMode::MultiLine] {
            let whole = StreamSanitizer::new(mode).push(&s);
            let split = push_char_by_char(mode, &s);
            assert_eq!(split, whole);
            assert_clean_sanitized(mode, &whole);
        }

        let vis = escape_visible(&s);
        assert_clean_visible(&vis.text);
        assert_eq!(vis.hidden_chars, vis.text != s);
    }
}
