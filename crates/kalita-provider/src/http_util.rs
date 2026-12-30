/*!
 * Pure HTTP transport utilities: safe URL joining, pre-flight context window
 * checks, header validation and merging, `Content-Type` verification,
 * `Retry-After` parsing, retry backoff, error chain formatting, and redaction.
 */
use http::{
    HeaderMap, HeaderName, HeaderValue, Uri,
    header::{ACCEPT, CONTENT_TYPE, RETRY_AFTER},
};
use kalita_core::Fault;
use std::{
    cell::Cell,
    error::Error,
    fmt::Write as _,
    time::{Duration, SystemTime},
};
use url::Url;

/// Conservative byte-to-token ratio used for pre-flight context window checks.
///
/// Serialized JSON payloads average roughly 3–4 bytes per token; using floor
/// division by 4 (`body_bytes / 4 > window`) catches definite context overflows
/// before opening a socket without false-positiving on nearly full requests.
pub const PREFLIGHT_BYTES_PER_TOKEN: u64 = 4;

const FORBIDDEN_CUSTOM_HEADERS: &[&str] = &[
    "connection",
    "content-length",
    "host",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

const MIN_REDACTED_HEADER_VALUE_LEN: usize = 4;

/// Check whether a serialized request payload definitely exceeds `window` tokens.
pub(crate) fn check_preflight_window(body_bytes: usize, window: u64) -> Result<(), Fault> {
    let estimated_tokens = (body_bytes as u64) / PREFLIGHT_BYTES_PER_TOKEN;
    if window == 0 || estimated_tokens > window {
        return Err(Fault::Overflow);
    }
    Ok(())
}

/// Join a relative API `path` onto `base_url` without double slashes, rejecting
/// embedded userinfo, fragments, syntax violations, scheme/authority overrides,
/// or `..` traversal.
pub(crate) fn join_url(base_url: &str, path: &str) -> Result<Uri, Fault> {
    let base = parse_strict_base_url(base_url)?;
    validate_relative_path(path)?;

    let (raw_path, raw_query) = match path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path, None),
    };

    let base_prefix = base.path().trim_end_matches('/');
    let rel_clean = raw_path.trim_start_matches('/');
    let combined_path = if rel_clean.is_empty() {
        if base_prefix.is_empty() {
            "/".to_owned()
        } else {
            base_prefix.to_owned()
        }
    } else if base_prefix.is_empty() {
        format!("/{rel_clean}")
    } else {
        format!("{base_prefix}/{rel_clean}")
    };

    let mut joined = base.clone();
    joined.set_path(&combined_path);
    joined.set_fragment(None);
    if let Some(q) = raw_query {
        let merged = match base.query() {
            Some(existing) if !existing.is_empty() && !q.is_empty() => format!("{existing}&{q}"),
            Some(existing) if !existing.is_empty() => existing.to_owned(),
            _ => q.to_owned(),
        };
        joined.set_query(Some(&merged));
    }

    // Defense in depth: verify joining preserved exact scheme, host, port, and userinfo.
    let same_origin = joined.scheme() == base.scheme()
        && joined.host_str() == base.host_str()
        && joined.port_or_known_default() == base.port_or_known_default()
        && joined.username().is_empty()
        && joined.password().is_none()
        && joined.fragment().is_none();
    let expected_prefix = if base_prefix.is_empty() {
        "/"
    } else {
        base_prefix
    };
    let within_base = joined.path() == expected_prefix
        || (expected_prefix == "/" && joined.path().starts_with('/'))
        || joined
            .path()
            .strip_prefix(expected_prefix)
            .is_some_and(|rest| rest.starts_with('/'));

    if !same_origin || !within_base {
        return Err(Fault::Fatal(
            "refusing unsafe provider path for endpoint base_url".to_owned(),
        ));
    }

    Uri::try_from(joined.as_str())
        .map_err(|err| Fault::Fatal(format!("invalid joined request URI: {err}")))
}

