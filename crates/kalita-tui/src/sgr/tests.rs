/*!
 * Unit tests for `kalita_tui::sgr`: strict `SGR` allowlist, compound rejection,
 * cross-chunk escapes and `MAX_PENDING_BYTES` cap, `\r`/`\r\n` progress
 * overwrites, line-end style reset, `NO_COLOR`, and zero hostile leakage.
 */
use super::*;

fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn assert_no_hostile_chars(lines: &[Line<'_>]) {
    for line in lines {
        for span in &line.spans {
            for ch in span.content.chars() {
                assert!(
                    !('\u{0000}'..='\u{001f}').contains(&ch)
                        && ch != '\x7f'
                        && !('\u{0080}'..='\u{009f}').contains(&ch)
                        && !is_forbidden_unicode(ch),
                    "hostile char {ch:?} leaked into span {:?}",
                    span.content
                );
            }
        }
    }
}

#[test]
fn parses_allowed_sgr_and_resets_style_at_line_end() {
    let lines = parse_sgr(
        "\x1b[1;32mok\x1b[m plain\x1b[2;91mbright\nnext line\n",
        false,
    );
    assert_eq!(lines.len(), 2);
    assert_eq!(line_text(&lines[0]), "ok plainbright");
    assert_eq!(lines[0].spans.len(), 3);
    assert_eq!(
        lines[0].spans[0].style,
        Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)
    );
    assert_eq!(lines[0].spans[1].style, Style::new());
    assert_eq!(
        lines[0].spans[2].style,
        Style::new().fg(Color::LightRed).add_modifier(Modifier::DIM)
    );

    // Style from line 1 must not bleed into line 2.
    assert_eq!(line_text(&lines[1]), "next line");
    assert_eq!(lines[1].spans.len(), 1);
    assert_eq!(lines[1].spans[0].style, Style::new());
}

#[test]
fn rejects_disallowed_sgr_codes_private_markers_colons_and_compounds() {
    let cases = [
        "\x1b[7minverse",
        "\x1b[8mconceal",
        "\x1b[32;7mcompound_inv",
        "\x1b[1;8mcompound_conceal",
        "\x1b[38;5;196m256color",
        "\x1b[38:2:255:0:0mcolon",
        "\x1b[?31mquestion",
        "\x1b[>31mgreater",
        "\x1b[41mbg_red",
        "\u{009b}31mc1_csi",
    ];
    for input in cases {
        let lines = parse_sgr(input, false);
        assert_eq!(lines.len(), 1, "case: {input:?}");
        assert_no_hostile_chars(&lines);
        for span in &lines[0].spans {
            assert_eq!(
                span.style,
                Style::new(),
                "disallowed sequence must not style span in {input:?}"
            );
        }
    }
}

#[test]
fn no_color_keeps_bold_and_dim_while_suppressing_ansi_colors() {
    let lines = parse_sgr("\x1b[1;31merr\x1b[0;2;92mdim\x1b[39m", true);
    assert_eq!(lines.len(), 1);
    assert_eq!(line_text(&lines[0]), "errdim");
    assert_eq!(
        lines[0].spans[0].style,
        Style::new().add_modifier(Modifier::BOLD)
    );
    assert_eq!(
        lines[0].spans[1].style,
        Style::new().add_modifier(Modifier::DIM)
    );
}

#[test]
fn normalizes_cr_progress_overwrites_and_crlf_across_chunks() {
    let mut parser = SgrParser::new(false);
    let first = parser.push("10%\r");
    assert_eq!(first.len(), 0);
    assert_eq!(
        parser.current_line().as_ref().map(line_text).as_deref(),
        Some("10%")
    );

    let second = parser.push("\x1b[32m50%\r\x1b[32m100%\r");
    assert_eq!(second.len(), 0);
    let live = parser.current_line().expect("live progress line");
    assert_eq!(line_text(&live), "100%");
    assert_eq!(live.spans[0].style, Style::new().fg(Color::Green));

    // Chunk boundary between `\r` and `\n` finishes line without erasing it.
    let done = parser.push("\nhello\r\nworld\n");
    assert_eq!(done.len(), 3);
    assert_eq!(line_text(&done[0]), "100%");
    assert_eq!(line_text(&done[1]), "hello");
    assert_eq!(line_text(&done[2]), "world");
}

