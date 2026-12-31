/*!
 * Grapheme/chip unit storage, cursor movement, readline kill helpers,
 * history navigation, and paste normalization for `kalita_tui::composer`.
 */
use super::{Composer, MAX_PASTE_BYTES};
use kalita_core::sanitize::{SanitizeMode, StreamSanitizer};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) const MAX_HISTORY_ENTRIES: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Unit {
    Grapheme(String),
    PasteChip { content: String, line_count: usize },
}

impl Unit {
    pub(super) fn is_newline(&self) -> bool {
        matches!(self, Self::Grapheme(g) if g == "\n")
    }

    pub(super) fn is_whitespace(&self) -> bool {
        match self {
            Self::Grapheme(g) => g.chars().all(char::is_whitespace),
            Self::PasteChip { .. } => false,
        }
    }

    pub(super) fn display_str(&self) -> String {
        match self {
            Self::Grapheme(g) => g.clone(),
            Self::PasteChip { line_count, .. } => format_chip_label(*line_count),
        }
    }

    pub(super) fn display_width(&self) -> usize {
        match self {
            Self::Grapheme(g) if g == "\n" => 0,
            Self::Grapheme(g) => g.width(),
            Self::PasteChip { line_count, .. } => format_chip_label(*line_count).width(),
        }
    }
}

fn format_chip_label(line_count: usize) -> String {
    if line_count == 1 {
        "[pasted 1 line]".to_owned()
    } else {
        format!("[pasted {line_count} lines]")
    }
}

impl Composer {
    pub(super) fn insert_newline(&mut self) {
        self.detach_history();
        self.units
            .insert(self.cursor, Unit::Grapheme("\n".to_owned()));
        self.cursor += 1;
    }

    pub(super) fn insert_char(&mut self, ch: char) {
        let mut sanitizer = StreamSanitizer::new(SanitizeMode::SingleLine);
        let mut raw = [0u8; 4];
        let clean = sanitizer.push(ch.encode_utf8(&mut raw));
        if clean.is_empty() {
            return;
        }
        self.detach_history();
        // Merge combining marks into the preceding grapheme cluster when applicable.
        if self.cursor > 0
            && let Some(Unit::Grapheme(prev)) = self.units.get(self.cursor - 1)
            && prev != "\n"
        {
            let mut combined = prev.clone();
            combined.push_str(&clean);
            if combined.graphemes(true).count() == 1 {
                if let Some(Unit::Grapheme(slot)) = self.units.get_mut(self.cursor - 1) {
                    *slot = combined;
                }
                return;
            }
        }
        self.insert_text_units(&clean);
    }

    pub(super) fn insert_text_units(&mut self, text: &str) {
        let new_units = text_to_units(text);
        let count = new_units.len();
        self.units.splice(self.cursor..self.cursor, new_units);
        self.cursor += count;
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.detach_history();
        self.cursor -= 1;
        self.units.remove(self.cursor);
    }

    pub(super) fn delete_forward(&mut self) {
        if self.cursor >= self.units.len() {
            return;
        }
        self.detach_history();
        self.units.remove(self.cursor);
    }

    pub(super) fn kill_to_line_start(&mut self) {
        let start = self.line_start(self.cursor);
        if start < self.cursor {
            self.detach_history();
            self.units.drain(start..self.cursor);
            self.cursor = start;
        }
    }

    pub(super) fn kill_to_line_end(&mut self) {
        let end = self.line_end(self.cursor);
        if self.cursor < end {
            self.detach_history();
            self.units.drain(self.cursor..end);
        }
    }

    pub(super) fn kill_prev_word(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.detach_history();
        let target = self.prev_word_boundary(self.cursor);
        self.units.drain(target..self.cursor);
        self.cursor = target;
    }

    pub(super) fn move_word_left(&mut self) {
        self.cursor = self.prev_word_boundary(self.cursor);
    }

    pub(super) fn move_word_right(&mut self) {
        let len = self.units.len();
        let mut idx = self.cursor;
        while idx < len && self.units[idx].is_whitespace() {
            idx += 1;
        }
        while idx < len && !self.units[idx].is_whitespace() {
            idx += 1;
        }
        self.cursor = idx;
    }

    fn prev_word_boundary(&self, from: usize) -> usize {
        if from == 0 {
            return 0;
        }
        let mut idx = from;
        if self.units[idx - 1].is_newline() {
            return idx - 1;
        }
        while idx > 0 && self.units[idx - 1].is_whitespace() && !self.units[idx - 1].is_newline() {
            idx -= 1;
        }
        while idx > 0 && !self.units[idx - 1].is_whitespace() {
            idx -= 1;
        }
        idx
    }

