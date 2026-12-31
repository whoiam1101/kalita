/*!
 * Stateful `CommandOutput` ECMA-48 and `SGR`-to-`ratatui::style::Style` parser:
 * enforces the 256-byte pending sequence cap across chunks, normalizes `\r` and
 * `\r\n` progress overwrites, allows only a strict basic `SGR` subset, resets
 * styles at line endings, honors `NO_COLOR`, and prevents any raw `ESC`, `C0`,
 * `DEL`, `C1`, `BiDi`, or invisible `Cf`/Tag characters from entering buffers.
 */
pub use kalita_core::sanitize::MAX_PENDING_BYTES;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveState {
    Escape,
    EscIntermediate,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    Osc,
    StringControl,
}

/// Stateful per-stream `CommandOutput` sanitizer and `SGR`-to-`Style` parser.
#[derive(Clone, Debug)]
pub struct SgrParser {
    no_color: bool,
    current_style: Style,
    state: Option<ActiveState>,
    pending_bytes: usize,
    csi_buf: String,
    csi_valid: bool,
    pending_cr: bool,
    current_spans: Vec<Span<'static>>,
}

impl SgrParser {
    /// Create a new parser in the ground state.
    #[must_use]
    pub const fn new(no_color: bool) -> Self {
        Self {
            no_color,
            current_style: Style::new(),
            state: None,
            pending_bytes: 0,
            csi_buf: String::new(),
            csi_valid: true,
            pending_cr: false,
            current_spans: Vec::new(),
        }
    }

    /// Reset parser state, active `SGR` style, and any incomplete line.
    pub fn reset(&mut self) {
        self.current_style = Style::new();
        self.clear_sequence();
        self.pending_cr = false;
        self.current_spans.clear();
    }

