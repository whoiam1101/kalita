/*!
 * Async HTTP response streaming, bounded error-body reading, full-handshake
 * connection timeout connector, and cooperative `Cancel` polling primitives.
 */
use crate::{
    contract::{Decoder, Failure},
    http_util::format_error_chain,
    sse::{SseFeedError, SseParser},
};
use http::Uri;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use kalita_core::{
    Fault, Reply,
    ports::{Cancel, Live},
};
use std::{
    error::Error,
    future::{Future, poll_fn},
    io,
    pin::{Pin, pin},
    sync::atomic::Ordering,
    task::{Context, Poll},
    time::Duration,
};
use tower_service::Service;

const MAX_CANCEL_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Result of a single HTTP request/stream attempt inside `Transport`.
pub(crate) enum AttemptOutcome {
    Reply(Reply),
    Retry {
        after_ms: Option<u64>,
        retry_after: Option<Duration>,
        detail: String,
    },
    Fault(Fault),
    Cancelled,
}

enum StreamEventStop {
    Cancelled,
    Failure(Failure),
}

/// Cooperative cancellation handle paired with its polling interval.
#[derive(Clone, Copy)]
pub(crate) struct CancelWatch<'a> {
    pub(crate) cancel: &'a Cancel,
    pub(crate) poll_interval: Duration,
}

impl CancelWatch<'_> {
    pub(crate) fn is_cancelled(self) -> bool {
        is_cancelled(self.cancel)
    }
}

pub(crate) fn is_cancelled(cancel: &Cancel) -> bool {
    cancel.load(Ordering::Acquire)
}

pub(crate) fn cancelled_fault() -> Fault {
    Fault::Fatal("request cancelled".to_owned())
}

/// Connector wrapper enforcing a single timeout across DNS resolution, TCP connect,
/// and TLS handshake without capping subsequent HTTP response TTFT.
#[derive(Clone)]
pub(crate) struct TimeoutConnector<C> {
    inner: C,
    timeout: Duration,
}

impl<C> TimeoutConnector<C> {
    pub(crate) fn new(inner: C, timeout: Duration) -> Self {
        Self { inner, timeout }
    }
}

impl<C> Service<Uri> for TimeoutConnector<C>
where
    C: Service<Uri>,
    C::Future: Send + 'static,
    C::Response: Send + 'static,
    C::Error: Into<Box<dyn Error + Send + Sync>>,
{
    type Response = C::Response;
    type Error = Box<dyn Error + Send + Sync>;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let fut = self.inner.call(dst);
        let timeout = self.timeout;
        Box::pin(async move {
            match tokio::time::timeout(timeout, fut).await {
                Ok(Ok(stream)) => Ok(stream),
                Ok(Err(err)) => Err(err.into()),
                Err(_) => Err(Box::new(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "connection handshake timed out after {} ms",
                        timeout.as_millis()
                    ),
                )) as Box<dyn Error + Send + Sync>),
            }
        })
    }
}

/// Stream an HTTP 2xx SSE body through `SseParser` and `Decoder` while observing `Cancel`.
pub(crate) async fn stream_sse_body(
    mut body: Incoming,
    mut decoder: Box<dyn Decoder>,
    mut parser: SseParser,
    watch: CancelWatch<'_>,
    live: &dyn Fn(Live),
    need_reset: &mut bool,
) -> AttemptOutcome {
    loop {
        let Some(frame_opt) = race_cancel(watch, body.frame()).await else {
            return AttemptOutcome::Cancelled;
        };
        let Some(frame_res) = frame_opt else {
            break;
        };
        let frame = match frame_res {
            Ok(frame) => frame,
            Err(err) => {
                return AttemptOutcome::Retry {
                    after_ms: None,
                    retry_after: None,
                    detail: format!("stream I/O error: {}", format_error_chain(&err)),
                };
            }
        };
        if let Ok(chunk) = frame.into_data()
            && let Some(outcome) = feed_chunk(
                &mut parser,
                &mut *decoder,
                &chunk,
                watch.cancel,
                live,
                need_reset,
            )
        {
            return outcome;
        }
    }

    // Per WHATWG HTML §9.2.6, discard any unterminated trailing line or event at EOF.
    parser.finish();
    if watch.is_cancelled() {
        return AttemptOutcome::Cancelled;
    }

    match decoder.finish() {
        Ok(reply) => AttemptOutcome::Reply(reply),
        Err(Failure::Fault(fault)) => AttemptOutcome::Fault(fault),
        Err(Failure::Retry { after_ms }) => AttemptOutcome::Retry {
            after_ms,
            retry_after: None,
            detail: "provider stream closed before completion".to_owned(),
        },
    }
}

