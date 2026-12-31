/*!
 * Edge-case and security tests for `kalita_tui::composer`: hostile history
 * sanitization and capping, tab-expansion paste cap, all-stripped paste
 * preserving history drafts, `KeyEventKind::Release` and `SUPER`/`HYPER`/`META`
 * ignoring, chip/newline shortcuts, byte-threshold folding, UTF-8 cap
 * boundaries, combining marks, and history dedup/eviction.
 */
use super::*;
use ratatui::crossterm::event::KeyEventState;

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
fn seed_history_sanitizes_hostile_sequences_caps_and_skips_empty_entries() {
    let mut c = Composer::new();
    let hostile =
        "ok\r\n\x1b[31mred\x1b]52;c;evil\x07\x00\x7f\u{009b}31m\u{202e}\u{e0041}end\rnext";
    let only_stripped = "\x1b]52;c;only-osc\x07\u{202e}\u{200d}   ";
    let oversized = format!("{}Z", "a".repeat(MAX_PASTE_BYTES + 128));
    c.seed_history([hostile.to_owned(), only_stripped.to_owned(), oversized]);
    assert_eq!(c.history().len(), 2);
    assert_eq!(c.history()[1].len(), MAX_PASTE_BYTES);

    // Navigate back to the hostile entry and verify display_text() has zero raw controls/BiDi.
    c.handle_key(key(KeyCode::Up));
    c.handle_key(key(KeyCode::Up));
    let shown = c.display_text();
    assert_eq!(shown, "ok\nredend\nnext");
    assert!(!shown.contains('\x1b'));
    assert!(!shown.contains('\r'));
    assert!(!shown.contains('\x7f'));
    assert!(!shown.contains('\u{202e}'));
    assert!(!shown.contains('\u{e0041}'));
}

#[test]
fn tab_expansion_paste_stays_within_max_paste_bytes_and_handles_utf8_boundary() {
    let mut c = Composer::new();
    let tab_bomb = "\t".repeat(MAX_PASTE_BYTES);
    let report = c.paste(&tab_bomb);
    assert!(report.truncated);
    assert!(report.folded);
    assert_eq!(report.bytes, MAX_PASTE_BYTES);
    assert_eq!(c.text().len(), MAX_PASTE_BYTES);
    c.clear();

    // Multi-byte UTF-8 char straddling MAX_PASTE_BYTES truncates cleanly on char boundary.
    let prefix = "a".repeat(MAX_PASTE_BYTES - 1);
    let straddling = format!("{prefix}Жtail");
    let report2 = c.paste(&straddling);
    assert!(report2.truncated);
    assert_eq!(report2.bytes, MAX_PASTE_BYTES - 1);
    assert_eq!(c.text().len(), MAX_PASTE_BYTES - 1);
}

#[test]
fn all_stripped_paste_does_not_discard_saved_history_draft() {
    let mut c = Composer::new();
    c.seed_history(["old prompt".to_owned()]);
    type_str(&mut c, "my draft");

    c.handle_key(key(KeyCode::Up));
    assert_eq!(c.text(), "old prompt");

    let empty = c.paste("\x1b]52;c;ignored\x07\u{202e}\u{200d}");
    assert_eq!(empty.bytes, 0);
    assert!(!empty.folded);

    // Pressing Down still restores the saved draft.
    c.handle_key(key(KeyCode::Down));
    assert_eq!(c.text(), "my draft");
}

#[test]
fn ignores_key_release_and_super_hyper_meta_and_global_keys() {
    let mut c = Composer::new();
    let release = KeyEvent {
        code: KeyCode::Char('a'),
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Release,
        state: KeyEventState::NONE,
    };
    assert_eq!(c.handle_key(release), ComposerOutcome::Ignored);
    assert_eq!(c.text(), "");

    for mods in [KeyModifiers::SUPER, KeyModifiers::HYPER, KeyModifiers::META] {
        assert_eq!(
            c.handle_key(KeyEvent::new(KeyCode::Char('v'), mods)),
            ComposerOutcome::Ignored
        );
    }

    for global in [
        key(KeyCode::Esc),
        key(KeyCode::Tab),
        key(KeyCode::PageUp),
        key(KeyCode::PageDown),
        key(KeyCode::F(2)),
        ctrl('c'),
        ctrl('x'),
        ctrl('r'),
    ] {
        assert_eq!(c.handle_key(global), ComposerOutcome::Ignored);
    }
    assert_eq!(c.text(), "");
}

