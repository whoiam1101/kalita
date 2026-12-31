/*!
 * Multiline grapheme-cluster prompt composer: `unicode-segmentation` +
 * `unicode-width` cursor movement, readline editing (`Ctrl+A/E/U/K/W`,
 * `Home`/`End`, `Alt+←/→`), Bracketed Paste (`<= 1 MiB` cap, `StreamSanitizer`,
 * `\r\n`/`\r` normalization, foldable `[pasted N lines]` chips), and
 * in-memory prompt history preserving unsent drafts.
 */
mod edit;

use crate::keymap::normalize_chord;
use edit::{Unit, sanitize_paste_text, text_to_units};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Hard size cap applied to Bracketed Paste payloads (1 MiB).
pub const MAX_PASTE_BYTES: usize = 1024 * 1024;
/// Pastes strictly exceeding this line count fold into an inline chip.
pub const PASTE_CHIP_LINE_THRESHOLD: usize = 12;
/// Pastes strictly exceeding this byte length fold into an inline chip.
pub const PASTE_CHIP_BYTE_THRESHOLD: usize = 1024;

/// Result of feeding one key event into [`Composer::handle_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerOutcome {
    /// Key was consumed by the composer.
    Handled,
    /// Key is not owned by the composer and should bubble to global bindings.
    Ignored,
    /// Operator submitted non-blank text (with any paste chips expanded).
    Submit(String),
}

/// Summary returned by [`Composer::paste`] for status notices and tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasteReport {
    pub folded: bool,
    pub truncated: bool,
    pub line_count: usize,
    pub bytes: usize,
}

/// Multiline grapheme-aware composer with paste chips and in-memory history.
#[derive(Clone, Debug, Default)]
pub struct Composer {
    units: Vec<Unit>,
    cursor: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    saved_draft: Option<(Vec<Unit>, usize)>,
}