/// Read at most `max_bytes` from an HTTP body within `timeout`, returning `None` on cancel.
pub(crate) async fn read_bounded_body(
    mut body: Incoming,
    max_bytes: usize,
    timeout: Duration,
    watch: CancelWatch<'_>,
) -> Option<String> {
    if watch.is_cancelled() {
        return None;
    }
    let deadline = tokio::time::Instant::now().checked_add(timeout);
    let mut buf = Vec::new();
    while buf.len() < max_bytes {
        let read_step = async {
            if let Some(until) = deadline {
                tokio::time::timeout_at(until, body.frame())
                    .await
                    .ok()
                    .flatten()
            } else {
                body.frame().await
            }
        };
        let frame_opt = race_cancel(watch, read_step).await?;
        let Some(frame_res) = frame_opt else {
            break;
        };
        let Ok(frame) = frame_res else {
            break;
        };
        if let Ok(chunk) = frame.into_data() {
            let remaining = max_bytes - buf.len();
            let take = chunk.len().min(remaining);
            buf.extend_from_slice(&chunk[..take]);
        }
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Poll `fut` to completion, checking `cancel` on every poll and at least once
/// per `watch.poll_interval` while `fut` is pending.
pub(crate) async fn race_cancel<F, T>(watch: CancelWatch<'_>, fut: F) -> Option<T>
where
    F: Future<Output = T>,
{
    let interval = watch
        .poll_interval
        .clamp(Duration::from_millis(1), MAX_CANCEL_POLL_INTERVAL);
    let mut fut = pin!(fut);
    let mut timer = pin!(tokio::time::sleep(interval));
    poll_fn(|cx| {
        if watch.is_cancelled() {
            return Poll::Ready(None);
        }
        if let Poll::Ready(val) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(val));
        }
        // Loop until `timer` returns Pending so a timer waker is always registered.
        while timer.as_mut().poll(cx).is_ready() {
            if watch.is_cancelled() {
                return Poll::Ready(None);
            }
            let Some(next) = tokio::time::Instant::now().checked_add(interval) else {
                return Poll::Ready(None);
            };
            timer.as_mut().reset(next);
        }
        Poll::Pending
    })
    .await
}

/// Sleep for `duration` while waking early if `cancel` flips to `true`.
pub(crate) async fn sleep_cancellable(watch: CancelWatch<'_>, duration: Duration) -> bool {
    if duration.is_zero() {
        return !watch.is_cancelled();
    }
    race_cancel(watch, tokio::time::sleep(duration))
        .await
        .is_some()
}

fn feed_chunk(
    parser: &mut SseParser,
    decoder: &mut dyn Decoder,
    chunk: &[u8],
    cancel: &Cancel,
    live: &dyn Fn(Live),
    need_reset: &mut bool,
) -> Option<AttemptOutcome> {
    let mut on_event = |event: Option<&str>, data: &str| -> Result<(), StreamEventStop> {
        if is_cancelled(cancel) {
            return Err(StreamEventStop::Cancelled);
        }
        match decoder.event(event, data) {
            Ok(Some(text)) => {
                *need_reset = true;
                live(Live::Text(text));
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(failure) => Err(StreamEventStop::Failure(failure)),
        }
    };
    parser.feed(chunk, &mut on_event).err().map(map_feed_error)
}

fn map_feed_error(err: SseFeedError<StreamEventStop>) -> AttemptOutcome {
    match err {
        SseFeedError::Sse(sse_err) => AttemptOutcome::Fault(Fault::Fatal(sse_err.to_string())),
        SseFeedError::Callback(StreamEventStop::Cancelled) => AttemptOutcome::Cancelled,
        SseFeedError::Callback(StreamEventStop::Failure(Failure::Fault(fault))) => {
            AttemptOutcome::Fault(fault)
        }
        SseFeedError::Callback(StreamEventStop::Failure(Failure::Retry { after_ms })) => {
            AttemptOutcome::Retry {
                after_ms,
                retry_after: None,
                detail: "provider requested retry during stream".to_owned(),
            }
        }
    }
}
