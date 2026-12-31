/*!
 * Regression tests for strict URL parsing (WHATWG/RFC-3986 differentials),
 * TOML `extra` float/datetime handling, negative-zero prices, ASCII HTTP
 * header values, user config defaults, and path-annotated config load errors.
 */
use kalita_host::{
    ApprovalMode, ConfigError, DEFAULT_CACHE_TTL_SECS, EndpointConfig, FormatKind, TuiConfig,
    UnloadMode, classify_endpoint_url, load_project_config, load_user_config, parse_user_config,
    resolve_config,
};
use std::{collections::BTreeMap, fs, io};
use tempfile::tempdir;

const BASE_EP: &str = r#"
[endpoint.ep]
format = "chat"
base_url = "https://api.example.com/v1"
model = "m"
window = 8192
"#;

#[test]
fn url_validation_rejects_whatwg_differentials_backslashes_and_ipv6_zone_ids() {
    let tricky_urls = [
        "http:///@localhost:8080",
        "http:/@localhost:8080",
        "http:@localhost:8080",
        r"http:\\@localhost:8080",
        "http:localhost:11434",
        r"http://localhost\foo",
        "https:////example.com/v1",
        "http://[::1%25lo0]:8080",
        "http://[::1%lo0]:8080",
        "http:///localhost:8080",
        "HTTP:///@127.0.0.1:8080",
        // Multi-byte UTF-8 straddling byte indices 7 and 8 must return Invalid, never panic.
        "привет",
        "http:/é",
        "https:/é",
        "aaaaaa🔥",
    ];
    for url in tricky_urls {
        assert!(
            matches!(classify_endpoint_url(url), Err(ConfigError::Invalid { .. })),
            "expected URL differential {url:?} to be rejected"
        );
    }
}

#[test]
fn endpoint_extra_rejects_non_finite_floats_and_toml_datetimes() {
    let bad_extras = [
        "x = nan\n",
        "x = inf\n",
        "x = -inf\n",
        "nested = [1.0, nan]\n",
        "nested = { a = inf }\n",
        "when = 2026-01-01T00:00:00Z\n",
        "day = 2026-01-01\n",
        "nested = { ts = 2026-01-01T12:30:00Z }\n",
        "arr = [2026-01-01]\n",
    ];
    for extra_body in bad_extras {
        let doc = format!("{BASE_EP}[endpoint.ep.extra]\n{extra_body}");
        assert!(
            matches!(parse_user_config(&doc), Err(ConfigError::Parse { .. })),
            "expected extra TOML to be rejected:\n{extra_body}"
        );
    }

    // Empty extra key is rejected by semantic validation.
    let empty_key = format!("{BASE_EP}[endpoint.ep.extra]\n\"\" = 1\n");
    assert!(matches!(
        parse_user_config(&empty_key),
        Err(ConfigError::Invalid { .. })
    ));
}

#[test]
fn price_rejects_negative_zero_and_headers_reject_non_ascii_and_c1() {
    for (idx, field) in ["input", "cached", "cache_write", "output"]
        .iter()
        .enumerate()
    {
        let mut vals = ["0.0"; 4];
        vals[idx] = "-0.0";
        let doc = format!(
            "{BASE_EP}[endpoint.ep.price]\ninput = {}\ncached = {}\ncache_write = {}\noutput = {}\n",
            vals[0], vals[1], vals[2], vals[3],
        );
        assert!(
            matches!(parse_user_config(&doc), Err(ConfigError::Invalid { .. })),
            "expected -0.0 in price.{field} to be rejected"
        );
    }

    // Positive +0.0 prices are allowed (e.g. free local models).
    let zero_price = format!(
        "{BASE_EP}[endpoint.ep.price]\ninput = 0.0\ncached = 0.0\ncache_write = 0.0\noutput = 0.0\n"
    );
    assert!(parse_user_config(&zero_price).is_ok());

    // Non-ASCII and C1 control bytes in HTTP header values are rejected.
    for bad_hdr in [
        "\"val\\u0085nel\"",
        "\"val\\u009bcsi\"",
        "\"val\\u007fdel\"",
        "\"val\\u00e9\"",
    ] {
        let doc = format!("{BASE_EP}[endpoint.ep.headers]\nX-Test = {bad_hdr}\n");
        assert!(
            matches!(parse_user_config(&doc), Err(ConfigError::Invalid { .. })),
            "expected header value {bad_hdr} to be rejected"
        );
    }

    // All 9 transport-managed headers are rejected case-insensitively.
    for forbidden in [
        "connection",
        "Connection",
        "content-length",
        "Content-Length",
        "host",
        "HOST",
        "keep-alive",
        "Keep-Alive",
        "proxy-connection",
        "Proxy-Connection",
        "te",
        "TE",
        "trailer",
        "Trailer",
        "transfer-encoding",
        "Transfer-Encoding",
        "upgrade",
        "Upgrade",
    ] {
        let doc = format!("{BASE_EP}[endpoint.ep.headers]\n{forbidden} = \"value\"\n");
        assert!(
            matches!(parse_user_config(&doc), Err(ConfigError::Invalid { .. })),
            "expected transport-managed header {forbidden:?} to be rejected"
        );
    }

    // Case-insensitive duplicate header keys are rejected.
    for dup in [
        "Authorization = \"Bearer a\"\nauthorization = \"Bearer b\"\n",
        "X-Custom = \"1\"\nx-custom = \"2\"\n",
    ] {
        let doc = format!("{BASE_EP}[endpoint.ep.headers]\n{dup}");
        assert!(
            matches!(parse_user_config(&doc), Err(ConfigError::Invalid { .. })),
            "expected duplicate case-insensitive headers to be rejected:\n{dup}"
        );
    }
}

