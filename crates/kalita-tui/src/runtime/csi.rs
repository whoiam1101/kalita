/*!
 * Pure CSI, Kitty `CSI u`, and SGR mouse escape-sequence decoders used by
 * `kalita-tui::runtime::input_parser`.
 */
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};

pub(crate) fn parse_csi(params: &[u8], final_b: u8) -> Option<Event> {
    if params.starts_with(b"<") && matches!(final_b, b'M' | b'm') {
        return parse_sgr_mouse(&params[1..], final_b == b'm').map(Event::Mouse);
    }
    if final_b == b'u' {
        return parse_kitty_csi_u(params).map(Event::Key);
    }
    if final_b == b'~' {
        return parse_csi_tilde(params).map(Event::Key);
    }
    if final_b == b'Z' {
        return Some(Event::Key(KeyEvent {
            code: KeyCode::BackTab,
            modifiers: KeyModifiers::SHIFT,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }));
    }

    let (mods, kind) = parse_csi_mod_and_kind(params)?;
    let code = match final_b {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        _ => return None,
    };
    Some(Event::Key(KeyEvent {
        code,
        modifiers: mods,
        kind,
        state: KeyEventState::NONE,
    }))
}

fn parse_csi_tilde(params: &[u8]) -> Option<KeyEvent> {
    let text = std::str::from_utf8(params).ok()?;
    let mut parts = text.split(';');
    let first = parts.next()?.parse::<u32>().ok()?;
    if first == 27 {
        let mod_field = parts.next()?;
        let cp = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        let (mods, kind) = decode_kitty_mod_field(mod_field);
        let code = decode_codepoint_key(cp)?;
        return Some(KeyEvent {
            code,
            modifiers: mods,
            kind,
            state: KeyEventState::NONE,
        });
    }
    let (mods, kind) = match parts.next() {
        Some(m) => decode_kitty_mod_field(m),
        None => (KeyModifiers::NONE, KeyEventKind::Press),
    };
    let code = match first {
        1 | 7 => KeyCode::Home,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        11 => KeyCode::F(1),
        12 => KeyCode::F(2),
        13 => KeyCode::F(3),
        14 => KeyCode::F(4),
        15 => KeyCode::F(5),
        17 => KeyCode::F(6),
        18 => KeyCode::F(7),
        19 => KeyCode::F(8),
        20 => KeyCode::F(9),
        21 => KeyCode::F(10),
        23 => KeyCode::F(11),
        24 => KeyCode::F(12),
        _ => return None,
    };
    Some(KeyEvent {
        code,
        modifiers: mods,
        kind,
        state: KeyEventState::NONE,
    })
}

fn parse_kitty_csi_u(params: &[u8]) -> Option<KeyEvent> {
    let text = std::str::from_utf8(params).ok()?;
    let mut parts = text.split(';');
    let cp_field = parts.next()?.split(':').next()?;
    let cp = cp_field.parse::<u32>().ok()?;
    let (mods, kind) = match parts.next() {
        Some(m) => decode_kitty_mod_field(m),
        None => (KeyModifiers::NONE, KeyEventKind::Press),
    };
    let code = decode_codepoint_key(cp)?;
    Some(KeyEvent {
        code,
        modifiers: mods,
        kind,
        state: KeyEventState::NONE,
    })
}

fn decode_codepoint_key(cp: u32) -> Option<KeyCode> {
    match cp {
        13 => Some(KeyCode::Enter),
        9 => Some(KeyCode::Tab),
        27 => Some(KeyCode::Esc),
        127 | 8 => Some(KeyCode::Backspace),
        other => char::from_u32(other).map(KeyCode::Char),
    }
}

fn parse_csi_mod_and_kind(params: &[u8]) -> Option<(KeyModifiers, KeyEventKind)> {
    let text = std::str::from_utf8(params).ok()?;
    if text.starts_with(['?', '>', '=', '<']) {
        return None;
    }
    let mut parts = text.split(';');
    let first = parts.next().unwrap_or("");
    if !first.is_empty() && first != "1" {
        return None;
    }
    let decoded = match parts.next() {
        Some(m) => decode_kitty_mod_field(m),
        None => (KeyModifiers::NONE, KeyEventKind::Press),
    };
    if parts.next().is_some() {
        return None;
    }
    Some(decoded)
}

fn decode_kitty_mod_field(field: &str) -> (KeyModifiers, KeyEventKind) {
    let mut sub = field.split(':');
    let raw_mod = sub
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(1)
        .saturating_sub(1);
    let mut mods = KeyModifiers::NONE;
    if (raw_mod & 1) != 0 {
        mods |= KeyModifiers::SHIFT;
    }
    if (raw_mod & 2) != 0 {
        mods |= KeyModifiers::ALT;
    }
    if (raw_mod & 4) != 0 {
        mods |= KeyModifiers::CONTROL;
    }
    if (raw_mod & 8) != 0 {
        mods |= KeyModifiers::SUPER;
    }
    if (raw_mod & 16) != 0 {
        mods |= KeyModifiers::HYPER;
    }
    if (raw_mod & 32) != 0 {
        mods |= KeyModifiers::META;
    }
    let kind = match sub.next().and_then(|s| s.parse::<u8>().ok()) {
        Some(2) => KeyEventKind::Repeat,
        Some(3) => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    };
    (mods, kind)
}

fn parse_sgr_mouse(params: &[u8], is_release: bool) -> Option<MouseEvent> {
    let text = std::str::from_utf8(params).ok()?;
    let mut parts = text.split(';');
    let btn = parts.next()?.parse::<u16>().ok()?;
    if (btn & 128) != 0 {
        return None;
    }
    let col = parts.next()?.parse::<u16>().ok()?.saturating_sub(1);
    let row = parts.next()?.parse::<u16>().ok()?.saturating_sub(1);

    let mut mods = KeyModifiers::NONE;
    if (btn & 4) != 0 {
        mods |= KeyModifiers::SHIFT;
    }
    if (btn & 8) != 0 {
        mods |= KeyModifiers::ALT;
    }
    if (btn & 16) != 0 {
        mods |= KeyModifiers::CONTROL;
    }

    let kind = if (btn & 64) != 0 {
        match btn & 3 {
            0 => MouseEventKind::ScrollUp,
            1 => MouseEventKind::ScrollDown,
            _ => return None,
        }
    } else if (btn & 32) != 0 {
        MouseEventKind::Moved
    } else {
        let button = match btn & 3 {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            2 => MouseButton::Right,
            _ => return None,
        };
        if is_release {
            MouseEventKind::Up(button)
        } else {
            MouseEventKind::Down(button)
        }
    };

    Some(MouseEvent {
        kind,
        column: col,
        row,
        modifiers: mods,
    })
}