#[test]
fn blank_enter_chip_submit_alt_shortcuts_and_byte_threshold_folding() {
    let mut c = Composer::new();
    type_str(&mut c, "   ");
    assert_eq!(c.handle_key(key(KeyCode::Enter)), ComposerOutcome::Handled);
    c.clear();

    // Alt+Enter and Cyrillic Ctrl+О insert newlines.
    type_str(&mut c, "a");
    assert_eq!(c.handle_key(alt(KeyCode::Enter)), ComposerOutcome::Handled);
    type_str(&mut c, "b");
    assert_eq!(c.handle_key(ctrl('о')), ComposerOutcome::Handled);
    type_str(&mut c, "c");
    assert_eq!(c.text(), "a\nb\nc");
    assert!(!c.expand_focused_chip());
    c.clear();

    // Single-line > 1024 bytes folds into `[pasted 1 line]`, expands with Alt+У, or submits unexpanded.
    let long_line = "x".repeat(PASTE_CHIP_BYTE_THRESHOLD + 10);
    let report = c.paste(&long_line);
    assert!(report.folded);
    assert_eq!(report.line_count, 1);
    assert_eq!(c.display_text(), "[pasted 1 line]");
    assert_eq!(
        c.handle_key(key(KeyCode::Enter)),
        ComposerOutcome::Submit(long_line.clone())
    );

    let _ = c.paste(&long_line);
    assert_eq!(
        c.handle_key(alt(KeyCode::Char('у'))),
        ComposerOutcome::Handled
    );
    assert_eq!(c.chip_count(), 0);
    assert_eq!(c.display_text(), long_line);
}

#[test]
fn handle_key_merges_combining_marks_and_rejects_controls_and_bidi() {
    let mut c = Composer::new();
    c.handle_key(key(KeyCode::Char('e')));
    c.handle_key(key(KeyCode::Char('\u{0301}')));
    c.handle_key(key(KeyCode::Char('\x1b')));
    c.handle_key(key(KeyCode::Char('\u{202e}')));
    c.handle_key(key(KeyCode::Char('\x00')));
    assert_eq!(c.text(), "e\u{0301}");
    assert_eq!(c.cursor_position(), (0, 1));
    c.handle_key(key(KeyCode::Backspace));
    assert_eq!(c.text(), "");
}

#[test]
fn history_dedup_eviction_detach_and_multiline_interior_up_down() {
    let mut c = Composer::new();
    let entries: Vec<String> = (0..210).map(|i| format!("cmd-{i}")).collect();
    c.seed_history(entries);
    assert_eq!(c.history().len(), edit::MAX_HISTORY_ENTRIES);
    assert_eq!(c.history()[0], "cmd-10");
    assert_eq!(c.history()[edit::MAX_HISTORY_ENTRIES - 1], "cmd-209");

    // Duplicate consecutive submit is deduplicated.
    type_str(&mut c, "cmd-209");
    assert_eq!(
        c.handle_key(key(KeyCode::Enter)),
        ComposerOutcome::Submit("cmd-209".to_owned())
    );
    assert_eq!(c.history().len(), edit::MAX_HISTORY_ENTRIES);

    // Editing while browsing history detaches from saved draft.
    type_str(&mut c, "draft");
    c.handle_key(key(KeyCode::Up));
    type_str(&mut c, " edited");
    c.handle_key(key(KeyCode::Down));
    assert_eq!(c.text(), "cmd-209 edited");

    // Multiline interior Up/Down stays inside buffer without jumping into history.
    c.clear();
    let _ = c.paste("first\nsecond\nthird");
    c.handle_key(key(KeyCode::Up));
    assert_eq!(c.cursor_position(), (1, 5));
    c.handle_key(key(KeyCode::Down));
    assert_eq!(c.cursor_position(), (2, 5));
    assert_eq!(c.text(), "first\nsecond\nthird");
}