fn parse_strict_base_url(base_url: &str) -> Result<Url, Fault> {
    if base_url.is_empty() || base_url != base_url.trim() {
        return Err(Fault::Fatal(
            "endpoint base_url must be non-empty with no leading or trailing whitespace".to_owned(),
        ));
    }
    if base_url.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(Fault::Fatal(
            "endpoint base_url must not contain control characters".to_owned(),
        ));
    }
    if base_url.contains('\\') {
        return Err(Fault::Fatal(
            "endpoint base_url must not contain backslashes".to_owned(),
        ));
    }

    // Check ASCII prefix bytes before slicing so multi-byte UTF-8 never panics.
    let bytes = base_url.as_bytes();
    let after_scheme = if bytes
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
    {
        &base_url[7..]
    } else if bytes
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
    {
        &base_url[8..]
    } else {
        return Err(Fault::Fatal(
            "endpoint base_url must begin with http:// or https://".to_owned(),
        ));
    };

    if after_scheme.starts_with('/') {
        return Err(Fault::Fatal(
            "endpoint base_url authority must not start with '/'".to_owned(),
        ));
    }

    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    if after_scheme[..authority_end].contains('@') {
        return Err(Fault::Fatal(
            "endpoint base_url must not contain embedded userinfo credentials".to_owned(),
        ));
    }

    let violation = Cell::new(None);
    let base = Url::options()
        .syntax_violation_callback(Some(&|v| {
            if violation.get().is_none() {
                violation.set(Some(v));
            }
        }))
        .parse(base_url)
        .map_err(|err| Fault::Fatal(format!("invalid endpoint base_url: {err}")))?;

    if let Some(v) = violation.get() {
        return Err(Fault::Fatal(format!(
            "endpoint base_url has URL syntax violation: {v}"
        )));
    }
    if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
        return Err(Fault::Fatal(
            "endpoint base_url must use http or https with a host".to_owned(),
        ));
    }
    if base.cannot_be_a_base() {
        return Err(Fault::Fatal(
            "endpoint base_url cannot be a base URL".to_owned(),
        ));
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err(Fault::Fatal(
            "endpoint base_url must not contain embedded userinfo credentials".to_owned(),
        ));
    }
    if base.fragment().is_some() {
        return Err(Fault::Fatal(
            "endpoint base_url must not contain a URL fragment".to_owned(),
        ));
    }
    Ok(base)
}