#[test]
fn endpoint_config_debug_redacts_header_values_and_url_credentials() {
    let raw = r#"
default_endpoint = "ep"
[endpoint.ep]
format = "anthropic"
base_url = "https://api.example.com/v1?api_key=query-secret"
key_env = "ANTHROPIC_API_KEY"
model = "claude-sonnet-4-6"
window = 200000

[endpoint.ep.headers]
Authorization = "Bearer super-secret-header-token"
X-Api-Key = "another-secret-value"
"#;
    let user = parse_user_config(raw).expect("valid config");
    let resolved = resolve_config(&user, None, None).expect("resolved");

    for dbg in [
        format!("{:?}", user.endpoint["ep"]),
        format!("{user:?}"),
        format!("{resolved:?}"),
    ] {
        assert!(!dbg.contains("super-secret-header-token"));
        assert!(!dbg.contains("another-secret-value"));
        assert!(!dbg.contains("query-secret"));
        assert!(dbg.contains("Authorization"));
        assert!(dbg.contains("X-Api-Key"));
        assert!(dbg.contains("https://api.example.com/v1"));
    }

    // Programmatically constructed EndpointConfig with userinfo/fragment or invalid URL is sanitized.
    let mut headers = BTreeMap::new();
    headers.insert("X-Secret".to_owned(), "leak-me-not".to_owned());
    let ep_userinfo = EndpointConfig {
        format: FormatKind::Chat,
        base_url: "https://alice:hunter2@api.example.com/v1?tok=abc#frag".to_owned(),
        key_env: None,
        model: "m".to_owned(),
        window: 8192,
        headers,
        extra: BTreeMap::new(),
        price: None,
        cache_ttl_s: 300,
        unload: UnloadMode::Count,
    };
    let dbg_userinfo = format!("{ep_userinfo:?}");
    assert!(!dbg_userinfo.contains("alice"));
    assert!(!dbg_userinfo.contains("hunter2"));
    assert!(!dbg_userinfo.contains("tok=abc"));
    assert!(!dbg_userinfo.contains("frag"));
    assert!(!dbg_userinfo.contains("leak-me-not"));
    assert!(dbg_userinfo.contains("https://api.example.com/v1"));
    assert!(dbg_userinfo.contains("X-Secret"));

    let ep_invalid = EndpointConfig {
        base_url: "not a url secret-token".to_owned(),
        ..ep_userinfo
    };
    let dbg_invalid = format!("{ep_invalid:?}");
    assert!(dbg_invalid.contains("<invalid-url>"));
    assert!(!dbg_invalid.contains("secret-token"));
}

