/*!
 * Shared blocking HTTP/SSE `Model` transport implementing pre-flight window
 * checks, bounded streaming SSE parsing, retry backoff with `Live::Reset`,
 * secret redaction, redirect refusal, full connect/TLS timeouts, and <= 200 ms
 * cooperative cancellation over a persistent pooled HTTP client.
 */
use crate::{
    contract::{Endpoint, Failure, compute_cost},
    http_util::{
        build_headers, check_preflight_window, collect_secrets, compute_retry_delay,
        content_type_label, format_error_chain, is_event_stream_content_type, join_url,
        parse_retry_after, redact_fault, redact_secrets, summarize_error,
    },
    sse::{DEFAULT_MAX_EVENT_BYTES, DEFAULT_MAX_LINE_BYTES, SseParser},
    stream::{
        AttemptOutcome, CancelWatch, TimeoutConnector, cancelled_fault, is_cancelled, race_cancel,
        read_bounded_body, sleep_cancellable, stream_sse_body,
    },
};
use bytes::Bytes;
use http::{HeaderMap, Method, Request as HttpRequest, Uri};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioTimer},
};
use kalita_core::{
    Fault, Reply,
    ports::{Cancel, Live, Model, Request},
};
use std::{
    error::Error,
    fmt, io,
    sync::Arc,
    time::{Duration, SystemTime},
};

const DEFAULT_MAX_RETRIES: u32 = 3;
const DEFAULT_BASE_BACKOFF: Duration = Duration::from_millis(500);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(30);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const DEFAULT_MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const DEFAULT_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);

type PooledClient = Client<TimeoutConnector<HttpsConnector<HttpConnector>>, Full<Bytes>>;

/// Injectable environment-variable resolver for API key lookup.
pub type KeyResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Error returned when initializing a [`Transport`].
#[derive(Debug)]
pub enum TransportError {
    /// Failed to initialize TLS root certificates from the host OS store.
    TlsInit(io::Error),
    /// Failed to initialize the internal HTTP async runtime.
    RuntimeInit(io::Error),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TlsInit(err) => write!(f, "failed to load native TLS root certificates: {err}"),
            Self::RuntimeInit(err) => write!(f, "failed to initialize HTTP runtime: {err}"),
        }
    }
}

impl Error for TransportError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TlsInit(err) | Self::RuntimeInit(err) => Some(err),
        }
    }
}

/// Retry, timeout, buffer-cap, and key-lookup settings for [`Transport`].
#[derive(Clone)]
pub struct TransportConfig {
    pub max_retries: u32,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub connect_timeout: Duration,
    pub error_body_timeout: Duration,
    pub max_line_bytes: usize,
    pub max_event_bytes: usize,
    pub max_error_body_bytes: usize,
    pub cancel_poll_interval: Duration,
    key_resolver: KeyResolver,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_MAX_RETRIES,
            base_backoff: DEFAULT_BASE_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            error_body_timeout: DEFAULT_ERROR_BODY_TIMEOUT,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_event_bytes: DEFAULT_MAX_EVENT_BYTES,
            max_error_body_bytes: DEFAULT_MAX_ERROR_BODY_BYTES,
            cancel_poll_interval: DEFAULT_CANCEL_POLL_INTERVAL,
            key_resolver: Arc::new(|name| std::env::var(name).ok()),
        }
    }
}

impl TransportConfig {
    /// Override the environment-variable lookup function used to resolve `Endpoint.key_env`.
    #[must_use]
    pub fn with_key_resolver(mut self, resolver: KeyResolver) -> Self {
        self.key_resolver = resolver;
        self
    }
}

impl fmt::Debug for TransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportConfig")
            .field("max_retries", &self.max_retries)
            .field("base_backoff", &self.base_backoff)
            .field("max_backoff", &self.max_backoff)
            .field("connect_timeout", &self.connect_timeout)
            .field("error_body_timeout", &self.error_body_timeout)
            .field("max_line_bytes", &self.max_line_bytes)
            .field("max_event_bytes", &self.max_event_bytes)
            .field("max_error_body_bytes", &self.max_error_body_bytes)
            .field("cancel_poll_interval", &self.cancel_poll_interval)
            .finish_non_exhaustive()
    }
}