fn validate_relative_path(path: &str) -> Result<(), Fault> {
    if path.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(Fault::Fatal(
            "provider path must not contain control characters".to_owned(),
        ));
    }
    if path.contains('\\') || path.contains('#') || path.contains("://") || path.starts_with("//") {
        return Err(Fault::Fatal(
            "provider path must be a relative path without scheme, authority, or fragment"
                .to_owned(),
        ));
    }
    let path_only = path.split_once('?').map_or(path, |(p, _)| p);
    for seg in path_only.split('/') {
        if seg == ".." || seg == "." {
            return Err(Fault::Fatal(
                "provider path must not contain relative dot segments".to_owned(),
            ));
        }
        let lower = seg.to_ascii_lowercase();
        if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
            return Err(Fault::Fatal(
                "provider path must not contain percent-encoded traversal sequences".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Validate and merge `Endpoint.headers` with `Http.headers`.
///
/// Protocol headers from `Format::http` override colliding operator headers, while
/// default `Content-Type: application/json` and `Accept: text/event-stream` are filled
/// in when neither side sets them. Error messages never include header values.
pub(crate) fn build_headers(
    endpoint_headers: &[(String, String)],
    http_headers: &[(String, String)],
) -> Result<HeaderMap, Fault> {
    let mut map = HeaderMap::new();
    for (name, value) in endpoint_headers.iter().chain(http_headers.iter()) {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Fault::Fatal(format!("invalid HTTP header name '{name}'")))?;
        if FORBIDDEN_CUSTOM_HEADERS.contains(&header_name.as_str()) {
            return Err(Fault::Fatal(format!(
                "HTTP header '{name}' is managed by the transport and cannot be overridden"
            )));
        }
        if !value
            .as_bytes()
            .iter()
            .all(|&b| b == b'\t' || (0x20..=0x7E).contains(&b))
        {
            return Err(Fault::Fatal(format!(
                "invalid HTTP header value for '{name}'"
            )));
        }
        let header_value = HeaderValue::from_str(value)
            .map_err(|_| Fault::Fatal(format!("invalid HTTP header value for '{name}'")))?;
        map.insert(header_name, header_value);
    }

    if !map.contains_key(CONTENT_TYPE) {
        map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    if !map.contains_key(ACCEPT) {
        map.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    }
    Ok(map)
}

/// Return true if `headers` declares a `text/event-stream` media type (ignoring parameters).
#[must_use]
pub(crate) fn is_event_stream_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(';').next())
        .is_some_and(|essence| essence.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// Return a readable description of the response `Content-Type` header for diagnostics.
#[must_use]
pub(crate) fn content_type_label(headers: &HeaderMap) -> String {
    match headers.get(CONTENT_TYPE) {
        None => "<missing>".to_owned(),
        Some(v) => v
            .to_str()
            .map_or_else(|_| "<non-ascii>".to_owned(), |s| s.trim().to_owned()),
    }
}

/// Parse an HTTP `Retry-After` header (delta-seconds or IMF-fixdate HTTP-date).
#[must_use]
pub(crate) fn parse_retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let target = httpdate::parse_http_date(raw).ok()?;
    Some(target.duration_since(now).unwrap_or(Duration::ZERO))
}

/// Compute the wait duration before retry `attempt` (0-indexed), capped at `max_backoff`.
///
/// Priority order: explicit `after_ms` from `Failure::Retry` > HTTP `Retry-After` header
/// > exponential backoff (`base_backoff * 2^attempt`).
#[must_use]
pub(crate) fn compute_retry_delay(
    after_ms: Option<u64>,
    retry_after: Option<Duration>,
    attempt: u32,
    base_backoff: Duration,
    max_backoff: Duration,
) -> Duration {
    let raw = if let Some(ms) = after_ms {
        Duration::from_millis(ms)
    } else if let Some(header_delay) = retry_after {
        header_delay
    } else {
        let shift = attempt.min(31);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        base_backoff.saturating_mul(factor)
    };
    raw.min(max_backoff)
}

/// Collect active API key and sensitive header values (plus percent-encoded variants)
/// to redact from diagnostics and error bodies.
#[must_use]
pub(crate) fn collect_secrets(
    api_key: Option<&str>,
    endpoint_headers: &[(String, String)],
    http_headers: &[(String, String)],
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(key) = api_key
        && !key.is_empty()
    {
        push_secret_variants(&mut out, key);
    }
    for (name, value) in endpoint_headers.iter().chain(http_headers.iter()) {
        if !is_sensitive_header(name) {
            continue;
        }
        let trimmed = value.trim();
        if trimmed.len() >= MIN_REDACTED_HEADER_VALUE_LEN {
            push_secret_variants(&mut out, trimmed);
        }
        if let Some((_, credential)) = trimmed.split_once(char::is_whitespace) {
            let cred = credential.trim();
            if cred.len() >= MIN_REDACTED_HEADER_VALUE_LEN {
                push_secret_variants(&mut out, cred);
            }
        }
        if name.to_ascii_lowercase().contains("cookie") {
            for pair in trimmed.split(';') {
                if let Some((_, cookie_val)) = pair.split_once('=') {
                    let val = cookie_val.trim();
                    if val.len() >= MIN_REDACTED_HEADER_VALUE_LEN {
                        push_secret_variants(&mut out, val);
                    }
                }
            }
        }
    }
    // Redact longest tokens first so shorter substrings do not leave partial fragments.
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    out.dedup();
    out
}

fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "authorization"
        || lower == "proxy-authorization"
        || lower.contains("auth")
        || lower.contains("cookie")
        || lower.contains("credential")
        || lower.contains("key")
        || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("token")
}

fn push_secret_variants(out: &mut Vec<String>, raw: &str) {
    out.push(raw.to_owned());
    let upper = percent_encode_rfc3986(raw, true);
    if upper != raw {
        let lower = percent_encode_rfc3986(raw, false);
        out.push(upper);
        out.push(lower);
    }
}

fn percent_encode_rfc3986(input: &str, uppercase: bool) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            encoded.push(char::from(byte));
        } else if uppercase {
            let _ = write!(encoded, "%{byte:02X}");
        } else {
            let _ = write!(encoded, "%{byte:02x}");
        }
    }
    encoded
}

/// Replace any occurrence of every tracked secret with `"[REDACTED]"`.
#[must_use]
pub(crate) fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "[REDACTED]");
        }
    }
    out
}

/// Redact all tracked secrets from any diagnostic text carried by a [`Fault`].
#[must_use]
pub(crate) fn redact_fault(fault: Fault, secrets: &[String]) -> Fault {
    match fault {
        Fault::Rejected(msg) => Fault::Rejected(redact_secrets(&msg, secrets)),
        Fault::Fatal(msg) => Fault::Fatal(redact_secrets(&msg, secrets)),
        Fault::Overflow => Fault::Overflow,
    }
}

/// Walk `Error::source()` so wrapper errors (like hyper's generic connect error)
/// surface the underlying root cause.
#[must_use]
pub(crate) fn format_error_chain(err: &dyn Error) -> String {
    let mut out = err.to_string();
    let mut current = err.source();
    while let Some(source) = current {
        let msg = source.to_string();
        if !msg.is_empty() && !out.ends_with(&msg) {
            out.push_str(": ");
            out.push_str(&msg);
        }
        current = source.source();
    }
    out
}

/// Produce a short, single-line summary of an error body for fallback messages.
#[must_use]
pub(crate) fn summarize_error(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "empty response body".to_owned();
    }
    trimmed
        .chars()
        .take(240)
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests;
