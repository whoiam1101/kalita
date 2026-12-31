/*!
 * Panic hook guard and panic-payload sanitizer/redactor for `kalita-tui`:
 * runs lock-free TTY teardown first, strips terminal escape/BiDi sequences,
 * redacts common secret patterns, bounds output to 2 KiB, and restores the
 * previous hook on normal drop.
 *
 * Secret pattern matching lives here rather than importing `kalita-memory`
 * because Doctrine #16 restricts outer crates to depend only on `kalita-core`.
 */
use super::{teardown_tty_once, write_fd_best_effort};
use kalita_core::sanitize::sanitize_multi_line;
use std::{
    io,
    os::fd::AsFd,
    panic::{self, PanicHookInfo},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

/// Maximum byte length of a formatted panic message emitted to `stderr`.
pub const MAX_PANIC_PAYLOAD_BYTES: usize = 2048;

const REDACTED: &str = "[REDACTED]";
const TRUNCATED_SUFFIX: &str = "... [truncated]";

const PREFIX_PATTERNS: &[(&str, usize)] = &[
    ("sk-ant-", 8),
    ("sk-proj-", 8),
    ("sk-", 16),
    ("github_pat_", 16),
    ("ghp_", 16),
    ("gho_", 16),
    ("ghu_", 16),
    ("ghs_", 16),
    ("ghr_", 16),
    ("xoxb-", 10),
    ("xoxp-", 10),
    ("xoxa-", 10),
    ("xoxr-", 10),
    ("xoxs-", 10),
    ("AIza", 20),
];

const ENV_KEY_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_SECRET",
    "_TOKEN",
    "_PASSWORD",
    "_PASSWD",
    "_SECRET_KEY",
    "_ACCESS_KEY",
    "_PRIVATE_KEY",
    "_KEY",
];

const ENV_KEY_EXACT: &[&str] = &[
    "API_KEY",
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "AUTH_TOKEN",
    "ACCESS_TOKEN",
    "REFRESH_TOKEN",
    "CLIENT_SECRET",
    "PRIVATE_KEY",
];

type BoxedHook = Box<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;

/// Scoped panic hook that guarantees lock-free TTY restoration before printing
/// a sanitized, secret-redacted, byte-bounded panic message to `stderr`.
pub struct PanicHookGuard {
    active: Arc<AtomicBool>,
    prev: Arc<Mutex<Option<BoxedHook>>>,
}

impl PanicHookGuard {
    /// Install the TUI panic hook and return an RAII guard that restores the
    /// previous hook on normal (non-unwinding) drop.
    #[must_use]
    pub fn install() -> Self {
        let prev = Arc::new(Mutex::new(Some(panic::take_hook())));
        let active = Arc::new(AtomicBool::new(true));

        let hook_active = Arc::clone(&active);
        let hook_prev = Arc::clone(&prev);
        panic::set_hook(Box::new(move |info| {
            if hook_active.load(Ordering::Acquire) {
                teardown_tty_once();
                let formatted = format_panic_info(info);
                write_fd_best_effort(io::stderr().as_fd(), formatted.as_bytes());
            } else if let Ok(guard) = hook_prev.try_lock()
                && let Some(old_hook) = guard.as_ref()
            {
                old_hook(info);
            }
        }));

        Self { active, prev }
    }
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        if !thread::panicking() {
            let previous = self
                .prev
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(hook) = previous {
                panic::set_hook(hook);
            }
        }
    }
}

/// Format a [`PanicHookInfo`] into a sanitized, redacted, bounded `stderr` line.
#[must_use]
pub fn format_panic_info(info: &PanicHookInfo<'_>) -> String {
    let payload = info
        .payload()
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload");
    let location = info
        .location()
        .map(|loc| (loc.file(), loc.line(), loc.column()));
    format_panic_message(payload, location)
}

/// Format a panic payload and optional source location with sanitization,
/// secret redaction, and strict `<= MAX_PANIC_PAYLOAD_BYTES` bounding.
#[must_use]
pub fn format_panic_message(payload: &str, location: Option<(&str, u32, u32)>) -> String {
    let raw = match location {
        Some((file, line, col)) => format!("kalita panic at {file}:{line}:{col}: {payload}"),
        None => format!("kalita panic: {payload}"),
    };
    let mut bounded = bound_utf8(
        &sanitize_and_redact_panic(&raw),
        MAX_PANIC_PAYLOAD_BYTES.saturating_sub(1),
    );
    bounded.push('\n');
    bounded
}

/// Sanitize terminal escapes/control/BiDi characters and redact common secret
/// patterns from an untrusted panic string, keeping output `<= MAX_PANIC_PAYLOAD_BYTES`.
#[must_use]
pub fn sanitize_and_redact_panic(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let cleaned = sanitize_multi_line(raw);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    find_pem_spans(&cleaned, &mut spans);
    find_prefix_token_spans(&cleaned, &mut spans);
    find_aws_key_spans(&cleaned, &mut spans);
    find_auth_header_spans(&cleaned, &mut spans);
    find_env_assignment_spans(&cleaned, &mut spans);

    let redacted = if spans.is_empty() {
        cleaned
    } else {
        let merged = merge_spans(spans);
        let mut out = String::with_capacity(cleaned.len());
        let mut cursor = 0;
        for (start, end) in merged {
            if start > cursor {
                out.push_str(&cleaned[cursor..start]);
            }
            out.push_str(REDACTED);
            cursor = end;
        }
        if cursor < cleaned.len() {
            out.push_str(&cleaned[cursor..]);
        }
        out
    };
    bound_utf8(&redacted, MAX_PANIC_PAYLOAD_BYTES)
}