/// Shared HTTP/SSE [`Model`] transport for any [`crate::Format`].
///
/// Redirects (`3xx`) are never followed so credentials cannot leak to third-party hosts.
pub struct Transport {
    endpoint: Endpoint,
    config: TransportConfig,
    client: Option<PooledClient>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Drop for Transport {
    fn drop(&mut self) {
        drop(self.client.take());
        if let Some(rt) = self.runtime.take() {
            // Avoid blocking drop on any cancelled background DNS resolution task.
            rt.shutdown_background();
        }
    }
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transport")
            .field("endpoint", &self.endpoint)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Transport {
    /// Build a [`Transport`] with default retry, timeout, and buffer-cap settings.
    pub fn new(endpoint: Endpoint) -> Result<Self, TransportError> {
        Self::with_config(endpoint, TransportConfig::default())
    }

    /// Build a [`Transport`] with explicit [`TransportConfig`].
    pub fn with_config(
        endpoint: Endpoint,
        config: TransportConfig,
    ) -> Result<Self, TransportError> {
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(config.connect_timeout));
        http.set_keepalive(Some(DEFAULT_TCP_KEEPALIVE));
        http.set_nodelay(true);

        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let https = HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(provider)
            .map_err(TransportError::TlsInit)?
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(http);

        let connector = TimeoutConnector::new(https, config.connect_timeout);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("kalita-http")
            .enable_io()
            .enable_time()
            .build()
            .map_err(TransportError::RuntimeInit)?;
        let client = Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .build(connector);

        Ok(Self {
            endpoint,
            config,
            client: Some(client),
            runtime: Some(runtime),
        })
    }

    /// Return the endpoint bound to this transport.
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    fn resolve_key(&self) -> Result<Option<String>, Fault> {
        let Some(env_name) = self.endpoint.effective_key_env() else {
            return Ok(None);
        };
        let value = (self.config.key_resolver)(env_name)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                Fault::Fatal(format!(
                    "missing or empty API key environment variable '{env_name}'"
                ))
            })?;
        Ok(Some(value))
    }
}

struct PreparedRequest {
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    secrets: Vec<String>,
}

impl Model for Transport {
    fn ask(&self, request: &Request, cancel: &Cancel, live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        if is_cancelled(cancel) {
            return Err(cancelled_fault());
        }

        let secret = self.resolve_key()?;
        let http_spec = self
            .endpoint
            .format
            .http(&self.endpoint, secret.as_deref(), request);
        let secrets = collect_secrets(
            secret.as_deref(),
            &self.endpoint.headers,
            &http_spec.headers,
        );

        let body_vec = serde_json::to_vec(&http_spec.body).map_err(|err| {
            redact_fault(
                Fault::Fatal(format!("failed to serialize request body: {err}")),
                &secrets,
            )
        })?;
        check_preflight_window(body_vec.len(), self.endpoint.window)?;

        let uri = join_url(&self.endpoint.base_url, &http_spec.path)
            .map_err(|f| redact_fault(f, &secrets))?;
        let headers = build_headers(&self.endpoint.headers, &http_spec.headers)
            .map_err(|f| redact_fault(f, &secrets))?;

        let prepared = PreparedRequest {
            uri,
            headers,
            body: Bytes::from(body_vec),
            secrets,
        };

        let (Some(runtime), Some(client)) = (self.runtime.as_ref(), self.client.as_ref()) else {
            return Err(Fault::Fatal("HTTP transport has shut down".to_owned()));
        };
        runtime.block_on(self.run_attempts(client, &prepared, cancel, live))
    }
}

impl Transport {
    async fn run_attempts(
        &self,
        client: &PooledClient,
        prepared: &PreparedRequest,
        cancel: &Cancel,
        live: &dyn Fn(Live),
    ) -> Result<Reply, Fault> {
        let watch = CancelWatch {
            cancel,
            poll_interval: self.config.cancel_poll_interval,
        };
        let mut need_reset = false;

        for attempt in 0..=self.config.max_retries {
            if watch.is_cancelled() {
                return Err(cancelled_fault());
            }
            if need_reset {
                live(Live::Reset);
                need_reset = false;
            }

            let outcome = self
                .run_single_attempt(client, prepared, watch, live, &mut need_reset)
                .await;

            match outcome {
                AttemptOutcome::Reply(mut reply) => {
                    reply.usage.cost = reply
                        .usage
                        .cost
                        .filter(|c| c.is_finite() && !c.is_sign_negative())
                        .map(|c| if c == 0.0 { 0.0 } else { c });
                    if reply.usage.cost.is_none()
                        && let Some(price) = self.endpoint.price.as_ref()
                    {
                        reply.usage.cost = compute_cost(&reply.usage, price);
                    }
                    return Ok(reply);
                }
                AttemptOutcome::Fault(fault) => return Err(redact_fault(fault, &prepared.secrets)),
                AttemptOutcome::Cancelled => return Err(cancelled_fault()),
                AttemptOutcome::Retry {
                    after_ms,
                    retry_after,
                    detail,
                } => {
                    if attempt >= self.config.max_retries {
                        let attempts = u64::from(attempt) + 1;
                        let msg = format!(
                            "provider request failed after {attempts} attempts: {}",
                            redact_secrets(&detail, &prepared.secrets)
                        );
                        return Err(Fault::Fatal(msg));
                    }
                    let delay = compute_retry_delay(
                        after_ms,
                        retry_after,
                        attempt,
                        self.config.base_backoff,
                        self.config.max_backoff,
                    );
                    if !sleep_cancellable(watch, delay).await {
                        return Err(cancelled_fault());
                    }
                }
            }
        }

        Err(Fault::Fatal(
            "provider request retries exhausted".to_owned(),
        ))
    }