impl Composer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    #[must_use]
    pub fn chip_count(&self) -> usize {
        self.units
            .iter()
            .filter(|u| matches!(u, Unit::PasteChip { .. }))
            .count()
    }

    #[must_use]
    pub fn line_count(&self) -> usize {
        self.units.iter().filter(|u| u.is_newline()).count() + 1
    }

    #[must_use]
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Seed in-memory prompt history (e.g., from `Record::User { human: true }` on replay).
    pub fn seed_history(&mut self, entries: impl IntoIterator<Item = String>) {
        self.history.clear();
        self.history_idx = None;
        self.saved_draft = None;
        for entry in entries {
            self.push_history(&entry);
        }
    }

    /// Clear the active draft while preserving prompt history.
    pub fn clear(&mut self) {
        self.units.clear();
        self.cursor = 0;
        self.history_idx = None;
        self.saved_draft = None;
    }

    /// Return the full expanded text (expanding all `[pasted N lines]` chips).
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        for unit in &self.units {
            match unit {
                Unit::Grapheme(g) => out.push_str(g),
                Unit::PasteChip { content, .. } => out.push_str(content),
            }
        }
        out
    }

    /// Return the visible buffer text with folded paste chips rendered as labels.
    #[must_use]
    pub fn display_text(&self) -> String {
        let mut out = String::new();
        for unit in &self.units {
            out.push_str(&unit.display_str());
        }
        out
    }

    /// Return the cursor's `(row, display_col)` in logical lines and display cells.
    #[must_use]
    pub fn cursor_position(&self) -> (usize, usize) {
        let mut row = 0usize;
        let mut col = 0usize;
        for unit in &self.units[..self.cursor] {
            if unit.is_newline() {
                row += 1;
                col = 0;
            } else {
                col = col.saturating_add(unit.display_width());
            }
        }
        (row, col)
    }

    /// Process a Bracketed Paste payload (`<= 1 MiB` cap, sanitized, never submits).
    pub fn paste(&mut self, raw: &str) -> PasteReport {
        let (clean, truncated) = sanitize_paste_text(raw);
        let bytes = clean.len();
        if clean.is_empty() {
            return PasteReport {
                folded: false,
                truncated,
                line_count: 0,
                bytes: 0,
            };
        }
        self.detach_history();

        let line_count = clean.split('\n').count();
        let folded = line_count > PASTE_CHIP_LINE_THRESHOLD || bytes > PASTE_CHIP_BYTE_THRESHOLD;
        if folded {
            self.units.insert(
                self.cursor,
                Unit::PasteChip {
                    content: clean,
                    line_count,
                },
            );
            self.cursor += 1;
        } else {
            self.insert_text_units(&clean);
        }

        PasteReport {
            folded,
            truncated,
            line_count,
            bytes,
        }
    }

    /// Expand the focused (or immediately preceding) paste chip in place.
    pub fn expand_focused_chip(&mut self) -> bool {
        let idx = if matches!(self.units.get(self.cursor), Some(Unit::PasteChip { .. })) {
            Some(self.cursor)
        } else if self.cursor > 0
            && matches!(
                self.units.get(self.cursor - 1),
                Some(Unit::PasteChip { .. })
            )
        {
            Some(self.cursor - 1)
        } else {
            self.units
                .iter()
                .position(|u| matches!(u, Unit::PasteChip { .. }))
        };

        let Some(chip_idx) = idx else {
            return false;
        };
        let Unit::PasteChip { content, .. } = self.units.remove(chip_idx) else {
            return false;
        };
        self.detach_history();
        let expanded = text_to_units(&content);
        let inserted = expanded.len();
        self.units.splice(chip_idx..chip_idx, expanded);
        self.cursor = chip_idx + inserted;
        true
    }

    /// Handle one keyboard event using normalized Cyrillic/QWERTY chords.
    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerOutcome {
        if key.kind == KeyEventKind::Release {
            return ComposerOutcome::Ignored;
        }
        let ev = normalize_chord(key);
        if ev
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
        {
            return ComposerOutcome::Ignored;
        }
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let alt = ev.modifiers.contains(KeyModifiers::ALT);
        let shift = ev.modifiers.contains(KeyModifiers::SHIFT);

        match (ev.code, ctrl, alt, shift) {
            (KeyCode::Enter, false, true, _)
            | (KeyCode::Enter, false, false, true)
            | (KeyCode::Char('j' | 'J'), true, false, _) => self.insert_newline(),
            (KeyCode::Enter, false, false, false) => return self.handle_plain_enter(),
            (KeyCode::Char('e' | 'E'), false, true, _) => {
                let _ = self.expand_focused_chip();
            }
            (KeyCode::Char('a' | 'A'), true, false, _) | (KeyCode::Home, false, false, _) => {
                self.cursor = self.line_start(self.cursor);
            }
            (KeyCode::Char('e' | 'E'), true, false, _) | (KeyCode::End, false, false, _) => {
                self.cursor = self.line_end(self.cursor);
            }
            (KeyCode::Char('u' | 'U'), true, false, _) => self.kill_to_line_start(),
            (KeyCode::Char('k' | 'K'), true, false, _) => self.kill_to_line_end(),
            (KeyCode::Char('w' | 'W'), true, false, _) => self.kill_prev_word(),
            (KeyCode::Left | KeyCode::Char('b' | 'B'), false, true, _) => self.move_word_left(),
            (KeyCode::Right | KeyCode::Char('f' | 'F'), false, true, _) => self.move_word_right(),
            (KeyCode::Left, false, false, _) => self.cursor = self.cursor.saturating_sub(1),
            (KeyCode::Right, false, false, _) => {
                if self.cursor < self.units.len() {
                    self.cursor += 1;
                }
            }
            (KeyCode::Up, false, false, _) => self.move_up_or_history(),
            (KeyCode::Down, false, false, _) => self.move_down_or_history(),
            (KeyCode::Backspace, false, false, _) => self.backspace(),
            (KeyCode::Delete, false, false, _) => self.delete_forward(),
            (KeyCode::Char(ch), false, false, _) => self.insert_char(ch),
            _ => return ComposerOutcome::Ignored,
        }
        ComposerOutcome::Handled
    }

    fn handle_plain_enter(&mut self) -> ComposerOutcome {
        if matches!(self.units.get(self.cursor), Some(Unit::PasteChip { .. })) {
            let _ = self.expand_focused_chip();
            return ComposerOutcome::Handled;
        }
        let text = self.text();
        if text.trim().is_empty() {
            return ComposerOutcome::Handled;
        }
        self.push_history(&text);
        self.clear();
        ComposerOutcome::Submit(text)
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_edge;
