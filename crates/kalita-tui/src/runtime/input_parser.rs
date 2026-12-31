/*!
 * Streaming, allocation-bounded VT/ANSI/Kitty/SGR-mouse input byte parser for
 * `TtyReader`: decodes raw TTY bytes into `ratatui::crossterm::event::Event`
 * without relying on `crossterm`'s edge-triggered `mio` reader.
 */
use super::csi::parse_csi;
use crate::composer::MAX_PASTE_BYTES;
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
};

const MAX_CSI_BYTES: usize = 64;
const MAX_PASTE_CAPTURE: usize = MAX_PASTE_BYTES + 4096;
const PASTE_END_MARKER: &[u8] = b"\x1b[201~";

/// Stateful streaming parser converting raw terminal input bytes into events.
#[derive(Debug, Default)]
pub(crate) struct InputParser {
    buf: Vec<u8>,
    paste_buf: Option<Vec<u8>>,
    paste_tail: Vec<u8>,
    discarding_csi: bool,
}

impl InputParser {
    /// True only when a trailing lone `0x1b` (`ESC`) awaits a brief disambiguation timeout.
    pub(crate) fn has_pending_esc(&self) -> bool {
        self.paste_buf.is_none() && !self.discarding_csi && self.buf == [0x1b]
    }

    /// Flush a pending lone `0x1b` as a standalone `KeyCode::Esc` event.
    pub(crate) fn flush_pending_esc(&mut self, out: &mut Vec<Event>) {
        if self.has_pending_esc() {
            self.buf.clear();
            out.push(Event::Key(key_press(KeyCode::Esc, KeyModifiers::NONE)));
        }
    }

    /// Feed newly read bytes and append all complete parsed events into `out`.
    pub(crate) fn feed(&mut self, bytes: &[u8], out: &mut Vec<Event>) {
        if bytes.is_empty() {
            return;
        }
        self.buf.extend_from_slice(bytes);
        loop {
            if self.paste_buf.is_some() {
                if !self.consume_paste(out) {
                    break;
                }
                continue;
            }
            if self.discarding_csi {
                if !self.consume_discarded_csi() {
                    break;
                }
                continue;
            }
            if !self.consume_normal(out) {
                break;
            }
        }
    }

    fn consume_discarded_csi(&mut self) -> bool {
        for (idx, &byte) in self.buf.iter().enumerate() {
            if (0x40..=0x7e).contains(&byte) {
                self.buf.drain(..=idx);
                self.discarding_csi = false;
                return !self.buf.is_empty();
            }
            if !(0x20..=0x3f).contains(&byte) {
                self.buf.drain(..idx);
                self.discarding_csi = false;
                return !self.buf.is_empty();
            }
        }
        self.buf.clear();
        false
    }

    fn consume_paste(&mut self, out: &mut Vec<Event>) -> bool {
        if self.buf.is_empty() {
            return false;
        }
        // Maintain a small rolling window across chunks so `\x1b[201~` is always detected
        // even when paste exceeds `MAX_PASTE_CAPTURE` and extra bytes are discarded.
        let mut combined = Vec::with_capacity(self.paste_tail.len() + self.buf.len());
        combined.extend_from_slice(&self.paste_tail);
        combined.extend_from_slice(&self.buf);
        self.paste_tail.clear();
        self.buf.clear();

        if let Some(pos) = find_subslice(&combined, PASTE_END_MARKER) {
            if let Some(mut acc) = self.paste_buf.take() {
                append_bounded(&mut acc, &combined[..pos], MAX_PASTE_CAPTURE);
                let text = String::from_utf8_lossy(&acc).into_owned();
                out.push(Event::Paste(text));
            }
            let after = pos + PASTE_END_MARKER.len();
            if after < combined.len() {
                self.buf.extend_from_slice(&combined[after..]);
            }
            return !self.buf.is_empty();
        }

        let keep = PASTE_END_MARKER.len() - 1;
        let commit_end = combined.len().saturating_sub(keep);
        if commit_end > 0
            && let Some(acc) = self.paste_buf.as_mut()
        {
            append_bounded(acc, &combined[..commit_end], MAX_PASTE_CAPTURE);
        }
        self.paste_tail.extend_from_slice(&combined[commit_end..]);
        false
    }

    fn consume_normal(&mut self, out: &mut Vec<Event>) -> bool {
        let Some(&first) = self.buf.first() else {
            return false;
        };
        if first == 0x1b {
            return self.consume_escape(out);
        }
        if first < 0x20 || first == 0x7f {
            self.buf.remove(0);
            if let Some(key) = decode_c0(first, KeyModifiers::NONE) {
                out.push(Event::Key(key));
            }
            return !self.buf.is_empty();
        }

        match decode_one_utf8(&self.buf) {
            Utf8Step::Char(ch, len) => {
                self.buf.drain(..len);
                out.push(Event::Key(key_press(KeyCode::Char(ch), KeyModifiers::NONE)));
                !self.buf.is_empty()
            }
            Utf8Step::Incomplete => false,
            Utf8Step::Invalid(len) => {
                self.buf.drain(..len);
                !self.buf.is_empty()
            }
        }
    }

