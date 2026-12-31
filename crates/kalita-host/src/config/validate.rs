/*!
 * Semantic validation and endpoint locality classification for user and project
 * configurations: URL parsing and loopback detection, header/env-name hygiene,
 * finite positive limits, and non-negative pricing checks.
 */
use super::types::{
    ApprovalRules, ConfigError, EndpointConfig, EndpointLocality, LimitsConfig, PriceConfig,
    ProjectConfig, TuiConfig, UserConfig,
};
use std::{cell::Cell, collections::HashSet};
use url::{Host, Url};

const FORBIDDEN_TRANSPORT_HEADERS: &[&str] = &[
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

/// Validate an endpoint `base_url` and classify its host as [`EndpointLocality::Local`]
/// (loopback) or [`EndpointLocality::Remote`].
///
/// A host is classified as local iff it is `localhost` (case-insensitive, with or without a
/// single trailing dot), an IPv4 loopback address (`127.0.0.0/8`), or an IPv6 loopback
/// address (`::1` or IPv4-mapped `::ffff:127.0.0.0/8`).
pub fn classify_endpoint_url(base_url: &str) -> Result<EndpointLocality, ConfigError> {
    validate_base_url("base_url", base_url)
}

pub(crate) fn validate_user_config(user: &UserConfig) -> Result<(), ConfigError> {
    validate_limits(&user.limits)?;
    validate_approval_rules(&user.approval)?;
    validate_tui(user.tui)?;

    for (name, endpoint) in &user.endpoint {
        if !is_valid_endpoint_name(name) {
            return Err(invalid(
                format!("endpoint.{name}"),
                "endpoint name must be non-empty ASCII [A-Za-z0-9._-]",
            ));
        }
        validate_endpoint(name, endpoint)?;
    }

    if let Some(default_ep) = &user.default_endpoint {
        if !is_valid_endpoint_name(default_ep) {
            return Err(invalid(
                "default_endpoint",
                "endpoint name must be non-empty ASCII [A-Za-z0-9._-]",
            ));
        }
        if !user.endpoint.contains_key(default_ep) {
            return Err(ConfigError::UnknownEndpoint {
                name: default_ep.clone(),
            });
        }
    }

    Ok(())
}

pub(crate) fn validate_project_config(project: &ProjectConfig) -> Result<(), ConfigError> {
    if let Some(name) = &project.endpoint
        && !is_valid_endpoint_name(name)
    {
        return Err(invalid(
            "endpoint",
            "endpoint name must be non-empty ASCII [A-Za-z0-9._-]",
        ));
    }

    if let Some(limits) = &project.limits {
        if let Some(turns) = limits.turns
            && turns == 0
        {
            return Err(invalid("limits.turns", "must be greater than 0"));
        }
        if let Some(cost) = limits.cost
            && (!cost.is_finite() || cost <= 0.0)
        {
            return Err(invalid("limits.cost", "must be finite and greater than 0"));
        }
        if let Some(window) = limits.window
            && window == 0
        {
            return Err(invalid("limits.window", "must be greater than 0"));
        }
        if let Some(default_timeout_s) = limits.default_timeout_s
            && default_timeout_s == 0
        {
            return Err(invalid(
                "limits.default_timeout_s",
                "must be greater than 0",
            ));
        }
        if let Some(max_timeout_s) = limits.max_timeout_s
            && max_timeout_s == 0
        {
            return Err(invalid("limits.max_timeout_s", "must be greater than 0"));
        }
        if let (Some(default_timeout_s), Some(max_timeout_s)) =
            (limits.default_timeout_s, limits.max_timeout_s)
            && default_timeout_s > max_timeout_s
        {
            return Err(invalid(
                "limits.default_timeout_s",
                format!(
                    "default_timeout_s ({default_timeout_s}) exceeds max_timeout_s ({max_timeout_s})"
                ),
            ));
        }
    }

    Ok(())
}

pub(crate) fn validate_endpoint(
    name: &str,
    endpoint: &EndpointConfig,
) -> Result<EndpointLocality, ConfigError> {
    let prefix = format!("endpoint.{name}");
    let locality = validate_base_url(&format!("{prefix}.base_url"), &endpoint.base_url)?;

    if let Some(key_env) = &endpoint.key_env
        && !key_env.is_empty()
        && !is_valid_env_var_name(key_env)
    {
        return Err(invalid(
            format!("{prefix}.key_env"),
            "must be a valid environment variable name ([A-Za-z_][A-Za-z0-9_]*)",
        ));
    }

    if endpoint.model.trim().is_empty() || endpoint.model.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(invalid(
            format!("{prefix}.model"),
            "model must be non-empty and contain no control characters",
        ));
    }

    if endpoint.window == 0 {
        return Err(invalid(
            format!("{prefix}.window"),
            "window must be greater than 0",
        ));
    }

    let mut seen_headers = HashSet::with_capacity(endpoint.headers.len());
    for (hdr_name, hdr_val) in &endpoint.headers {
        if !is_valid_header_name(hdr_name) {
            return Err(invalid(
                format!("{prefix}.headers.{hdr_name}"),
                "invalid HTTP header name",
            ));
        }
        let lower = hdr_name.to_ascii_lowercase();
        if FORBIDDEN_TRANSPORT_HEADERS.contains(&lower.as_str()) {
            return Err(invalid(
                format!("{prefix}.headers.{hdr_name}"),
                "transport-managed HTTP header is not allowed in endpoint config",
            ));
        }
        if !seen_headers.insert(lower) {
            return Err(invalid(
                format!("{prefix}.headers.{hdr_name}"),
                "duplicate HTTP header name (case-insensitive)",
            ));
        }
        if !is_valid_header_value(hdr_val) {
            return Err(invalid(
                format!("{prefix}.headers.{hdr_name}"),
                "header value must not contain CR, LF, NUL, or control characters",
            ));
        }
    }

    for key in endpoint.extra.keys() {
        if key.is_empty() {
            return Err(invalid(
                format!("{prefix}.extra"),
                "extra parameter key must not be empty",
            ));
        }
    }

    if let Some(price) = endpoint.price {
        validate_price(&format!("{prefix}.price"), price)?;
    }

    Ok(locality)
}

