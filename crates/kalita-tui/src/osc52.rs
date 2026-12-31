/*!
 * Write-only `OSC 52` clipboard escape sequence builder with pure safe-Rust
 * base64 encoding, `64 KiB` UTF-8 boundary truncation, `tmux` DCS passthrough,
 * and `macOS Terminal.app` factual notice. Never emits `OSC 52;c;?` read queries.
 */
use kalita_core::sanitize::sanitize_multi_line;

/// Maximum sanitized UTF-8 payload size copied through `OSC 52` (64 KiB).
pub const MAX_OSC52_BYTES: usize = 64 * 1024;

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Result of building a write-only `OSC 52` clipboard sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Osc52Result {
    /// Escape sequence to write to the terminal, or `None` when disabled.
    pub sequence: Option<String>,
    /// True when the sanitized payload exceeded [`MAX_OSC52_BYTES`] and was truncated.
    pub truncated: bool,
    /// Number of sanitized UTF-8 bytes encoded into the clipboard sequence.
    pub copied_bytes: usize,
    /// Optional factual status notice (disabled, truncated, or `macOS Terminal.app`).
    pub notice: Option<String>,
}

/// Build a write-only `OSC 52` clipboard sequence from `text`.
///
/// - When `enabled` is `false`, emits no sequence and returns a disabled notice.
/// - Sanitizes `text` via [`sanitize_multi_line`], truncates on a UTF-8 boundary
///   to at most [`MAX_OSC52_BYTES`], base64-encodes the payload, and wraps it in
///   `\x1b]52;c;<b64>\x07` (or `tmux` DCS passthrough when `in_tmux` is `true`).
/// - Never emits `OSC 52;c;?` clipboard read queries.
#[must_use]
pub fn build_osc52(
    text: &str,
    enabled: bool,
    in_tmux: bool,
    is_apple_terminal: bool,
) -> Osc52Result {
    if !enabled {
        return Osc52Result {
            sequence: None,
            truncated: false,
            copied_bytes: 0,
            notice: Some("clipboard copy disabled (tui.osc52 = false)".to_owned()),
        };
    }

    let clean = sanitize_multi_line(text);
    let (payload, truncated) = truncate_utf8(&clean, MAX_OSC52_BYTES);
    let encoded = encode_base64(payload.as_bytes());

    let sequence = if in_tmux {
        format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{encoded}\x07")
    };

    let notice = match (truncated, is_apple_terminal) {
        (true, true) => {
            Some("copied (truncated to 64 KiB; Terminal.app does not support OSC 52)".to_owned())
        }
        (true, false) => Some("copied (truncated to 64 KiB)".to_owned()),
        (false, true) => Some("copied (Terminal.app does not support OSC 52)".to_owned()),
        (false, false) => None,
    };

    Osc52Result {
        sequence: Some(sequence),
        truncated,
        copied_bytes: payload.len(),
        notice,
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> (&str, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (&input[..end], true)
}

/// Encode `bytes` with standard RFC 4648 base64 (`A-Z`, `a-z`, `0-9`, `+`, `/`, `=`).
#[must_use]
pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3).saturating_mul(4));
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(char::from(B64_TABLE[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(B64_TABLE[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(B64_TABLE[((triple >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(B64_TABLE[(triple & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}
