/*!
 * Provider format contracts (`Format`, `Decoder`, `Endpoint`, `Http`, `Failure`)
 * and token cost calculation shared across all API adapters.
 */
use kalita_core::{Fault, Json, Price, Reply, Usage, Wire, ports::Request};
use std::{fmt, sync::Arc};
use url::Url;

/// Serialized HTTP request components returned by a [`Format`] implementation.
#[derive(Clone, PartialEq)]
pub struct Http {
    /// Relative API path joined onto [`Endpoint::base_url`] (e.g. `"/messages"`).
    pub path: String,
    /// Protocol headers produced by the format (e.g. auth, version, content type).
    pub headers: Vec<(String, String)>,
    /// JSON request payload sent as the HTTP POST body.
    pub body: Json,
}

impl fmt::Debug for Http {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Omit query strings, fragments, and header values so credentials never leak through Debug.
        let path_only = self
            .path
            .split_once(['?', '#'])
            .map_or(self.path.as_str(), |(p, _)| p);
        let header_names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("Http")
            .field("path", &path_only)
            .field("header_names", &header_names)
            .field("body", &self.body)
            .finish()
    }
}

/// Classification of an HTTP or streaming failure returned by a [`Format`] or [`Decoder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Transient failure that the transport should retry after an optional delay in milliseconds.
    Retry { after_ms: Option<u64> },
    /// Non-retryable fault forwarded directly to `kalita-core`.
    Fault(Fault),
}

/// Incremental Server-Sent Events decoder for one provider response stream.
pub trait Decoder: Send {
    /// Consume one SSE event (`event` name, if present, and `data` payload).
    ///
    /// Returns `Ok(Some(text))` to stream visible text via `Live::Text`, or `Ok(None)`
    /// for metadata / non-text events.
    fn event(&mut self, event: Option<&str>, data: &str) -> Result<Option<String>, Failure>;

    /// Finalize the stream at clean EOF and produce the complete [`Reply`].
    fn finish(self: Box<Self>) -> Result<Reply, Failure>;
}

/// Wire and HTTP/SSE protocol adapter for one model API family.
pub trait Format: Wire + Send + Sync {
    /// Build the relative path, headers, and JSON body for one model request.
    fn http(&self, endpoint: &Endpoint, key: Option<&str>, request: &Request<'_>) -> Http;

    /// Construct a fresh streaming decoder for a single HTTP attempt.
    fn decoder(&self) -> Box<dyn Decoder>;

    /// Classify a non-2xx HTTP response status and bounded body as retryable or fatal.
    fn failure(&self, status: u16, body: &str) -> Failure;

    /// Produce the cross-format JSON subset understood across API families by stripping
    /// provider- or account-specific items (such as signed reasoning blocks).
    fn portable(&self, context: &[Json]) -> Vec<Json>;
}

/// Runtime provider endpoint configuration consumed by [`crate::Transport`] and [`Format`].
#[derive(Clone)]
pub struct Endpoint {
    pub format: Arc<dyn Format>,
    pub base_url: String,
    pub model: String,
    /// Name of the environment variable holding the API key, or `None` / empty if unauthenticated.
    pub key_env: Option<String>,
    /// Context window ceiling in tokens used for pre-flight overflow checks.
    pub window: u64,
    /// Additional operator-configured HTTP headers.
    pub headers: Vec<(String, String)>,
    /// Provider-specific extra request parameters merged by the format.
    pub extra: Json,
    /// Token pricing in dollars per million tokens, or `None` when unknown.
    pub price: Option<Price>,
    /// Provider prompt-cache TTL in seconds.
    pub cache_ttl_s: u64,
}

impl Endpoint {
    /// Return the configured `key_env` name when present and non-empty.
    #[must_use]
    pub fn effective_key_env(&self) -> Option<&str> {
        self.key_env.as_deref().filter(|name| !name.is_empty())
    }
}

fn sanitize_url_for_debug(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return "<invalid-url>".to_owned();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.into()
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Omit userinfo/query from base_url and log header names only so credentials never leak.
        let safe_url = sanitize_url_for_debug(&self.base_url);
        let header_names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("Endpoint")
            .field("base_url", &safe_url)
            .field("model", &self.model)
            .field("key_env", &self.key_env)
            .field("window", &self.window)
            .field("header_names", &header_names)
            .field("extra", &self.extra)
            .field("price", &self.price)
            .field("cache_ttl_s", &self.cache_ttl_s)
            .finish_non_exhaustive()
    }
}

/// Compute request cost in USD from token [`Usage`] and per-million-token [`Price`].
///
/// Per [`kalita_core::Usage`], `usage.input` is total input tokens including both
/// `cached` and `cache_write`, so regular uncached input tokens are
/// `usage.input.saturating_sub(usage.cached.saturating_add(usage.cache_write))`.
/// Returns `None` if any price component or the resulting total is non-finite or
/// sign-negative (including `-0.0`).
#[must_use]
pub fn compute_cost(usage: &Usage, price: &Price) -> Option<f64> {
    let valid_price = [price.input, price.cached, price.cache_write, price.output]
        .into_iter()
        .all(|p| p.is_finite() && !p.is_sign_negative());
    if !valid_price {
        return None;
    }

    let cached_total = usage.cached.saturating_add(usage.cache_write);
    let uncached_input = usage.input.saturating_sub(cached_total);
    let micro_dollars = uncached_input as f64 * price.input
        + usage.cached as f64 * price.cached
        + usage.cache_write as f64 * price.cache_write
        + usage.output as f64 * price.output;
    let dollars = micro_dollars / 1_000_000.0;
    if !dollars.is_finite() || dollars.is_sign_negative() {
        return None;
    }
    Some(if dollars == 0.0 { 0.0 } else { dollars })
}
