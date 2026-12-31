/*!
 * Block, inline, wrapping, nesting, diff-detection, and stateful sanitization
 * tests for `kalita_tui::markdown`.
 */
use super::*;

fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

#[test]
fn strips_csi_osc_c1_in_prose_multiline_fences_and_html_entities() {
    let md = "\x1b[31mred\x1b[0m and \x1b]52;c;evil\x07ok \u{009b}31mc1\n\n\
              ```\n\x1b]52;c;\npayload\x07visible\n```\n\n\
              Entity: &#x1b;[31mclean&#x1b;[0m and &#x202e;safe\n";
    let lines = render_markdown(md, 80, 80, Theme::default());
    let joined: String = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");

    assert!(!joined.contains('\x1b'));
    assert!(!joined.contains('\u{202e}'));
    assert!(!joined.contains("[31m"));
    assert!(!joined.contains("[0m"));
    assert!(!joined.contains("52;c;evil"));
    assert!(!joined.contains("payload"));
    assert!(joined.contains("red and ok c1"));
    assert!(joined.contains("visible"));
    assert!(joined.contains("Entity: clean and safe"));
}

#[test]
fn wraps_code_and_diff_lines_and_headers_to_full_width() {
    let theme = Theme::new(false, false);
    let md = "```super_long_language_header_name\n+abcdefghijklmnopqrstuvwxyz0123456789\n```\n";
    // Narrow full_width = 16 wraps both header and code line cleanly while keeping gutter & style.
    let narrow = render_markdown(md, 12, 16, theme);
    assert!(narrow.len() >= 4);
    for line in &narrow {
        let text = line_text(line);
        assert!(
            text.width() <= 16,
            "narrow code line exceeded full_width=16: {text:?}"
        );
    }

    let diff_md = "```diff\n@@ -1,1 +1,1 @@\n-old_identifier_exceeding_width\n+new_identifier_exceeding_width\n```\n";
    let wrapped_diff = render_markdown(diff_md, 14, 18, theme);
    let add_lines: Vec<&Line<'_>> = wrapped_diff
        .iter()
        .filter(|l| l.spans.iter().any(|s| s.style == theme.diff_add()))
        .collect();
    assert!(
        add_lines.len() >= 2,
        "expected wrapped +diff continuation lines"
    );
    for line in add_lines {
        assert_eq!(line.spans[0].content.as_ref(), "│ ");
        assert_eq!(line.spans[1].style, theme.diff_add());
        assert!(line_text(line).width() <= 18);
    }
}

#[test]
fn caps_deeply_nested_blockquotes_and_lists_on_narrow_width() {
    let md = "> > > > > > > > > > Deep quote text that must wrap cleanly\n\n\
              - lvl1\n  - lvl2\n    - lvl3\n      - lvl4\n        - lvl5\n          - lvl6\n            - lvl7\n              - lvl8 deep list item wrapping here\n";
    let lines = render_markdown(md, 16, 16, Theme::default());
    assert_ne!(lines.len(), 0);
    for line in &lines {
        let text = line_text(line);
        assert!(
            text.width() <= 16,
            "nested line exceeded prose_width=16: {text:?}"
        );
    }
    let joined: String = lines.iter().map(line_text).collect();
    assert!(joined.contains("Deep"));
    assert!(joined.contains("lvl8"));
}

