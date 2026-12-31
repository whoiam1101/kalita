/*!
 * Physical-key normalization from Russian Cyrillic (`ЙЦУКЕН`) to `QWERTY` for
 * `Ctrl+`/`Alt+` shortcuts and modal single-key bindings, leaving normal
 * Cyrillic text entry untouched.
 */
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Map a Russian `ЙЦУКЕН` character (lowercase or uppercase) to the character
/// on the same physical `QWERTY` key, returning `None` for other characters.
#[must_use]
pub const fn cyrillic_to_qwerty(ch: char) -> Option<char> {
    let mapped = match ch {
        'й' => 'q',
        'ц' => 'w',
        'у' => 'e',
        'к' => 'r',
        'е' => 't',
        'н' => 'y',
        'г' => 'u',
        'ш' => 'i',
        'щ' => 'o',
        'з' => 'p',
        'х' => '[',
        'ъ' => ']',
        'ф' => 'a',
        'ы' => 's',
        'в' => 'd',
        'а' => 'f',
        'п' => 'g',
        'р' => 'h',
        'о' => 'j',
        'л' => 'k',
        'д' => 'l',
        'ж' => ';',
        'э' => '\'',
        'я' => 'z',
        'ч' => 'x',
        'с' => 'c',
        'м' => 'v',
        'и' => 'b',
        'т' => 'n',
        'ь' => 'm',
        'б' => ',',
        'ю' => '.',
        'ё' => '`',
        'Й' => 'Q',
        'Ц' => 'W',
        'У' => 'E',
        'К' => 'R',
        'Е' => 'T',
        'Н' => 'Y',
        'Г' => 'U',
        'Ш' => 'I',
        'Щ' => 'O',
        'З' => 'P',
        'Х' => '{',
        'Ъ' => '}',
        'Ф' => 'A',
        'Ы' => 'S',
        'В' => 'D',
        'А' => 'F',
        'П' => 'G',
        'Р' => 'H',
        'О' => 'J',
        'Л' => 'K',
        'Д' => 'L',
        'Ж' => ':',
        'Э' => '"',
        'Я' => 'Z',
        'Ч' => 'X',
        'С' => 'C',
        'М' => 'V',
        'И' => 'B',
        'Т' => 'N',
        'Ь' => 'M',
        'Б' => '<',
        'Ю' => '>',
        'Ё' => '~',
        _ => return None,
    };
    Some(mapped)
}

/// Normalize a single character for modal key bindings (`Stream Browse`,
/// `Approval`, `TrustPrompt`), preserving non-Cyrillic keys as-is.
#[must_use]
pub const fn normalize_modal_char(ch: char) -> char {
    match cyrillic_to_qwerty(ch) {
        Some(mapped) => mapped,
        None => ch,
    }
}

/// Normalize `Ctrl+` and `Alt+` shortcut chords from `ЙЦУКЕН` to `QWERTY` while
/// leaving plain/Shift Cyrillic text entry completely untouched.
#[must_use]
pub fn normalize_chord(mut event: KeyEvent) -> KeyEvent {
    if event
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && let KeyCode::Char(ch) = event.code
        && let Some(mapped) = cyrillic_to_qwerty(ch)
    {
        event.code = KeyCode::Char(mapped);
    }
    event
}

/// Normalize any character key event (both chords and single-key bindings) from
/// `ЙЦУКЕН` to `QWERTY` for modal screens where free-text typing is inactive.
#[must_use]
pub fn normalize_modal_key(mut event: KeyEvent) -> KeyEvent {
    if let KeyCode::Char(ch) = event.code {
        event.code = KeyCode::Char(normalize_modal_char(ch));
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_all_documented_ctrl_and_alt_cyrillic_chords() {
        let cases = [
            ('ч', 'x'),
            ('Ч', 'X'),
            ('з', 'p'),
            ('к', 'r'),
            ('щ', 'o'),
            ('п', 'g'),
            ('н', 'y'),
            ('е', 't'),
            ('д', 'l'),
            ('я', 'z'),
            ('с', 'c'),
            ('ф', 'a'),
            ('у', 'e'),
            ('г', 'u'),
            ('л', 'k'),
            ('ц', 'w'),
            ('о', 'j'),
            ('в', 'd'),
            ('и', 'b'),
            ('а', 'f'),
        ];
        for (cyr, lat) in cases {
            let ctrl = normalize_chord(KeyEvent::new(KeyCode::Char(cyr), KeyModifiers::CONTROL));
            assert_eq!(ctrl.code, KeyCode::Char(lat));
            let alt = normalize_chord(KeyEvent::new(KeyCode::Char(cyr), KeyModifiers::ALT));
            assert_eq!(alt.code, KeyCode::Char(lat));
        }
    }

    #[test]
    fn preserves_plain_and_shifted_cyrillic_text_in_composer() {
        for (ch, mods) in [
            ('п', KeyModifiers::NONE),
            ('П', KeyModifiers::SHIFT),
            ('ё', KeyModifiers::NONE),
            ('Ё', KeyModifiers::SHIFT),
            ('ж', KeyModifiers::NONE),
        ] {
            let ev = KeyEvent::new(KeyCode::Char(ch), mods);
            assert_eq!(normalize_chord(ev), ev);
        }
    }

    #[test]
    fn modal_normalization_maps_single_keys_preserving_case_and_latin() {
        let pairs = [
            ('н', 'y'),
            ('т', 'n'),
            ('о', 'j'),
            ('л', 'k'),
            ('г', 'u'),
            ('в', 'd'),
            ('п', 'g'),
            ('П', 'G'),
            ('у', 'e'),
            ('щ', 'o'),
            ('ш', 'i'),
            ('y', 'y'),
            ('G', 'G'),
            ('/', '/'),
        ];
        for (input, expected) in pairs {
            let ev = normalize_modal_key(KeyEvent::new(KeyCode::Char(input), KeyModifiers::NONE));
            assert_eq!(ev.code, KeyCode::Char(expected));
        }

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(normalize_modal_key(enter), enter);
    }

    #[test]
    fn maps_cyrillic_punctuation_preserves_modifiers_and_passes_through_non_cyrillic() {
        let punct_pairs = [
            ('х', '['),
            ('ъ', ']'),
            ('ж', ';'),
            ('э', '\''),
            ('б', ','),
            ('ю', '.'),
            ('ё', '`'),
            ('Х', '{'),
            ('Ъ', '}'),
            ('Ж', ':'),
            ('Э', '"'),
            ('Б', '<'),
            ('Ю', '>'),
            ('Ё', '~'),
        ];
        for (cyr, lat) in punct_pairs {
            assert_eq!(cyrillic_to_qwerty(cyr), Some(lat));
            assert_eq!(normalize_modal_char(cyr), lat);
        }

        // Ctrl+Shift and Alt+Shift chords normalize while preserving exact modifiers.
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let ev1 = normalize_chord(KeyEvent::new(KeyCode::Char('Ч'), ctrl_shift));
        assert_eq!(ev1.code, KeyCode::Char('X'));
        assert_eq!(ev1.modifiers, ctrl_shift);

        let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
        let ev2 = normalize_chord(KeyEvent::new(KeyCode::Char('У'), alt_shift));
        assert_eq!(ev2.code, KeyCode::Char('E'));
        assert_eq!(ev2.modifiers, alt_shift);

        // Non-Cyrillic Ctrl/Alt chords pass through unchanged with modifiers preserved.
        for ev in [
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('é'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Left, KeyModifiers::ALT),
        ] {
            assert_eq!(normalize_chord(ev), ev);
        }
    }
}