pub(crate) fn validate_base_url(
    field: &str,
    base_url: &str,
) -> Result<EndpointLocality, ConfigError> {
    if base_url.is_empty() || base_url != base_url.trim() {
        return Err(invalid(
            field,
            "base_url must be non-empty with no leading or trailing whitespace",
        ));
    }
    if base_url.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(invalid(
            field,
            "base_url must not contain control characters",
        ));
    }
    if base_url.contains('\\') {
        return Err(invalid(field, "base_url must not contain backslashes"));
    }

    // Require strict `http://` or `https://` prefix before WHATWG URL parsing to prevent
    // scheme/authority differentials such as `http:host`, `http:/@host`, or `http:///@host`.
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
        return Err(invalid(
            field,
            "base_url must begin with http:// or https://",
        ));
    };

    if after_scheme.starts_with('/') {
        return Err(invalid(field, "base_url authority must not start with '/'"));
    }

    // Reject any raw `@` in the authority portion (e.g. `http://@localhost`) because
    // WHATWG URL parsing strips an empty username before exposing `username()`/`password()`.
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    if after_scheme[..authority_end].contains('@') {
        return Err(invalid(
            field,
            "base_url must not contain userinfo credentials",
        ));
    }

    let violation = Cell::new(None);
    let parsed = Url::options()
        .syntax_violation_callback(Some(&|v| {
            if violation.get().is_none() {
                violation.set(Some(v));
            }
        }))
        .parse(base_url)
        .map_err(|err| invalid(field, format!("invalid URL: {err}")))?;

    if let Some(v) = violation.get() {
        return Err(invalid(
            field,
            format!("base_url has URL syntax violation: {v}"),
        ));
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(invalid(field, "base_url scheme must be http or https"));
    }
    if parsed.cannot_be_a_base() {
        return Err(invalid(
            field,
            "base_url must be a hierarchical HTTP(S) URL",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid(
            field,
            "base_url must not contain userinfo credentials",
        ));
    }
    if parsed.fragment().is_some() {
        return Err(invalid(field, "base_url must not contain a URL fragment"));
    }

    let Some(host) = parsed.host() else {
        return Err(invalid(field, "base_url must include a host"));
    };

    Ok(classify_host(&host))
}

fn classify_host(host: &Host<&str>) -> EndpointLocality {
    let is_local = match host {
        Host::Domain(domain) => {
            domain.eq_ignore_ascii_case("localhost") || domain.eq_ignore_ascii_case("localhost.")
        }
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    };
    if is_local {
        EndpointLocality::Local
    } else {
        EndpointLocality::Remote
    }
}

fn validate_tui(tui: TuiConfig) -> Result<(), ConfigError> {
    if tui.max_prose_width < 20 {
        return Err(invalid("tui.max_prose_width", "must be at least 20"));
    }
    Ok(())
}

fn validate_limits(limits: &LimitsConfig) -> Result<(), ConfigError> {
    if limits.turns == 0 {
        return Err(invalid("limits.turns", "must be greater than 0"));
    }
    if !limits.cost.is_finite() || limits.cost <= 0.0 {
        return Err(invalid("limits.cost", "must be finite and greater than 0"));
    }
    if let Some(window) = limits.window
        && window == 0
    {
        return Err(invalid("limits.window", "must be greater than 0"));
    }
    if limits.default_timeout_s == 0 {
        return Err(invalid(
            "limits.default_timeout_s",
            "must be greater than 0",
        ));
    }
    if limits.max_timeout_s == 0 {
        return Err(invalid("limits.max_timeout_s", "must be greater than 0"));
    }
    if limits.default_timeout_s > limits.max_timeout_s {
        return Err(invalid(
            "limits.default_timeout_s",
            format!(
                "default_timeout_s ({}) exceeds max_timeout_s ({})",
                limits.default_timeout_s, limits.max_timeout_s
            ),
        ));
    }
    Ok(())
}

fn validate_price(prefix: &str, price: PriceConfig) -> Result<(), ConfigError> {
    for (name, val) in [
        ("input", price.input),
        ("cached", price.cached),
        ("cache_write", price.cache_write),
        ("output", price.output),
    ] {
        if !val.is_finite() || val.is_sign_negative() {
            return Err(invalid(
                format!("{prefix}.{name}"),
                "price must be finite and non-negative",
            ));
        }
    }
    Ok(())
}

fn validate_approval_rules(rules: &ApprovalRules) -> Result<(), ConfigError> {
    for (bucket, entries) in [
        ("approval.allow", &rules.allow),
        ("approval.ask", &rules.ask),
        ("approval.deny", &rules.deny),
    ] {
        for (idx, pattern) in entries.iter().enumerate() {
            if pattern.is_empty() || pattern.as_bytes().contains(&0) {
                return Err(invalid(
                    format!("{bucket}[{idx}]"),
                    "rule pattern must be non-empty and contain no NUL bytes",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn is_valid_endpoint_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn is_valid_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn is_valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
}

fn invalid(field: impl Into<String>, reason: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        field: field.into(),
        reason: reason.into(),
    }
}
