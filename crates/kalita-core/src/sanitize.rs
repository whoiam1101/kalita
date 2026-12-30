/*!
 * Pure stateful ECMA-48 and Unicode BiDi/invisible-character terminal sanitizer,
 * plus WYSIWYG visible escaping for operator approval prompts and diffs.
 */

/// Maximum number of bytes tracked in an in-progress escape or control sequence.
///
/// The automaton stores only O(1) state and never buffers payload bytes, so memory
/// is strictly bounded below this limit. Once an unterminated sequence consumes
/// `MAX_PENDING_BYTES` bytes without seeing its terminator, the automaton aborts
/// cleanly back to the ground state and reprocesses the overflow character there.
/// That prevents permanent output blackholing while guaranteeing that no raw `ESC`,
/// disallowed `C0`, `DEL`, `C1`, `BiDi`, or invisible `Cf`/Tag character can leak
/// into output, and any trailing 7-bit (`ESC \`) or 8-bit (`U+009C`) terminator is
/// still stripped.
pub const MAX_PENDING_BYTES: usize = 256;

/// Warning badge paired with [`escape_visible`] when `hidden_chars` is `true`.
pub const HIDDEN_CHARS_WARNING: &str = "[! hidden chars]";

const HEX: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

/// Output normalization mode for [`StreamSanitizer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SanitizeMode {
    /// Collapses `\r\n`, `\n`, `\r`, and `\t` to ASCII spaces and strips all
    /// forbidden control sequences and invisible/BiDi characters.
    SingleLine,
    /// Preserves `\n`, normalizes `\r\n` to `\n` while stripping bare `\r`,
    /// expands `\t` to four ASCII spaces, and strips all forbidden sequences
    /// and invisible/BiDi characters.
    MultiLine,
}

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

/// Deterministic stateful ECMA-48 and `BiDi` sanitizer for streamed UTF-8 chunks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamSanitizer {
    mode: SanitizeMode,
    state: Option<ActiveState>,
    pending_bytes: usize,
    pending_cr: bool,
}

impl StreamSanitizer {
    /// Creates a new sanitizer in the ground state for the given [`SanitizeMode`].
    #[must_use]
    pub const fn new(mode: SanitizeMode) -> Self {
        Self {
            mode,
            state: None,
            pending_bytes: 0,
            pending_cr: false,
        }
    }

    /// Resets the automaton back to the ground state (for example on `Live::Reset`).
    pub const fn reset(&mut self) {
        self.state = None;
        self.pending_bytes = 0;
        self.pending_cr = false;
    }

    /// Sanitizes `chunk` and returns the newly emitted safe text.
    #[must_use]
    pub fn push(&mut self, chunk: &str) -> String {
        let mut out = String::with_capacity(chunk.len());
        self.push_str(chunk, &mut out);
        out
    }

    /// Sanitizes `chunk`, appending safe text to `out`.
    pub fn push_str(&mut self, chunk: &str, out: &mut String) {
        for ch in chunk.chars() {
            self.step(ch, out);
        }
    }

    const fn enter(&mut self, state: ActiveState, bytes: usize) {
        self.state = Some(state);
        self.pending_bytes = bytes;
    }

    const fn clear_sequence(&mut self) {
        self.state = None;
        self.pending_bytes = 0;
    }

    fn advance_pending(&mut self, ch: char, next_state: ActiveState, out: &mut String) {
        let next = self.pending_bytes.saturating_add(ch.len_utf8());
        if next > MAX_PENDING_BYTES {
            self.clear_sequence();
            self.step_ground(ch, out);
        } else {
            self.state = Some(next_state);
            self.pending_bytes = next;
        }
    }