#[test]
fn handles_split_escape_chunks_and_max_pending_bytes_cap() {
    let mut parser = SgrParser::new(false);
    assert_eq!(parser.push("a\x1b[").len(), 0);
    assert_eq!(parser.push("34").len(), 0);
    let lines = parser.push("mb\n");
    assert_eq!(lines.len(), 1);
    assert_eq!(line_text(&lines[0]), "ab");
    assert_eq!(lines[0].spans[0].style, Style::new());
    assert_eq!(lines[0].spans[1].style, Style::new().fg(Color::Blue));

    // Unterminated OSC exceeding MAX_PENDING_BYTES aborts cleanly without leaking ESC.
    let mut flood = String::from("\x1b]52;c;");
    flood.push_str(&"A".repeat(MAX_PENDING_BYTES + 16));
    flood.push_str("\x1b\\ok\n");
    let out = parse_sgr(&flood, false);
    assert_no_hostile_chars(&out);
    assert!(line_text(&out[0]).ends_with("ok"));
}

#[test]
fn strips_osc_dcs_bidi_tags_c0_c1_and_expands_tabs() {
    let hostile = "hi\t\x1b]52;c;AAAA\x07\x1b]8;;https://evil\x1b\\link\x1b]8;;\x1b\\\x1bPignored\x1b\\\u{202e}rtl\u{e0041}\x00\x7f\u{0085}end\n";
    let lines = parse_sgr(hostile, false);
    assert_eq!(lines.len(), 1);
    assert_no_hostile_chars(&lines);
    assert_eq!(line_text(&lines[0]), "hi    linkrtlend");
}

#[test]
fn reset_empty_current_line_and_trailing_cr_at_finish() {
    let mut parser = SgrParser::new(false);
    assert_eq!(parser.current_line(), None);

    let _ = parser.push("\x1b[32mpartial");
    assert_eq!(
        parser.current_line().as_ref().map(line_text).as_deref(),
        Some("partial")
    );
    parser.reset();
    assert_eq!(parser.current_line(), None);
    let after = parser.push("plain\n");
    assert_eq!(after[0].spans[0].style, Style::new());

    // Trailing `\r` at EOF preserves the line on finish().
    let _ = parser.push("final\r");
    let finished = parser.finish().expect("final line");
    assert_eq!(line_text(&finished), "final");
    assert_eq!(parser.current_line(), None);
}

#[test]
fn rejected_sgr_preserves_active_style_and_handles_overflow_and_other_csi() {
    // Active green style must remain intact when a rejected single/compound SGR arrives.
    let lines = parse_sgr(
        "\x1b[32mgreen\x1b[1;8mstill\x1b[7malso\x1b[999999mover\x1b[39mreset\n",
        false,
    );
    assert_eq!(lines.len(), 1);
    assert_eq!(line_text(&lines[0]), "greenstillalsooverreset");
    assert_eq!(lines[0].spans.len(), 2);
    assert_eq!(lines[0].spans[0].content, "greenstillalsoover");
    assert_eq!(lines[0].spans[0].style, Style::new().fg(Color::Green));
    assert_eq!(lines[0].spans[1].content, "reset");
    assert_eq!(lines[0].spans[1].style, Style::new().fg(Color::Reset));

    // Oversized CSI > MAX_PENDING_BYTES, non-m CSI, ESC/CSI intermediates, and CAN/SUB aborts.
    let oversized_csi = format!("\x1b[{}mTAIL\n", "1;".repeat(MAX_PENDING_BYTES));
    let out = parse_sgr(&oversized_csi, false);
    assert_no_hostile_chars(&out);
    assert!(line_text(&out[0]).ends_with("TAIL"));

    let misc = "\x1b[2J\x1b[H\x1b(0\x1b[1 p\x1b[31\x18aborted\x1b]0;t\x1aok\n";
    let misc_lines = parse_sgr(misc, false);
    assert_eq!(misc_lines.len(), 1);
    assert_no_hostile_chars(&misc_lines);
    assert_eq!(line_text(&misc_lines[0]), "abortedok");
    assert_eq!(misc_lines[0].spans[0].style, Style::new());
}

#[test]
fn strips_every_forbidden_unicode_scalar_matching_core_sanitizer() {
    use kalita_core::sanitize::sanitize_single_line;

    let ranges = [
        0x0000u32..=0x001f,
        0x007f..=0x009f,
        0x00ad..=0x00ad,
        0x061c..=0x061c,
        0x200b..=0x200f,
        0x2028..=0x202e,
        0x2060..=0x206f,
        0xfeff..=0xfeff,
        0xe0000..=0xe007f,
    ];
    for range in ranges {
        for cp in range {
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            if matches!(ch, '\n' | '\r' | '\t' | ' ') {
                continue;
            }
            let sample = format!("A{ch}B");
            if sanitize_single_line(&sample) == "AB" {
                let parsed = parse_sgr(&sample, false);
                assert_eq!(
                    parsed.len(),
                    1,
                    "expected single line for forbidden scalar U+{cp:04X}"
                );
                assert_eq!(
                    line_text(&parsed[0]),
                    "AB",
                    "sgr failed to strip forbidden scalar U+{cp:04X}"
                );
            }
        }
    }
}
