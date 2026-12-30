/*!
 * Unit tests for pure HTTP/provider utilities: URL joining and origin/userinfo
 * guards, pre-flight window checks, `Content-Type` checks, `Retry-After`
 * parsing, retry backoff, header merging, secret redaction, error summaries,
 * cost calculation, credential-safe `Debug`, and `Format::portable`.
 */
use super::*;
use crate::{Decoder, Endpoint, Failure, Format, Http, compute_cost};
use http::{HeaderMap, HeaderValue, header::CONTENT_TYPE, header::RETRY_AFTER};
use kalita_core::{Call, Fault, Json, Price, Reply, RunStatus, Usage, Wire, ports::Request};
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

struct DummyFormat;

impl Wire for DummyFormat {
    fn result(&self, _call: &Call, _status: RunStatus, text: &str) -> Json {
        json!({ "role": "tool", "content": text })
    }

    fn note(&self, text: &str) -> Json {
        json!({ "role": "user", "content": text })
    }
}

struct DummyDecoder;

impl Decoder for DummyDecoder {
    fn event(&mut self, _event: Option<&str>, _data: &str) -> Result<Option<String>, Failure> {
        Ok(None)
    }

    fn finish(self: Box<Self>) -> Result<Reply, Failure> {
        Err(Failure::Fault(Fault::Fatal("unused".to_owned())))
    }
}

impl Format for DummyFormat {
    fn name(&self) -> &'static str {
        "dummy"
    }

    fn user(&self, text: &str) -> Json {
        json!({ "role": "user", "content": text })
    }

    fn http(&self, _endpoint: &Endpoint, _key: Option<&str>, _request: &Request<'_>) -> Http {
        Http {
            path: "/messages".to_owned(),
            headers: Vec::new(),
            body: json!({}),
        }
    }

    fn decoder(&self) -> Box<dyn Decoder> {
        Box::new(DummyDecoder)
    }

    fn failure(&self, _status: u16, body: &str) -> Failure {
        Failure::Fault(Fault::Fatal(body.to_owned()))
    }

    fn portable(&self, context: &[Json]) -> Vec<Json> {
        context
            .iter()
            .filter(|item| item.get("server_only").is_none())
            .cloned()
            .collect()
    }
}

#[test]
fn joins_relative_paths_and_merges_queries_without_double_slashes() {
    assert_eq!(
        join_url("http://127.0.0.1:8080/v1", "/messages")
            .unwrap()
            .to_string(),
        "http://127.0.0.1:8080/v1/messages"
    );
    assert_eq!(
        join_url("http://127.0.0.1:8080/v1/", "messages")
            .unwrap()
            .to_string(),
        "http://127.0.0.1:8080/v1/messages"
    );
    assert_eq!(
        join_url("http://127.0.0.1:8080/v1/", "/messages")
            .unwrap()
            .to_string(),
        "http://127.0.0.1:8080/v1/messages"
    );
    assert_eq!(
        join_url("https://api.example.com", "/v1/responses")
            .unwrap()
            .to_string(),
        "https://api.example.com/v1/responses"
    );
    assert_eq!(
        join_url("https://api.example.com/v1", "")
            .unwrap()
            .to_string(),
        "https://api.example.com/v1"
    );
    assert_eq!(
        join_url(
            "https://api.example.com/v1?api-version=2025",
            "/chat?stream=true"
        )
        .unwrap()
        .to_string(),
        "https://api.example.com/v1/chat?api-version=2025&stream=true"
    );
}