    fn handle_control_transition(&mut self, ch: char) -> bool {
        match ch {
            '\x1b' => {
                self.pending_cr = false;
                self.enter(ActiveState::Escape, 1);
                true
            }
            '\u{009b}' => {
                self.pending_cr = false;
                self.enter(ActiveState::CsiParam, ch.len_utf8());
                true
            }
            '\u{009d}' => {
                self.pending_cr = false;
                self.enter(ActiveState::Osc, ch.len_utf8());
                true
            }
            '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => {
                self.pending_cr = false;
                self.enter(ActiveState::StringControl, ch.len_utf8());
                true
            }
            '\x18' | '\x1a' | '\u{0080}'..='\u{009f}' => {
                self.pending_cr = false;
                self.clear_sequence();
                true
            }
            _ => false,
        }
    }

    fn step(&mut self, ch: char, out: &mut String) {
        if self.handle_control_transition(ch) {
            return;
        }
        let Some(active) = self.state else {
            self.step_ground(ch, out);
            return;
        };
        match active {
            ActiveState::Escape => self.step_escape(ch, out),
            ActiveState::EscIntermediate => self.step_esc_intermediate(ch, out),
            ActiveState::CsiParam => self.step_csi_param(ch, out),
            ActiveState::CsiIntermediate => self.step_csi_intermediate(ch, out),
            ActiveState::CsiIgnore => self.step_csi_ignore(ch, out),
            ActiveState::Osc => self.step_osc(ch, out),
            ActiveState::StringControl => self.step_string_control(ch, out),
        }
    }

    fn step_ground(&mut self, ch: char, out: &mut String) {
        let was_cr = self.pending_cr;
        self.pending_cr = false;
        match ch {
            '\r' => {
                if matches!(self.mode, SanitizeMode::SingleLine) {
                    out.push(' ');
                    self.pending_cr = true;
                }
            }
            '\n' => match self.mode {
                SanitizeMode::SingleLine => {
                    if !was_cr {
                        out.push(' ');
                    }
                }
                SanitizeMode::MultiLine => out.push('\n'),
            },
            '\t' => match self.mode {
                SanitizeMode::SingleLine => out.push(' '),
                SanitizeMode::MultiLine => out.push_str("    "),
            },
            '\u{0000}'..='\u{001f}' | '\x7f' => {}
            _ if is_forbidden_unicode(ch) => {}
            _ => out.push(ch),
        }
    }

    fn step_escape(&mut self, ch: char, out: &mut String) {
        match ch {
            '[' => self.advance_pending(ch, ActiveState::CsiParam, out),
            ']' => self.advance_pending(ch, ActiveState::Osc, out),
            'P' | 'X' | '^' | '_' => self.advance_pending(ch, ActiveState::StringControl, out),
            '\x20'..='\x2f' => self.advance_pending(ch, ActiveState::EscIntermediate, out),
            '\x30'..='\x7e' => self.clear_sequence(),
            '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::Escape, out);
            }
            _ => {
                self.clear_sequence();
                self.step_ground(ch, out);
            }
        }
    }

    fn step_esc_intermediate(&mut self, ch: char, out: &mut String) {
        match ch {
            '\x20'..='\x2f' | '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::EscIntermediate, out);
            }
            '\x30'..='\x7e' => self.clear_sequence(),
            _ => {
                self.clear_sequence();
                self.step_ground(ch, out);
            }
        }
    }

    fn step_csi_param(&mut self, ch: char, out: &mut String) {
        match ch {
            '\x30'..='\x3f' | '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::CsiParam, out);
            }
            '\x20'..='\x2f' => self.advance_pending(ch, ActiveState::CsiIntermediate, out),
            '\x40'..='\x7e' => self.clear_sequence(),
            _ => {
                self.clear_sequence();
                self.step_ground(ch, out);
            }
        }
    }

    fn step_csi_intermediate(&mut self, ch: char, out: &mut String) {
        match ch {
            '\x20'..='\x2f' | '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::CsiIntermediate, out);
            }
            '\x30'..='\x3f' => self.advance_pending(ch, ActiveState::CsiIgnore, out),
            '\x40'..='\x7e' => self.clear_sequence(),
            _ => {
                self.clear_sequence();
                self.step_ground(ch, out);
            }
        }
    }

    fn step_csi_ignore(&mut self, ch: char, out: &mut String) {
        match ch {
            '\x20'..='\x3f' | '\u{0000}'..='\u{001f}' | '\x7f' => {
                self.advance_pending(ch, ActiveState::CsiIgnore, out);
            }
            '\x40'..='\x7e' => self.clear_sequence(),
            _ => {
                self.clear_sequence();
                self.step_ground(ch, out);
            }
        }
    }

    fn step_osc(&mut self, ch: char, out: &mut String) {
        if ch == '\x07' {
            self.clear_sequence();
        } else {
            self.advance_pending(ch, ActiveState::Osc, out);
        }
    }

    fn step_string_control(&mut self, ch: char, out: &mut String) {
        self.advance_pending(ch, ActiveState::StringControl, out);
    }
}