    pub(super) fn line_start(&self, pos: usize) -> usize {
        let mut idx = pos;
        while idx > 0 && !self.units[idx - 1].is_newline() {
            idx -= 1;
        }
        idx
    }

    pub(super) fn line_end(&self, pos: usize) -> usize {
        let mut idx = pos;
        while idx < self.units.len() && !self.units[idx].is_newline() {
            idx += 1;
        }
        idx
    }

    pub(super) fn move_up_or_history(&mut self) {
        let start = self.line_start(self.cursor);
        if start == 0 {
            self.history_prev();
            return;
        }
        let target_col = self.display_col_since(start, self.cursor);
        let prev_end = start - 1;
        let prev_start = self.line_start(prev_end);
        self.cursor = self.pos_for_col(prev_start, prev_end, target_col);
    }

    pub(super) fn move_down_or_history(&mut self) {
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        if end == self.units.len() {
            self.history_next();
            return;
        }
        let target_col = self.display_col_since(start, self.cursor);
        let next_start = end + 1;
        let next_end = self.line_end(next_start);
        self.cursor = self.pos_for_col(next_start, next_end, target_col);
    }

    fn display_col_since(&self, start: usize, end: usize) -> usize {
        self.units[start..end].iter().map(Unit::display_width).sum()
    }

    fn pos_for_col(&self, start: usize, end: usize, target_col: usize) -> usize {
        let mut col = 0usize;
        let mut idx = start;
        while idx < end {
            let w = self.units[idx].display_width();
            if col.saturating_add(w) > target_col {
                break;
            }
            col = col.saturating_add(w);
            idx += 1;
        }
        idx
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_idx = match self.history_idx {
            None => {
                self.saved_draft = Some((self.units.clone(), self.cursor));
                self.history.len() - 1
            }
            Some(0) => return,
            Some(idx) => idx - 1,
        };
        self.history_idx = Some(next_idx);
        let entry = self.history[next_idx].clone();
        self.units = text_to_units(&entry);
        self.cursor = self.units.len();
    }

    fn history_next(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 < self.history.len() {
            let next_idx = idx + 1;
            self.history_idx = Some(next_idx);
            let entry = self.history[next_idx].clone();
            self.units = text_to_units(&entry);
            self.cursor = self.units.len();
        } else {
            self.history_idx = None;
            if let Some((draft, cur)) = self.saved_draft.take() {
                self.units = draft;
                self.cursor = cur.min(self.units.len());
            } else {
                self.units.clear();
                self.cursor = 0;
            }
        }
    }

    pub(super) fn detach_history(&mut self) {
        self.history_idx = None;
        self.saved_draft = None;
    }

    pub(super) fn push_history(&mut self, entry: &str) {
        let (clean, _) = sanitize_paste_text(entry);
        if clean.trim().is_empty() {
            return;
        }
        if self.history.last().is_some_and(|last| last == &clean) {
            return;
        }
        if self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.remove(0);
        }
        self.history.push(clean);
    }
}

/// Normalize line endings, cap to `MAX_PASTE_BYTES` before and after
/// `StreamSanitizer` (so `\t` -> 4-space expansion cannot exceed the cap),
/// and strip all forbidden ECMA-48 / `C0` / `DEL` / `C1` / `BiDi` / Tag chars.
pub(super) fn sanitize_paste_text(raw: &str) -> (String, bool) {
    let (capped, trunc_pre) = truncate_utf8_bytes(raw, MAX_PASTE_BYTES);
    let normalized = normalize_line_endings(capped);
    let mut sanitizer = StreamSanitizer::new(SanitizeMode::MultiLine);
    let clean = sanitizer.push(&normalized);
    let (final_clean, trunc_post) = truncate_utf8_bytes(&clean, MAX_PASTE_BYTES);
    (final_clean.to_owned(), trunc_pre || trunc_post)
}

pub(super) fn text_to_units(text: &str) -> Vec<Unit> {
    let mut units = Vec::new();
    for segment in text.split_inclusive('\n') {
        if let Some(body) = segment.strip_suffix('\n') {
            for g in body.graphemes(true) {
                units.push(Unit::Grapheme(g.to_owned()));
            }
            units.push(Unit::Grapheme("\n".to_owned()));
        } else {
            for g in segment.graphemes(true) {
                units.push(Unit::Grapheme(g.to_owned()));
            }
        }
    }
    units
}

pub(super) fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> (&str, bool) {
    if raw.len() <= max_bytes {
        return (raw, false);
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    (&raw[..end], true)
}

pub(super) fn normalize_line_endings(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}