#[test]
fn empty_user_config_defaults_and_invalid_endpoint_names() {
    let empty = parse_user_config("").expect("empty user config is valid");
    assert_eq!(empty.mode, ApprovalMode::Auto);
    assert_eq!(empty.default_endpoint, None);
    assert!(empty.endpoint.is_empty());
    assert_eq!(empty.limits.turns, 50);
    assert!((empty.limits.cost - 10.0).abs() < f64::EPSILON);
    assert_eq!(empty.limits.window, None);
    assert_eq!(empty.limits.default_timeout_s, 120);
    assert_eq!(empty.limits.max_timeout_s, 600);

    // Minimal endpoint inherits `unload = Count` and `cache_ttl_s = DEFAULT_CACHE_TTL_SECS`.
    let minimal = parse_user_config(BASE_EP).expect("minimal endpoint");
    let ep = &minimal.endpoint["ep"];
    assert_eq!(ep.unload, UnloadMode::Count);
    assert_eq!(ep.cache_ttl_s, DEFAULT_CACHE_TTL_SECS);
    assert!(ep.headers.is_empty());
    assert!(ep.extra.is_empty());

    // Invalid endpoint names rejected.
    for bad_name in ["\"\"", "\"bad name\"", "\"a/b\"", "\"ep:1\""] {
        let doc = format!(
            "[endpoint.{bad_name}]\nformat = \"chat\"\nbase_url = \"http://localhost:8080\"\nmodel = \"m\"\nwindow = 1000\n"
        );
        assert!(
            matches!(parse_user_config(&doc), Err(ConfigError::Invalid { .. })),
            "expected invalid endpoint name {bad_name} to fail"
        );
    }
}

#[test]
fn config_loaders_report_missing_file_non_dir_parent_and_parse_paths() -> io::Result<()> {
    let dir = tempdir()?;

    // Existing parent directory, missing config.toml -> NotFound.
    let existing_dir = dir.path().join("kalita");
    fs::create_dir(&existing_dir)?;
    let missing_file = existing_dir.join("config.toml");
    assert!(matches!(
        load_user_config(&missing_file),
        Err(ConfigError::NotFound { ref path }) if path == &missing_file
    ));

    // Non-directory parent -> NotDirectory.
    let file_parent = dir.path().join("not_a_dir");
    fs::write(&file_parent, b"file")?;
    assert!(matches!(
        load_user_config(file_parent.join("config.toml")),
        Err(ConfigError::NotDirectory { ref path }) if path == &file_parent
    ));

    // TOML syntax error carries `path: Some(...)` for both user and project loaders.
    let broken_user = existing_dir.join("broken.toml");
    fs::write(&broken_user, "mode = [invalid\n")?;
    assert!(matches!(
        load_user_config(&broken_user),
        Err(ConfigError::Parse { path: Some(ref p), .. }) if p == &broken_user
    ));

    let proj = dir.path().join("proj");
    fs::create_dir_all(proj.join(".kalita"))?;
    let broken_proj = proj.join(".kalita/config.toml");
    fs::write(&broken_proj, "mode = [invalid\n")?;
    assert!(matches!(
        load_project_config(&proj),
        Err(ConfigError::Parse { path: Some(ref p), .. }) if p == &broken_proj
    ));
    Ok(())
}

#[test]
fn tui_config_defaults_resolution_validation_and_unknown_field_rejection() {
    let empty = parse_user_config("").expect("empty user config");
    assert_eq!(
        empty.tui,
        TuiConfig {
            mouse_capture: true,
            osc52: true,
            subtle_tint: false,
            max_prose_width: 100,
        }
    );

    let custom_doc = format!(
        "default_endpoint = \"ep\"\n{BASE_EP}\n[tui]\nmouse_capture = false\nosc52 = false\nsubtle_tint = true\nmax_prose_width = 20\n"
    );
    let custom = parse_user_config(&custom_doc).expect("valid custom [tui]");
    let resolved = resolve_config(&custom, None, None).expect("resolve custom [tui]");
    assert_eq!(
        resolved.tui(),
        TuiConfig {
            mouse_capture: false,
            osc52: false,
            subtle_tint: true,
            max_prose_width: 20,
        }
    );

    for bad_width in [0u16, 1, 19] {
        let doc = format!("{BASE_EP}\n[tui]\nmax_prose_width = {bad_width}\n");
        assert!(
            matches!(
                parse_user_config(&doc),
                Err(ConfigError::Invalid { ref field, .. }) if field == "tui.max_prose_width"
            ),
            "expected max_prose_width={bad_width} to be rejected"
        );
    }

    let unknown = format!("{BASE_EP}\n[tui]\neditor = \"vim\"\n");
    assert!(matches!(
        parse_user_config(&unknown),
        Err(ConfigError::Parse { .. })
    ));
}