    /// Feed a UTF-8 chunk and return every newly completed styled `Line`.
    #[must_use]
    pub fn push(&mut self, chunk: &str) -> Vec<Line<'static>> {
        let mut completed = Vec::new();
        for ch in chunk.chars() {
            self.step(ch, &mut completed);
        }
        completed
    }

    /// Snapshot the in-progress (not yet `\n`-terminated) line, if non-empty.
    #[must_use]
    pub fn current_line(&self) -> Option<Line<'static>> {
        if self.current_spans.is_empty() {
            None
        } else {
            Some(Line::from(self.current_spans.clone()))
        }
    }

    /// Take the in-progress line spans while preserving active ECMA-48 escape
    /// state, `SGR` style, and `pending_cr` across chunk boundaries.
    #[must_use]
    pub fn take_current_line(&mut self) -> Option<Line<'static>> {
        if self.current_spans.is_empty() {
            None
        } else {
            Some(Line::from(std::mem::take(&mut self.current_spans)))
        }
    }

    /// Flush any remaining in-progress line at EOF and reset active state.
    #[must_use]
    pub fn finish(&mut self) -> Option<Line<'static>> {
        self.clear_sequence();
        self.pending_cr = false;
        self.current_style = Style::new();
        if self.current_spans.is_empty() {
            None
        } else {
            Some(Line::from(std::mem::take(&mut self.current_spans)))
        }
    }

    fn enter(&mut self, state: ActiveState, bytes: usize) {
        self.state = Some(state);
        self.pending_bytes = bytes;
        self.csi_buf.clear();
        self.csi_valid = true;
    }

    fn clear_sequence(&mut self) {
        self.state = None;
        self.pending_bytes = 0;
        self.csi_buf.clear();
        self.csi_valid = true;
    }

    fn advance_pending(
        &mut self,
        ch: char,
        next_state: ActiveState,
        completed: &mut Vec<Line<'static>>,
    ) {
        let next = self.pending_bytes.saturating_add(ch.len_utf8());
        if next > MAX_PENDING_BYTES {
            self.clear_sequence();
            self.step_ground(ch, completed);
        } else {
            self.state = Some(next_state);
            self.pending_bytes = next;
        }
    }

    fn handle_control_transition(&mut self, ch: char) -> bool {
        match ch {
            '\x1b' => {
                self.enter(ActiveState::Escape, 1);
                true
            }
            // Strip 8-bit C1 CSI completely; never interpret 0x9B as SGR.
            '\u{009b}' => {
                self.enter(ActiveState::CsiIgnore, ch.len_utf8());
                true
            }
            '\u{009d}' => {
                self.enter(ActiveState::Osc, ch.len_utf8());
                true
            }
            '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                self.enter(ActiveState::StringControl, ch.len_utf8());
                true
            }
            '\x18' | '\x1a' | '\u{0080}'..='\u{009f}' => {
                self.clear_sequence();
                true
            }
            _ => false,
        }
    }

    fn step(&mut self, ch: char, completed: &mut Vec<Line<'static>>) {
        if self.handle_control_transition(ch) {
            return;
        }
        let Some(active) = self.state else {
            self.step_ground(ch, completed);
            return;
        };
        match active {
            ActiveState::Escape => self.step_escape(ch, completed),
            ActiveState::EscIntermediate => self.step_esc_intermediate(ch, completed),
            ActiveState::CsiParam => self.step_csi_param(ch, completed),
            ActiveState::CsiIntermediate => self.step_csi_intermediate(ch, completed),
            ActiveState::CsiIgnore => self.step_csi_ignore(ch, completed),
            ActiveState::Osc => self.step_osc(ch, completed),
            ActiveState::StringControl => {
                self.advance_pending(ch, ActiveState::StringControl, completed);
            }
        }
    }

    fn step_ground(&mut self, ch: char, completed: &mut Vec<Line<'static>>) {
        match ch {
            '\r' => {
                self.pending_cr = true;
            }
            '\n' => {
                self.pending_cr = false;
                let line = Line::from(std::mem::take(&mut self.current_spans));
                completed.push(line);
                // Reset SGR state at every line boundary so styles never bleed across lines.
                self.current_style = Style::new();
            }
            '\t' => {
                self.flush_pending_cr();
                self.push_styled_str("    ");
            }
            '\u{0000}'..='\u{001f}' | '\x7f' => {}
            _ if is_forbidden_unicode(ch) => {}
            _ => {
                self.flush_pending_cr();
                self.push_styled_char(ch);
            }
        }
    }

    fn flush_pending_cr(&mut self) {
        if self.pending_cr {
            self.pending_cr = false;
            self.current_spans.clear();
        }
    }

    fn push_styled_char(&mut self, ch: char) {
        if let Some(last) = self.current_spans.last_mut()
            && last.style == self.current_style
        {
            last.content.to_mut().push(ch);
            return;
        }
        self.current_spans
            .push(Span::styled(ch.to_string(), self.current_style));
    }

    fn push_styled_str(&mut self, text: &str) {
        if let Some(last) = self.current_spans.last_mut()
            && last.style == self.current_style
        {
            last.content.to_mut().push_str(text);
            return;
        }
        self.current_spans
            .push(Span::styled(text.to_owned(), self.current_style));
    }

    fn step_escape(&mut self, ch: char, completed: &mut Vec<Line<'static>>) {
        match ch {
            '[' => self.advance_pending(ch, ActiveState::CsiParam, completed),
            ']' => self.advance_pending(ch, ActiveState::Osc, completed),
            'P' | 'X' | '^' | '_' => {
                self.advance_pending(ch, ActiveState::StringControl, completed);
            }
            '\x20'..='\x2f' => self.advance_pending(ch, ActiveState::EscIntermediate, completed),
            '\x30'..='\x7e' => self.clear_sequence(),
            '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::Escape, completed);
            }
            _ => {
                self.clear_sequence();
                self.step_ground(ch, completed);
            }
        }
    }

    fn step_esc_intermediate(&mut self, ch: char, completed: &mut Vec<Line<'static>>) {
        match ch {
            '\x20'..='\x2f' | '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::EscIntermediate, completed);
            }
            '\x30'..='\x7e' => self.clear_sequence(),
            _ => {
                self.clear_sequence();
                self.step_ground(ch, completed);
            }
        }
    }

    fn step_csi_param(&mut self, ch: char, completed: &mut Vec<Line<'static>>) {
        match ch {
            '\x30'..='\x3f' | '\u{0000}'..='\u{001f}' | '\x7f' => {
                let next = self.pending_bytes.saturating_add(ch.len_utf8());
                if next > MAX_PENDING_BYTES {
                    self.clear_sequence();
                    self.step_ground(ch, completed);
                    return;
                }
                self.pending_bytes = next;
                if ch.is_ascii_digit() || ch == ';' {
                    if self.csi_valid {
                        self.csi_buf.push(ch);
                    }
                } else {
                    // Reject `:`, `?`, `>`, `<`, `=`, and embedded C0/DEL inside SGR params.
                    self.csi_valid = false;
                }
            }
            '\x20'..='\x2f' => {
                self.csi_valid = false;
                self.advance_pending(ch, ActiveState::CsiIntermediate, completed);
            }
            '\x40'..='\x7e' => {
                if ch == 'm' && self.csi_valid {
                    self.apply_sgr_params();
                }
                self.clear_sequence();
            }
            _ => {
                self.clear_sequence();
                self.step_ground(ch, completed);
            }
        }
    }

    fn step_csi_intermediate(&mut self, ch: char, completed: &mut Vec<Line<'static>>) {
        match ch {
            '\x20'..='\x2f' | '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::CsiIntermediate, completed);
            }
            '\x30'..='\x3f' => self.advance_pending(ch, ActiveState::CsiIgnore, completed),
            '\x40'..='\x7e' => self.clear_sequence(),
            _ => {
                self.clear_sequence();
                self.step_ground(ch, completed);
            }
        }
    }

    fn step_csi_ignore(&mut self, ch: char, completed: &mut Vec<Line<'static>>) {
        match ch {
            '\x20'..='\x3f' | '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::CsiIgnore, completed);
            }
            '\x40'..='\x7e' => self.clear_sequence(),
            _ => {
                self.clear_sequence();
                self.step_ground(ch, completed);
            }
        }
    }

    fn step_osc(&mut self, ch: char, completed: &mut Vec<Line<'static>>) {
        if ch == '\x07' {
            self.clear_sequence();
        } else {
            self.advance_pending(ch, ActiveState::Osc, completed);
        }
    }

    fn apply_sgr_params(&mut self) {
        if self.csi_buf.is_empty() {
            self.current_style = Style::new();
            return;
        }
        // Validate every parameter before mutating `current_style` so compound
        // sequences containing any disallowed code (e.g. 7, 8, 38, 41) are dropped atomically.
        let mut parsed = Vec::new();
        for part in self.csi_buf.split(';') {
            let code = if part.is_empty() {
                0
            } else {
                let Ok(val) = part.parse::<u16>() else {
                    return;
                };
                val
            };
            if !is_allowed_sgr_code(code) {
                return;
            }
            parsed.push(code);
        }

        for code in parsed {
            self.apply_single_sgr(code);
        }
    }

    fn apply_single_sgr(&mut self, code: u16) {
        match code {
            0 => {
                self.current_style = Style::new();
                return;
            }
            1 => {
                self.current_style = self.current_style.add_modifier(Modifier::BOLD);
                return;
            }
            2 => {
                self.current_style = self.current_style.add_modifier(Modifier::DIM);
                return;
            }
            _ if self.no_color => return,
            _ => {}
        }
        let color = match code {
            30 => Color::Black,
            31 => Color::Red,
            32 => Color::Green,
            33 => Color::Yellow,
            34 => Color::Blue,
            35 => Color::Magenta,
            36 => Color::Cyan,
            37 => Color::Gray,
            39 => Color::Reset,
            90 => Color::DarkGray,
            91 => Color::LightRed,
            92 => Color::LightGreen,
            93 => Color::LightYellow,
            94 => Color::LightBlue,
            95 => Color::LightMagenta,
            96 => Color::LightCyan,
            97 => Color::White,
            _ => return,
        };
        self.current_style = self.current_style.fg(color);
    }
}

/// One-shot helper parsing `input` with [`SgrParser`] and flushing the final line.
#[must_use]
pub fn parse_sgr(input: &str, no_color: bool) -> Vec<Line<'static>> {
    let mut parser = SgrParser::new(no_color);
    let mut lines = parser.push(input);
    if let Some(tail) = parser.finish() {
        lines.push(tail);
    }
    lines
}

const fn is_allowed_sgr_code(code: u16) -> bool {
    matches!(code, 0 | 1 | 2 | 30..=37 | 39 | 90..=97)
}

const fn is_forbidden_unicode(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{2029}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{206a}'..='\u{206f}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests;
