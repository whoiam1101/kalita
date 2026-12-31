/*!
 * Deterministic, UTF-8-safe secret redaction applied before persisting memory
 * nodes and before formatting retrieved memory for provider context.
 */
use crate::schema::Node;
use kalita_core::sanitize::sanitize_multi_line;

/// Replacement token emitted for every redacted secret span.
pub const REDACTED: &str = "[REDACTED]";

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

const PREFIX_PATTERNS: &[(&str, usize)] = &[
    // (prefix, min_tail_len)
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

/// Deterministically sanitize invisible/control characters and redact known secret
/// patterns and exact `extra_secrets` from `input`.
///
/// Sanitizing before matching ensures zero-width or ANSI characters cannot be
/// smuggled inside a secret to evade redaction, and `[REDACTED]` introduces no
/// control characters. Always slices on valid UTF-8 character boundaries.
#[must_use]
pub fn redact_secrets(input: &str, extra_secrets: &[String]) -> String {
    if input.is_empty() {
        return String::new();
    }

    let cleaned = sanitize_multi_line(input);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    find_pem_spans(&cleaned, &mut spans);
    find_prefix_token_spans(&cleaned, &mut spans);
    find_aws_key_spans(&cleaned, &mut spans);
    find_auth_header_spans(&cleaned, &mut spans);
    find_env_assignment_spans(&cleaned, &mut spans);
    find_extra_secret_spans(&cleaned, extra_secrets, &mut spans);

    if spans.is_empty() {
        return cleaned;
    }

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
}

/// Redact secrets across all text fields of `node` in place.
pub fn redact_node(node: &mut Node, extra_secrets: &[String]) {
    node.title = redact_secrets(&node.title, extra_secrets);
    node.body = redact_secrets(&node.body, extra_secrets);
    for tag in &mut node.tags {
        *tag = redact_secrets(tag, extra_secrets);
    }
    if let Some(path) = &mut node.path {
        *path = redact_secrets(path, extra_secrets);
    }
    if let Some(sha) = &mut node.commit_sha {
        *sha = redact_secrets(sha, extra_secrets);
    }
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
            // Advance only past `-----BEGIN ` so a decoy prefix cannot swallow a real
            // PEM header on the same or following line.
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
        // Only the short `sk-` prefix needs a leading identifier boundary (to avoid matching
        // words like `task-...` or `disk-...`); distinctive vendor prefixes match anywhere so
        // stripped escape sequences cannot glue a prefix onto preceding text.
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
            let tail = &bytes[start + 4..end];
            let valid_tail = tail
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
        let matched_len = if starts_with_ascii_ci(&bytes[i..], b"bearer") {
            Some(6)
        } else if starts_with_ascii_ci(&bytes[i..], b"basic") {
            Some(5)
        } else {
            None
        };

        let Some(scheme_len) = matched_len else {
            i += 1;
            continue;
        };

        if i > 0 && is_ident_byte(bytes[i - 1]) {
            i += 1;
            continue;
        }

        let mut ws = i + scheme_len;
        if ws >= bytes.len() || !matches!(bytes[ws], b' ' | b'\t') {
            i += scheme_len;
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
        while key_start > 0 && is_env_key_byte(bytes[key_start - 1]) {
            key_start -= 1;
        }
        if key_start == key_end {
            continue;
        }
        let key = &input[key_start..key_end];
        if !is_sensitive_env_key(key) {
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

fn find_extra_secret_spans(input: &str, extra_secrets: &[String], spans: &mut Vec<(usize, usize)>) {
    for secret in extra_secrets {
        if secret.is_empty() {
            continue;
        }
        for (start, matched) in input.match_indices(secret.as_str()) {
            spans.push((start, start + matched.len()));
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

const fn is_env_key_byte(b: u8) -> bool {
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