#[test]
fn rejects_url_userinfo_scheme_authority_and_traversal_injection() {
    let bad_paths = [
        "https://evil.example/v1/messages",
        "//evil.example/v1/messages",
        "/\\evil.example/messages",
        "/../secret",
        "../secret",
        "/.",
        "/v1/./messages",
        "/v1/%2e%2e/secret",
        "/v1/%2E%2E/secret",
        "/v1/%2fsecret",
        "/messages#frag",
        "/messages\r\nX-Injected: 1",
    ];
    for path in bad_paths {
        assert!(
            join_url("https://api.example.com/v1", path).is_err(),
            "expected path '{path}' to be rejected"
        );
    }

    let err = join_url(
        "https://alice:top-secret-pw@api.example.com/v1",
        "/messages",
    )
    .unwrap_err();
    let Fault::Fatal(msg) = err else {
        panic!("expected fatal userinfo error");
    };
    assert!(msg.contains("userinfo"));
    assert!(!msg.contains("top-secret-pw"));
    assert!(!msg.contains("alice"));

    let bad_bases = [
        "file:///etc/passwd",
        "not-a-url",
        " https://api.example.com/v1",
        "https://api.example.com/v1 ",
        "https://api.example.com/v1\n",
        "https://evil.com\\@good.com",
        "http://@api.example.com",
        "http:///api.example.com",
        "http:/api.example.com",
        "https://api.example.com#frag",
        "привет",
        "http:/é",
        "https:/é",
    ];
    for base in bad_bases {
        assert!(
            join_url(base, "/messages").is_err(),
            "expected base_url '{base}' to be rejected"
        );
    }
}

#[test]
fn preflight_window_catches_overflow_and_zero_window() {
    assert_eq!(check_preflight_window(0, 0), Err(Fault::Overflow));
    assert_eq!(
        check_preflight_window((100 * PREFLIGHT_BYTES_PER_TOKEN) as usize, 100),
        Ok(())
    );
    assert_eq!(
        check_preflight_window((100 * PREFLIGHT_BYTES_PER_TOKEN + 3) as usize, 100),
        Ok(())
    );
    assert_eq!(
        check_preflight_window((101 * PREFLIGHT_BYTES_PER_TOKEN) as usize, 100),
        Err(Fault::Overflow)
    );
}

#[test]
fn parses_retry_after_seconds_and_http_date() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    let mut secs = HeaderMap::new();
    secs.insert(RETRY_AFTER, HeaderValue::from_static(" 42 "));
    assert_eq!(parse_retry_after(&secs, now), Some(Duration::from_secs(42)));

    let future = now + Duration::from_secs(90);
    let mut date_hdr = HeaderMap::new();
    date_hdr.insert(
        RETRY_AFTER,
        HeaderValue::from_str(&httpdate::fmt_http_date(future)).unwrap(),
    );
    assert_eq!(
        parse_retry_after(&date_hdr, now),
        Some(Duration::from_secs(90))
    );

    let past = now - Duration::from_secs(30);
    let mut past_hdr = HeaderMap::new();
    past_hdr.insert(
        RETRY_AFTER,
        HeaderValue::from_str(&httpdate::fmt_http_date(past)).unwrap(),
    );
    assert_eq!(parse_retry_after(&past_hdr, now), Some(Duration::ZERO));

    let mut bogus = HeaderMap::new();
    bogus.insert(RETRY_AFTER, HeaderValue::from_static("not-a-delay"));
    assert_eq!(parse_retry_after(&bogus, now), None);
}

#[test]
fn retry_delay_prioritizes_format_then_header_then_backoff_capped() {
    let base = Duration::from_millis(200);
    let max = Duration::from_secs(5);
    assert_eq!(
        compute_retry_delay(Some(350), Some(Duration::from_secs(2)), 0, base, max),
        Duration::from_millis(350)
    );
    assert_eq!(
        compute_retry_delay(None, Some(Duration::from_secs(2)), 0, base, max),
        Duration::from_secs(2)
    );
    assert_eq!(
        compute_retry_delay(None, None, 0, base, max),
        Duration::from_millis(200)
    );
    assert_eq!(
        compute_retry_delay(None, None, 2, base, max),
        Duration::from_millis(800)
    );
    assert_eq!(compute_retry_delay(None, None, 100, base, max), max);
    assert_eq!(compute_retry_delay(Some(60_000), None, 0, base, max), max);
}

