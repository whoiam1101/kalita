/*!
 * Unit tests for `kalita_tui::composer`: grapheme-cluster editing (Cyrillic,
 * CJK, combining marks, multi-scalar emoji), readline shortcuts (including
 * Cyrillic chords), newlines, Bracketed Paste cap/sanitization/folding/expansion/
 * single-Backspace deletion, and in-memory prompt history preserving drafts.
 */
use super::*;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

fn type_str(composer: &mut Composer, text: &str) {
    for ch in text.chars() {
        assert_eq!(
            composer.handle_key(key(KeyCode::Char(ch))),
            ComposerOutcome::Handled
        );
    }
}

#[test]
fn edits_cyrillic_cjk_combining_and_multi_scalar_emoji_by_grapheme_cluster() {
    let mut c = Composer::new();
    type_str(&mut c, "Привет ");
    // Multi-scalar graphemes that survive StreamSanitizer: combining mark, skin-tone emoji, CJK.
    let report = c.paste("e\u{0301}👍🏽中");
    assert!(!report.folded);
    assert_eq!(c.text(), "Привет e\u{0301}👍🏽中");
    assert_eq!(c.cursor_position(), (0, 7 + 1 + 2 + 2));

    // One Backspace deletes the full-width CJK char, next deletes the whole skin-tone emoji,
    // next deletes the combining-accent cluster as one grapheme.
    c.handle_key(key(KeyCode::Backspace));
    assert_eq!(c.text(), "Привет e\u{0301}👍🏽");
    c.handle_key(key(KeyCode::Backspace));
    assert_eq!(c.text(), "Привет e\u{0301}");
    c.handle_key(key(KeyCode::Backspace));
    assert_eq!(c.text(), "Привет ");
}

#[test]
fn readline_shortcuts_and_cyrillic_chords_work_without_breaking_text() {
    let mut c = Composer::new();
    type_str(&mut c, "alpha beta gamma");

    // Ctrl+W (Cyrillic Ctrl+Ц) deletes "gamma".
    c.handle_key(ctrl('ц'));
    assert_eq!(c.text(), "alpha beta ");

    // Ctrl+A (Cyrillic Ctrl+Ф) jumps to start, Alt+Right advances past "alpha".
    c.handle_key(ctrl('ф'));
    assert_eq!(c.cursor_position(), (0, 0));
    c.handle_key(alt(KeyCode::Right));
    assert_eq!(c.cursor_position(), (0, 5));

    // Ctrl+K kills " beta ".
    c.handle_key(ctrl('k'));
    assert_eq!(c.text(), "alpha");

    // Ctrl+E jumps to end, type more, Ctrl+U kills whole line.
    c.handle_key(ctrl('e'));
    type_str(&mut c, " tail");
    c.handle_key(ctrl('u'));
    assert_eq!(c.text(), "");
}

#[test]
fn newlines_multiline_navigation_and_submit() {
    let mut c = Composer::new();
    type_str(&mut c, "line1");
    c.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    type_str(&mut c, "line2");
    c.handle_key(ctrl('j'));
    type_str(&mut c, "line3");

    assert_eq!(c.line_count(), 3);
    assert_eq!(c.cursor_position(), (2, 5));
    c.handle_key(key(KeyCode::Up));
    assert_eq!(c.cursor_position(), (1, 5));
    c.handle_key(key(KeyCode::Down));
    assert_eq!(c.cursor_position(), (2, 5));

    assert_eq!(
        c.handle_key(key(KeyCode::Enter)),
        ComposerOutcome::Submit("line1\nline2\nline3".to_owned())
    );
    assert_eq!(c.text(), "");
}

#[test]
fn bracketed_paste_sanitizes_normalizes_folds_expands_and_deletes_chip() {
    let mut c = Composer::new();
    // Small paste: normalizes CRLF/CR, strips ESC/OSC/BiDi/ZWJ, never submits.
    let small = c.paste("a\r\nb\r\x1b]52;c;evil\x07\u{202e}\u{200d}c");
    assert!(!small.folded);
    assert!(!small.truncated);
    assert_eq!(c.text(), "a\nb\nc");
    assert!(!c.text().contains('\u{200d}'));
    c.clear();

    // Large paste (> 12 lines) folds into a single chip.
    let big = (1..=15)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let report = c.paste(&big);
    assert!(report.folded);
    assert_eq!(report.line_count, 15);
    assert_eq!(c.chip_count(), 1);
    assert_eq!(c.display_text(), "[pasted 15 lines]");
    assert_eq!(c.text(), big);

    // Single Backspace deletes the entire folded chip.
    c.handle_key(key(KeyCode::Backspace));
    assert_eq!(c.chip_count(), 0);
    assert_eq!(c.text(), "");

    // Re-paste, focus chip with Left, and expand via Enter.
    let _ = c.paste(&big);
    c.handle_key(key(KeyCode::Left));
    assert_eq!(c.handle_key(key(KeyCode::Enter)), ComposerOutcome::Handled);
    assert_eq!(c.chip_count(), 0);
    assert_eq!(c.display_text(), big);
}

#[test]
fn bracketed_paste_enforces_one_megabyte_cap() {
    let mut c = Composer::new();
    let huge = "x".repeat(MAX_PASTE_BYTES + 4096);
    let report = c.paste(&huge);
    assert!(report.truncated);
    assert!(report.folded);
    assert_eq!(report.bytes, MAX_PASTE_BYTES);
    assert_eq!(c.text().len(), MAX_PASTE_BYTES);
}

#[test]
fn prompt_history_navigates_on_first_and_last_line_preserving_draft() {
    let mut c = Composer::new();
    c.seed_history(["first prompt".to_owned(), "second prompt".to_owned()]);

    type_str(&mut c, "unsent draft");
    c.handle_key(key(KeyCode::Up));
    assert_eq!(c.text(), "second prompt");
    c.handle_key(key(KeyCode::Up));
    assert_eq!(c.text(), "first prompt");
    c.handle_key(key(KeyCode::Down));
    assert_eq!(c.text(), "second prompt");
    c.handle_key(key(KeyCode::Down));
    assert_eq!(c.text(), "unsent draft");
}