    fn consume_escape(&mut self, out: &mut Vec<Event>) -> bool {
        if self.buf.len() < 2 {
            return false;
        }
        match self.buf[1] {
            b'[' => self.consume_csi(out),
            b'O' => self.consume_ss3(out),
            0x1b => {
                self.buf.remove(0);
                out.push(Event::Key(key_press(KeyCode::Esc, KeyModifiers::NONE)));
                !self.buf.is_empty()
            }
            b if b < 0x20 || b == 0x7f => {
                self.buf.drain(..2);
                if let Some(key) = decode_c0(b, KeyModifiers::ALT) {
                    out.push(Event::Key(key));
                }
                !self.buf.is_empty()
            }
            _ => match decode_one_utf8(&self.buf[1..]) {
                Utf8Step::Char(ch, len) => {
                    self.buf.drain(..=len);
                    out.push(Event::Key(key_press(KeyCode::Char(ch), KeyModifiers::ALT)));
                    !self.buf.is_empty()
                }
                Utf8Step::Incomplete => false,
                Utf8Step::Invalid(len) => {
                    self.buf.drain(..=len);
                    !self.buf.is_empty()
                }
            },
        }
    }

    fn consume_ss3(&mut self, out: &mut Vec<Event>) -> bool {
        if self.buf.len() < 3 {
            return false;
        }
        let code = match self.buf[2] {
            b'A' => Some(KeyCode::Up),
            b'B' => Some(KeyCode::Down),
            b'C' => Some(KeyCode::Right),
            b'D' => Some(KeyCode::Left),
            b'H' => Some(KeyCode::Home),
            b'F' => Some(KeyCode::End),
            b'P' => Some(KeyCode::F(1)),
            b'Q' => Some(KeyCode::F(2)),
            b'R' => Some(KeyCode::F(3)),
            b'S' => Some(KeyCode::F(4)),
            _ => None,
        };
        self.buf.drain(..3);
        if let Some(c) = code {
            out.push(Event::Key(key_press(c, KeyModifiers::NONE)));
        }
        !self.buf.is_empty()
    }

    fn consume_csi(&mut self, out: &mut Vec<Event>) -> bool {
        let limit = self.buf.len().min(MAX_CSI_BYTES);
        let mut final_idx = None;
        for (idx, &byte) in self.buf[..limit].iter().enumerate().skip(2) {
            if (0x40..=0x7e).contains(&byte) {
                final_idx = Some(idx);
                break;
            }
            if !(0x20..=0x3f).contains(&byte) {
                // Non-CSI byte (e.g., Ctrl+C, Esc, Enter, DEL, UTF-8) aborts the malformed
                // sequence without consuming the interrupting byte at `idx`.
                self.buf.drain(..idx);
                return !self.buf.is_empty();
            }
        }
        let Some(end) = final_idx else {
            if self.buf.len() >= MAX_CSI_BYTES {
                // Drain the overlong malformed prefix and discard remaining CSI
                // parameter/final bytes so they never replay as literal keystrokes.
                self.buf.drain(..limit);
                self.discarding_csi = true;
                return !self.buf.is_empty();
            }
            return false;
        };

        let params = self.buf[2..end].to_vec();
        let final_b = self.buf[end];
        self.buf.drain(..=end);

        if params == b"200" && final_b == b'~' {
            self.paste_buf = Some(Vec::new());
            self.paste_tail.clear();
            return !self.buf.is_empty();
        }
        if let Some(ev) = parse_csi(&params, final_b) {
            out.push(ev);
        }
        !self.buf.is_empty()
    }
}

fn decode_c0(byte: u8, base_mods: KeyModifiers) -> Option<KeyEvent> {
    match byte {
        b'\r' => Some(key_press(KeyCode::Enter, base_mods)),
        b'\n' => Some(key_press(
            KeyCode::Char('j'),
            base_mods | KeyModifiers::CONTROL,
        )),
        b'\t' => Some(key_press(KeyCode::Tab, base_mods)),
        0x7f | 0x08 => Some(key_press(KeyCode::Backspace, base_mods)),
        0x01..=0x1a => {
            let ch = char::from(b'a' + (byte - 1));
            Some(key_press(
                KeyCode::Char(ch),
                base_mods | KeyModifiers::CONTROL,
            ))
        }
        _ => None,
    }
}

const fn key_press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

enum Utf8Step {
    Char(char, usize),
    Incomplete,
    Invalid(usize),
}

fn decode_one_utf8(bytes: &[u8]) -> Utf8Step {
    let check_len = bytes.len().min(4);
    match std::str::from_utf8(&bytes[..check_len]) {
        Ok(s) => match s.chars().next() {
            Some(ch) => Utf8Step::Char(ch, ch.len_utf8()),
            None => Utf8Step::Incomplete,
        },
        Err(err) => {
            let valid = err.valid_up_to();
            if valid > 0
                && let Ok(prefix) = std::str::from_utf8(&bytes[..valid])
                && let Some(ch) = prefix.chars().next()
            {
                return Utf8Step::Char(ch, ch.len_utf8());
            }
            match err.error_len() {
                Some(n) => Utf8Step::Invalid(n.max(1)),
                None => Utf8Step::Incomplete,
            }
        }
    }
}

fn append_bounded(dst: &mut Vec<u8>, src: &[u8], cap: usize) {
    let rem = cap.saturating_sub(dst.len());
    if rem > 0 {
        let take = rem.min(src.len());
        dst.extend_from_slice(&src[..take]);
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