#[test]
fn renders_headings_quotes_lists_tasklists_inline_styles_rules_and_links() {
    let theme = Theme::new(false, false);
    let md = "# Heading\n\n\
              > Quoted text\n\n\
              1. First ordered item that wraps onto a continuation line\n\
              2. Second item\n\n\
              - [X] Done task\n\
              - [ ] Open task\n\n\
              *em* **strong** ~~strike~~ `code`  \nHard break line\n\n\
              ---\n\n\
              [https://self.example](https://self.example)\n";
    let lines = render_markdown(md, 32, 80, theme);
    let texts: Vec<String> = lines.iter().map(line_text).collect();

    assert_eq!(texts[0], "Heading");
    assert_eq!(lines[0].spans[0].style, theme.heading());
    assert!(texts.iter().any(|t| t == "│ Quoted text"));
    // Hanging continuation indent under "1. " (3 spaces).
    let first_idx = texts
        .iter()
        .position(|t| t.starts_with("1. First"))
        .expect("ordered list item");
    assert!(texts[first_idx + 1].starts_with("   "));
    let done_task = lines
        .iter()
        .find(|l| line_text(l).contains("Done task"))
        .expect("done task line");
    assert!(
        done_task
            .spans
            .iter()
            .any(|s| s.content.contains("[x]") && s.style == theme.secondary()),
        "expected uppercase [X] normalized to secondary-styled [x] marker, got {:?}",
        done_task.spans
    );
    assert!(
        done_task
            .spans
            .iter()
            .any(|s| s.content == "Done task" && s.style == theme.primary())
    );
    let open_task = lines
        .iter()
        .find(|l| line_text(l).contains("Open task"))
        .expect("open task line");
    assert!(
        open_task
            .spans
            .iter()
            .any(|s| s.content.contains("[ ]") && s.style == theme.secondary()),
        "expected secondary-styled [ ] marker, got {:?}",
        open_task.spans
    );
    assert!(
        open_task
            .spans
            .iter()
            .any(|s| s.content == "Open task" && s.style == theme.primary())
    );
    assert!(texts.iter().any(|t| t == "Hard break line"));
    assert!(texts.iter().any(|t| t == &"─".repeat(32)));
    // Self-titled link does not repeat " (url)".
    assert!(texts.iter().any(|t| t == "https://self.example"));
    assert!(!texts.iter().any(|t| t.contains("(https://self.example)")));

    let styled_line = lines
        .iter()
        .find(|l| line_text(l).contains("strong"))
        .expect("inline styled line");
    assert!(
        styled_line
            .spans
            .iter()
            .any(|s| s.content == "em" && s.style.add_modifier.contains(Modifier::ITALIC))
    );
    assert!(
        styled_line
            .spans
            .iter()
            .any(|s| s.content == "strong" && s.style.add_modifier.contains(Modifier::BOLD))
    );
    assert!(
        styled_line
            .spans
            .iter()
            .any(|s| s.content == "strike" && s.style.add_modifier.contains(Modifier::CROSSED_OUT))
    );
    assert!(
        styled_line
            .spans
            .iter()
            .any(|s| s.content == "code" && s.style == theme.inline_code())
    );
}

#[test]
fn handles_unicode_wrapping_overlong_words_zero_width_and_diff_autodetect() {
    let theme = Theme::new(false, false);
    let unicode = "Привет мир 👍🏽 中文字符 Supercalifragilisticexpialidocious";
    let wrapped = render_markdown(unicode, 12, 12, theme);
    for line in &wrapped {
        assert!(
            line_text(line).width() <= 12,
            "wrapped unicode line overflowed 12 cols: {:?}",
            line_text(line)
        );
    }

    // Zero widths clamp cleanly without panicking.
    let clamped = render_markdown("abc\n\n```\nxy\n```", 0, 0, theme);
    assert_ne!(clamped.len(), 0);

    // Unlabeled fenced block with @@ hunk and +/- auto-detects as unified diff.
    let auto_diff = "```\n@@ -1 +1 @@\n-old\n+new\n```\n";
    let auto_lines = render_markdown(auto_diff, 80, 80, theme);
    assert!(
        auto_lines
            .iter()
            .any(|l| l.spans.iter().any(|s| s.style == theme.diff_add()))
    );

    // Non-diff code block with +/- lines but no @@ hunk stays normal code style.
    let non_diff = "```\n+1\n-2\n```\n";
    let non_diff_lines = render_markdown(non_diff, 80, 80, theme);
    assert!(
        non_diff_lines
            .iter()
            .all(|l| l.spans.iter().all(|s| s.style != theme.diff_add()))
    );
}