fn bound_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    if max_bytes <= TRUNCATED_SUFFIX.len() {
        let mut end = max_bytes;
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        return input[..end].to_owned();
    }
    let mut end = max_bytes - TRUNCATED_SUFFIX.len();
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(max_bytes);
    out.push_str(&input[..end]);
    out.push_str(TRUNCATED_SUFFIX);
    out
}

fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.retain(|&(s, e)| s < e);
    spans.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
            continue;
        }
        merged.push((start, end));
    }
    merged
}

fn find_pem_spans(input: &str, spans: &mut Vec<(usize, usize)>) {
    let mut search_from = 0;
    while let Some(rel) = input[search_from..].find("-----BEGIN ") {
        let start = search_from + rel;
        let after_begin = start + "-----BEGIN ".len();
        let Some(header_end_rel) = input[after_begin..].find("-----") else {
            break;
        };
        let header = &input[after_begin..after_begin + header_end_rel];
        let header_close = after_begin + header_end_rel + "-----".len();
        if !header.contains("PRIVATE KEY") || header.contains('\n') {
            search_from = after_begin;
            continue;
        }
        let end = if let Some(end_rel) = input[header_close..].find("-----END ") {
            let end_start = header_close + end_rel + "-----END ".len();
            if let Some(tail_rel) = input[end_start..].find("-----") {
                end_start + tail_rel + "-----".len()
            } else {
                input.len()
            }
        } else {
            input.len()
        };
        spans.push((start, end));
        search_from = end;
    }
}

fn find_prefix_token_spans(input: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = input.as_bytes();
    for &(prefix, min_tail) in PREFIX_PATTERNS {
        let require_boundary = prefix == "sk-";
        for (start, _) in input.match_indices(prefix) {
            if require_boundary && start > 0 && is_ident_byte(bytes[start - 1]) {
                continue;
            }
            let tail_start = start + prefix.len();
            let mut end = tail_start;
            while end < bytes.len() && is_secret_token_byte(bytes[end]) {
                end += 1;
            }
            if end - tail_start >= min_tail {
                spans.push((start, end));
            }
        }
    }
}

fn find_aws_key_spans(input: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = input.as_bytes();
    for prefix in ["AKIA", "ASIA"] {
        for (start, _) in input.match_indices(prefix) {
            if start > 0 && is_ident_byte(bytes[start - 1]) {
                continue;
            }
            let end = start + 20;
            if end > bytes.len() {
                continue;
            }
            let valid_tail = bytes[start + 4..end]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
            let clean_after = end == bytes.len() || !is_ident_byte(bytes[end]);
            if valid_tail && clean_after {
                spans.push((start, end));
            }
        }
    }
}

fn find_auth_header_spans(input: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let scheme_len = if starts_with_ascii_ci(&bytes[i..], b"bearer") {
            Some(6)
        } else if starts_with_ascii_ci(&bytes[i..], b"basic") {
            Some(5)
        } else {
            None
        };
        let Some(len) = scheme_len else {
            i += 1;
            continue;
        };
        if i > 0 && is_ident_byte(bytes[i - 1]) {
            i += 1;
            continue;
        }
        let mut ws = i + len;
        if ws >= bytes.len() || !matches!(bytes[ws], b' ' | b'\t') {
            i += len;
            continue;
        }
        while ws < bytes.len() && matches!(bytes[ws], b' ' | b'\t') {
            ws += 1;
        }
        let tok_start = ws;
        let mut tok_end = tok_start;
        while tok_end < bytes.len() && is_auth_token_byte(bytes[tok_end]) {
            tok_end += 1;
        }
        if tok_end - tok_start >= 8 && &input[tok_start..tok_end] != REDACTED {
            spans.push((tok_start, tok_end));
            i = tok_end;
        } else {
            i = tok_start.max(i + 1);
        }
    }
}

fn find_env_assignment_spans(input: &str, spans: &mut Vec<(usize, usize)>) {
    let bytes = input.as_bytes();
    for (eq_pos, _) in input.match_indices('=') {
        let mut key_end = eq_pos;
        while key_end > 0 && matches!(bytes[key_end - 1], b' ' | b'\t') {
            key_end -= 1;
        }
        let mut key_start = key_end;
        while key_start > 0 && is_ident_byte(bytes[key_start - 1]) {
            key_start -= 1;
        }
        if key_start == key_end || !is_sensitive_env_key(&input[key_start..key_end]) {
            continue;
        }
        let mut val_start = eq_pos + 1;
        while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
            val_start += 1;
        }
        if val_start >= bytes.len() {
            continue;
        }
        let (inner_start, inner_end) = if let quote @ (b'"' | b'\'') = bytes[val_start] {
            let s = val_start + 1;
            let mut e = s;
            while e < bytes.len() && bytes[e] != quote && !matches!(bytes[e], b'\n' | b'\r') {
                e += 1;
            }
            (s, e)
        } else {
            let s = val_start;
            let mut e = s;
            while e < bytes.len() && !is_env_value_delimiter(bytes[e]) {
                e += 1;
            }
            (s, e)
        };
        if inner_end > inner_start && &input[inner_start..inner_end] != REDACTED {
            spans.push((inner_start, inner_end));
        }
    }
}

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    ENV_KEY_EXACT.contains(&upper.as_str())
        || ENV_KEY_SUFFIXES
            .iter()
            .any(|suffix| upper.ends_with(suffix))
}

fn starts_with_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    haystack.len() >= needle_lower.len()
        && haystack[..needle_lower.len()]
            .iter()
            .zip(needle_lower)
            .all(|(h, n)| h.to_ascii_lowercase() == *n)
}

const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

const fn is_secret_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

const fn is_auth_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
}

const fn is_env_value_delimiter(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b';' | b',' | b')' | b'"' | b'\'')
}