    async fn run_single_attempt(
        &self,
        client: &PooledClient,
        prepared: &PreparedRequest,
        watch: CancelWatch<'_>,
        live: &dyn Fn(Live),
        need_reset: &mut bool,
    ) -> AttemptOutcome {
        let mut req_builder = HttpRequest::builder()
            .method(Method::POST)
            .uri(prepared.uri.clone());
        if let Some(headers) = req_builder.headers_mut() {
            *headers = prepared.headers.clone();
        }
        let Ok(http_req) = req_builder.body(Full::new(prepared.body.clone())) else {
            return AttemptOutcome::Fault(Fault::Fatal(
                "failed to construct HTTP request".to_owned(),
            ));
        };

        let Some(resp_result) = race_cancel(watch, client.request(http_req)).await else {
            return AttemptOutcome::Cancelled;
        };

        let resp = match resp_result {
            Ok(resp) => resp,
            Err(err) => {
                return AttemptOutcome::Retry {
                    after_ms: None,
                    retry_after: None,
                    detail: format!("transport error: {}", format_error_chain(&err)),
                };
            }
        };

        let status = resp.status();
        if !status.is_success() {
            return self
                .handle_error_response(status.as_u16(), resp, &prepared.secrets, watch)
                .await;
        }
        if !is_event_stream_content_type(resp.headers()) {
            return self
                .handle_unexpected_content_type(status.as_u16(), resp, &prepared.secrets, watch)
                .await;
        }

        let parser =
            SseParser::with_limits(self.config.max_line_bytes, self.config.max_event_bytes);
        stream_sse_body(
            resp.into_body(),
            self.endpoint.format.decoder(),
            parser,
            watch,
            live,
            need_reset,
        )
        .await
    }

    async fn handle_error_response(
        &self,
        status: u16,
        resp: http::Response<Incoming>,
        secrets: &[String],
        watch: CancelWatch<'_>,
    ) -> AttemptOutcome {
        let retry_after = parse_retry_after(resp.headers(), SystemTime::now());
        let Some(raw_body) = read_bounded_body(
            resp.into_body(),
            self.config.max_error_body_bytes,
            self.config.error_body_timeout,
            watch,
        )
        .await
        else {
            return AttemptOutcome::Cancelled;
        };
        let redacted_body = redact_secrets(&raw_body, secrets);
        match self.endpoint.format.failure(status, &redacted_body) {
            Failure::Fault(fault) => AttemptOutcome::Fault(redact_fault(fault, secrets)),
            Failure::Retry { after_ms } => AttemptOutcome::Retry {
                after_ms,
                retry_after,
                detail: format!("HTTP {status}: {}", summarize_error(&redacted_body)),
            },
        }
    }

    async fn handle_unexpected_content_type(
        &self,
        status: u16,
        resp: http::Response<Incoming>,
        secrets: &[String],
        watch: CancelWatch<'_>,
    ) -> AttemptOutcome {
        let ct = redact_secrets(&content_type_label(resp.headers()), secrets);
        let Some(raw_body) = read_bounded_body(
            resp.into_body(),
            self.config.max_error_body_bytes,
            self.config.error_body_timeout,
            watch,
        )
        .await
        else {
            return AttemptOutcome::Cancelled;
        };
        let redacted_body = redact_secrets(&raw_body, secrets);
        AttemptOutcome::Fault(Fault::Fatal(format!(
            "unexpected Content-Type '{ct}' for HTTP {status} SSE response: {}",
            summarize_error(&redacted_body)
        )))
    }
}