#[test]
fn merges_headers_preserves_caller_ct_and_rejects_bad_or_forbidden_headers() {
    let headers = build_headers(
        &[
            ("x-custom".to_owned(), "from-endpoint".to_owned()),
            ("x-override".to_owned(), "old".to_owned()),
            (
                "content-type".to_owned(),
                "application/vnd.custom+json".to_owned(),
            ),
            (
                "accept".to_owned(),
                "text/event-stream; version=1".to_owned(),
            ),
        ],
        &[("x-override".to_owned(), "new".to_owned())],
    )
    .unwrap();
    assert_eq!(headers.get("x-custom").unwrap(), "from-endpoint");
    assert_eq!(headers.get("x-override").unwrap(), "new");
    assert_eq!(
        headers.get("content-type").unwrap(),
        "application/vnd.custom+json"
    );
    assert_eq!(
        headers.get("accept").unwrap(),
        "text/event-stream; version=1"
    );

    let defaults = build_headers(&[], &[]).unwrap();
    assert_eq!(defaults.get("content-type").unwrap(), "application/json");
    assert_eq!(defaults.get("accept").unwrap(), "text/event-stream");

    let secret_val = "sk-top-secret\r\nEvil: 1";
    let err =
        build_headers(&[], &[("authorization".to_owned(), secret_val.to_owned())]).unwrap_err();
    let Fault::Fatal(msg) = err else {
        panic!("expected fatal header error");
    };
    assert!(msg.contains("authorization"));
    assert!(!msg.contains("sk-top-secret"));

    assert!(build_headers(&[("bad header name".to_owned(), "v".to_owned())], &[]).is_err());
    let non_ascii = "sk-неascii-secret";
    let err_na = build_headers(&[], &[("x-api-key".to_owned(), non_ascii.to_owned())]).unwrap_err();
    let Fault::Fatal(msg_na) = err_na else {
        panic!("expected fatal non-ASCII header value error");
    };
    assert!(msg_na.contains("x-api-key"));
    assert!(!msg_na.contains("неascii"));
    for forbidden in ["Host", "Transfer-Encoding", "Keep-Alive", "Trailer"] {
        assert!(
            build_headers(&[(forbidden.to_owned(), "v".to_owned())], &[]).is_err(),
            "expected forbidden header '{forbidden}' to be rejected"
        );
    }
}

#[test]
fn verifies_event_stream_content_type_case_insensitively() {
    let mut hdrs = HeaderMap::new();
    assert!(!is_event_stream_content_type(&hdrs));
    assert_eq!(content_type_label(&hdrs), "<missing>");

    hdrs.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    assert!(is_event_stream_content_type(&hdrs));

    hdrs.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("TEXT/EVENT-STREAM ; charset=utf-8"),
    );
    assert!(is_event_stream_content_type(&hdrs));

    hdrs.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    assert!(!is_event_stream_content_type(&hdrs));
}

#[test]
fn redacts_raw_percent_encoded_and_sensitive_header_secrets_and_debug_views() {
    let secrets = collect_secrets(
        Some("sk+a/b=c"),
        &[
            ("Authorization".to_owned(), "Bearer tok-xyz-999".to_owned()),
            ("Cookie".to_owned(), "sid=cookie-secret-42".to_owned()),
            ("x-custom-auth".to_owned(), "auth-val-11".to_owned()),
            ("x-user-password".to_owned(), "pass-val-22".to_owned()),
            ("x-credential".to_owned(), "cred-val-33".to_owned()),
            ("x-short-key".to_owned(), "abc".to_owned()),
            ("x-normal".to_owned(), "public-val".to_owned()),
        ],
        &[],
    );
    let msg = "raw=sk+a/b=c upper=sk%2Ba%2Fb%3Dc lower=sk%2ba%2fb%3dc hdr=tok-xyz-999 c=cookie-secret-42 a=auth-val-11 p=pass-val-22 cr=cred-val-33 pub=public-val";
    let redacted = redact_secrets(msg, &secrets);
    for leaked in [
        "sk+a/b=c",
        "sk%2Ba%2Fb%3Dc",
        "sk%2ba%2fb%3dc",
        "tok-xyz-999",
        "cookie-secret-42",
        "auth-val-11",
        "pass-val-22",
        "cred-val-33",
    ] {
        assert!(!redacted.contains(leaked), "leaked {leaked} in {redacted}");
    }
    assert!(redacted.contains("pub=public-val"));

    assert_eq!(
        redact_fault(Fault::Rejected("bad tok-xyz-999".to_owned()), &secrets),
        Fault::Rejected("bad [REDACTED]".to_owned())
    );
    assert_eq!(redact_fault(Fault::Overflow, &secrets), Fault::Overflow);

    let endpoint = Endpoint {
        format: Arc::new(DummyFormat),
        base_url: "https://user:pass-secret@api.example.com/v1?api_key=q-secret".to_owned(),
        model: "m".to_owned(),
        key_env: Some(String::new()),
        window: 1000,
        headers: vec![("x-proxy-token".to_owned(), "super-secret-token".to_owned())],
        extra: json!({}),
        price: None,
        cache_ttl_s: 300,
    };
    assert_eq!(endpoint.effective_key_env(), None);
    let ep_dbg = format!("{endpoint:?}");
    assert!(ep_dbg.contains("x-proxy-token"));
    assert!(!ep_dbg.contains("super-secret-token"));
    assert!(!ep_dbg.contains("pass-secret"));
    assert!(!ep_dbg.contains("q-secret"));

    let http = Http {
        path: "/models/x#frag-secret?key=query-secret".to_owned(),
        headers: vec![("x-api-key".to_owned(), "hdr-secret".to_owned())],
        body: json!({}),
    };
    let http_dbg = format!("{http:?}");
    assert!(http_dbg.contains("/models/x"));
    assert!(http_dbg.contains("x-api-key"));
    assert!(!http_dbg.contains("frag-secret"));
    assert!(!http_dbg.contains("query-secret"));
    assert!(!http_dbg.contains("hdr-secret"));
}