/// Sanitizes `input` in [`SanitizeMode::SingleLine`] in one shot.
#[must_use]
pub fn sanitize_single_line(input: &str) -> String {
    let mut sanitizer = StreamSanitizer::new(SanitizeMode::SingleLine);
    sanitizer.push(input)
}

/// Sanitizes `input` in [`SanitizeMode::MultiLine`] in one shot.
#[must_use]
pub fn sanitize_multi_line(input: &str) -> String {
    let mut sanitizer = StreamSanitizer::new(SanitizeMode::MultiLine);
    sanitizer.push(input)
}

/// Result of WYSIWYG visible escaping for operator approval prompts and diffs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleEscape {
    pub text: String,
    pub hidden_chars: bool,
}

/// Renders hidden control, `BiDi`, and invisible `Cf`/Tag characters as explicit
/// visible escape tokens while preserving normal printable text and `\n`.
///
/// Only `\n` stays raw so multi-line prompts remain readable; `\t`, `\r`, all
/// other `C0` controls, `DEL`, `C1`, `BiDi`, and invisible `Cf`/Tag characters
/// are visibly escaped and set `hidden_chars = true`.
#[must_use]
pub fn escape_visible(input: &str) -> VisibleEscape {
    let mut text = String::with_capacity(input.len());
    let mut hidden_chars = false;
    for ch in input.chars() {
        match ch {
            '\n' => text.push(ch),
            '\t' => {
                hidden_chars = true;
                text.push_str("\\t");
            }
            '\r' => {
                hidden_chars = true;
                text.push_str("\\r");
            }
            '\u{0000}'..='\u{001f}' | '\x7f' => {
                hidden_chars = true;
                push_hex_escape(&mut text, ch as u8);
            }
            ch if ('\u{0080}'..='\u{009f}').contains(&ch) || is_forbidden_unicode(ch) => {
                hidden_chars = true;
                push_unicode_escape(&mut text, u32::from(ch));
            }
            _ => text.push(ch),
        }
    }
    VisibleEscape { text, hidden_chars }
}

const fn is_forbidden_unicode(ch: char) -> bool {
    matches!(
        ch,
        // Soft Hyphen (invisible unless hyphenated).
        '\u{00ad}'
            // Arabic Letter Mark (BiDi).
            | '\u{061c}'
            // Zero-width Cf controls (ZWSP, ZWNJ, ZWJ) and BiDi marks (LRM, RLM).
            | '\u{200b}'..='\u{200f}'
            // Unicode Line and Paragraph Separators (line-forging).
            | '\u{2028}'..='\u{2029}'
            // BiDi embeddings, overrides, and PDF.
            | '\u{202a}'..='\u{202e}'
            // Word Joiner and invisible math format controls.
            | '\u{2060}'..='\u{2064}'
            // BiDi isolates (LRI, RLI, FSI, PDI).
            | '\u{2066}'..='\u{2069}'
            // Deprecated Unicode format controls.
            | '\u{206a}'..='\u{206f}'
            // Byte Order Mark / ZWNBSP.
            | '\u{feff}'
            // Unicode Tag block (invisible Cf).
            | '\u{e0000}'..='\u{e007f}'
    )
}

fn push_hex_escape(out: &mut String, byte: u8) {
    out.push_str("\\x");
    out.push(HEX[usize::from(byte >> 4)]);
    out.push(HEX[usize::from(byte & 0x0f)]);
}

/// Formats a Unicode scalar in `0x0080..=0xF_FFFF` (all `C1`, `BiDi`, and invisible
/// `Cf`/Tag scalars are `<= U+E007F`) as `\u{xxxx}` or `\u{xxxxx}`.
fn push_unicode_escape(out: &mut String, code: u32) {
    out.push_str("\\u{");
    let high = (code >> 16) as usize;
    if high != 0 {
        out.push(HEX[high & 0x0f]);
    }
    for shift in [12u32, 8, 4, 0] {
        out.push(HEX[((code >> shift) & 0x0f) as usize]);
    }
    out.push('}');
}

#[cfg(test)]
mod tests;
