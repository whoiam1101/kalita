/*!
 * Unit tests for `kalita_tui::markdown`: ANSI-16 semantic `Theme` (no `DarkGray`,
 * `NO_COLOR`, `subtle_tint`), prose soft-wrapping vs full-width fenced code blocks,
 * unified diff `+/-`/`@@` styling, no `OSC 8`, and sanitization of hostile text/HTML.
 */
use super::*;
use ratatui::style::Color;

fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

#[test]
fn theme_uses_reset_dim_never_darkgray_and_respects_no_color_and_tint() {
    let normal = Theme::new(false, false);
    assert_eq!(
        normal.secondary(),
        Style::new().fg(Color::Reset).add_modifier(Modifier::DIM)
    );
    for style in [
        normal.primary(),
        normal.human(),
        normal.non_human(),
        normal.success(),
        normal.warning(),
        normal.error(),
        normal.accent(),
        normal.secondary(),
        normal.heading(),
        normal.inline_code(),
        normal.code_block(),
        normal.diff_add(),
        normal.diff_remove(),
        normal.diff_hunk(),
        normal.link(),
        normal.composer_bg(),
    ] {
        assert_ne!(style.fg, Some(Color::DarkGray));
        assert_ne!(style.bg, Some(Color::DarkGray));
    }

    let mono = Theme::new(true, true);
    for style in [
        mono.primary(),
        mono.human(),
        mono.secondary(),
        mono.warning(),
        mono.error(),
        mono.diff_add(),
        mono.diff_remove(),
        mono.link(),
        mono.composer_bg(),
    ] {
        assert_eq!(style.fg, None);
        assert_eq!(style.bg, None);
    }
    assert!(mono.human().add_modifier.contains(Modifier::BOLD));
    assert!(mono.secondary().add_modifier.contains(Modifier::DIM));
    assert!(mono.link().add_modifier.contains(Modifier::UNDERLINED));

    let tinted = Theme::new(false, true);
    assert!(tinted.diff_add().bg.is_some());
    assert!(tinted.diff_remove().bg.is_some());
    assert!(tinted.composer_bg().bg.is_some());
}

#[test]
fn effective_prose_width_caps_only_on_wide_terminals_and_clamps_zero() {
    assert_eq!(effective_prose_width(80, 100), 80);
    assert_eq!(effective_prose_width(110, 100), 110);
    assert_eq!(effective_prose_width(140, 100), 100);
    assert_eq!(effective_prose_width(120, 140), 120);
    assert_eq!(effective_prose_width(140, 0), 1);
    assert_eq!(effective_prose_width(0, 100), 1);
}

#[test]
fn wraps_prose_to_prose_width_while_keeping_code_blocks_full_width() {
    let long_code =
        "let very_long_identifier_name = compute_something_without_wrapping(alpha, beta, gamma);";
    let md = format!(
        "This is a prose paragraph that should wrap cleanly at twenty columns.\n\n```rust\n{long_code}\n```\n"
    );
    let lines = render_markdown(&md, 20, 120, Theme::default());
    let texts: Vec<String> = lines.iter().map(line_text).collect();

    // Prose lines fit within 20 columns.
    let code_header_idx = texts
        .iter()
        .position(|t| t == "── rust")
        .expect("code fence header");
    for prose_line in &texts[..code_header_idx] {
        assert!(
            prose_line.width() <= 20,
            "prose line exceeded 20 cols: {prose_line:?}"
        );
    }
    // Fenced code block line stays full-width (not wrapped at 20 cols).
    assert_eq!(texts[code_header_idx + 1], format!("│ {long_code}"));
}

#[test]
fn renders_unified_diff_lines_with_semantic_styles() {
    let md = "```diff\n--- a/foo.rs\n+++ b/foo.rs\n@@ -1,2 +1,2 @@\n-old()\n+new()\n ctx()\n```\n";
    let theme = Theme::new(false, false);
    let lines = render_markdown(md, 80, 120, theme);
    let by_text = |needle: &str| {
        lines
            .iter()
            .find(|l| line_text(l).contains(needle))
            .expect("expected diff line")
    };
    assert_eq!(by_text("@@ -1,2").spans[1].style, theme.diff_hunk());
    assert_eq!(by_text("-old()").spans[1].style, theme.diff_remove());
    assert_eq!(by_text("+new()").spans[1].style, theme.diff_add());
    assert_eq!(by_text(" ctx()").spans[1].style, theme.code_block());
}

#[test]
fn links_never_emit_osc8_and_hostile_html_and_escapes_are_sanitized() {
    let md = "See [docs](https://example.com) and <script>\x1b]52;c;evil\x07\u{202e}bad</script>\n";
    let lines = render_markdown(md, 80, 80, Theme::default());
    let joined: String = lines.iter().map(line_text).collect();
    assert!(!joined.contains('\x1b'));
    assert!(!joined.contains('\u{202e}'));
    assert!(joined.contains("docs (https://example.com)"));
}