#[test]
fn summarizes_empty_multiline_and_multibyte_utf8_error_bodies() {
    assert_eq!(summarize_error("   \r\n  "), "empty response body");
    assert_eq!(
        summarize_error("line1\r\nline2\nline3"),
        "line1  line2 line3"
    );

    let long_utf8 = "ж".repeat(300);
    let summary = summarize_error(&long_utf8);
    assert_eq!(summary.chars().count(), 240);
    assert!(summary.chars().all(|c| c == 'ж'));
}

#[test]
fn computes_cost_safely_and_rejects_negative_zero_and_non_finite_prices() {
    let price = Price {
        input: 3.0,
        cached: 0.3,
        cache_write: 3.75,
        output: 15.0,
    };
    let usage = Usage {
        context: 1000,
        input: 1000,
        cached: 600,
        cache_write: 200,
        output: 500,
        cost: None,
    };
    let expected = (200.0 * 3.0 + 600.0 * 0.3 + 200.0 * 3.75 + 500.0 * 15.0) / 1_000_000.0;
    assert!((compute_cost(&usage, &price).unwrap() - expected).abs() < 1e-12);

    // cached + cache_write > input saturates uncached input at 0 without underflow.
    let oversubscribed = Usage {
        input: 100,
        cached: 80,
        cache_write: 50,
        output: 0,
        ..Usage::default()
    };
    let expected_over = (80.0 * 0.3 + 50.0 * 3.75) / 1_000_000.0;
    assert!((compute_cost(&oversubscribed, &price).unwrap() - expected_over).abs() < 1e-12);

    // Zero usage yields positive 0.0.
    let zero_cost = compute_cost(&Usage::default(), &price).unwrap();
    assert_eq!(zero_cost, 0.0);
    assert!(!zero_cost.is_sign_negative());

    // NaN, Inf, -0.0, and negative prices fail closed to None.
    for bad in [
        Price {
            input: f64::NAN,
            ..price
        },
        Price {
            cached: f64::INFINITY,
            ..price
        },
        Price {
            cache_write: -0.0,
            ..price
        },
        Price {
            output: -1.0,
            ..price
        },
    ] {
        assert_eq!(compute_cost(&usage, &bad), None);
    }
}

#[test]
fn format_portable_strips_provider_specific_items() {
    let fmt = DummyFormat;
    let context = vec![
        json!({ "role": "user", "content": "hi" }),
        json!({ "role": "assistant", "server_only": true }),
    ];
    assert_eq!(
        fmt.portable(&context),
        vec![json!({ "role": "user", "content": "hi" })]
    );
}
