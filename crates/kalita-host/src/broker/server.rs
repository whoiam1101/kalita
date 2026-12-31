/*!
 * Per-session Unix-socket broker server running on a dedicated single-threaded
 * `tokio` runtime: verifies peer UID + active `bash` PGID on every `accept()`,
 * enforces NDJSON framing limits and I/O timeouts, serializes handler calls,
 * and enforces read-only and per-call/per-session write quotas.
 */
use crate::{
    broker::{
        BrokerHandler,
        auth::authenticate_peer,
        protocol::{
            BrokerResponse, BrokerRpcError, DEFAULT_BROKER_IO_TIMEOUT, MAX_BROKER_MESSAGE_BYTES,
            decode_request_line, encode_response_line,
        },
        runtime_dir::{BrokerRuntimeDir, RuntimeDirConfig},
    },
    runner::ActivePgidTracker,
};
use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    future::{Future, poll_fn},
    io::{self, Write},
    os::unix::net as std_unix,
    path::Path,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    runtime::Builder as RuntimeBuilder,
    task::spawn_blocking,
    time::timeout,
};

/// Default maximum mutating RPC calls allowed within a single `bash` invocation.
pub const DEFAULT_MAX_WRITES_PER_CALL: usize = 16;

/// Default maximum mutating RPC calls allowed across an entire session.
pub const DEFAULT_MAX_WRITES_PER_SESSION: usize = 128;

const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const READ_CHUNK_BYTES: usize = 4096;
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(20);
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_millis(200);

/// Configuration for [`BrokerServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerConfig {
    pub read_only: bool,
    pub max_writes_per_call: usize,
    pub max_writes_per_session: usize,
    pub io_timeout: Duration,
    pub runtime_dir: RuntimeDirConfig,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        Self {
            read_only: false,
            max_writes_per_call: DEFAULT_MAX_WRITES_PER_CALL,
            max_writes_per_session: DEFAULT_MAX_WRITES_PER_SESSION,
            io_timeout: DEFAULT_BROKER_IO_TIMEOUT,
            runtime_dir: RuntimeDirConfig::default(),
        }
    }
}

/// Errors returned when starting [`BrokerServer`].
#[derive(Debug)]
pub enum BrokerError {
    /// Failed to create the runtime directory or bind/secure `broker.sock`.
    RuntimeDir(io::Error),
    /// Failed to initialize the broker's shutdown wakeup pipe or async runtime.
    RuntimeInit(io::Error),
    /// Failed to spawn the background broker server thread.
    ThreadSpawn(io::Error),
}

impl fmt::Display for BrokerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeDir(err) => write!(f, "failed to prepare broker runtime socket: {err}"),
            Self::RuntimeInit(err) => write!(f, "failed to initialize broker runtime: {err}"),
            Self::ThreadSpawn(err) => write!(f, "failed to spawn broker server thread: {err}"),
        }
    }
}

impl Error for BrokerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::RuntimeDir(err) | Self::RuntimeInit(err) | Self::ThreadSpawn(err) => Some(err),
        }
    }
}

#[cfg(test)]
pub(crate) struct TestDispatcher(SharedServer);

#[cfg(test)]
impl TestDispatcher {
    pub(crate) fn new(
        active_pgids: ActivePgidTracker,
        config: BrokerConfig,
        handler: Arc<dyn BrokerHandler>,
    ) -> Self {
        Self(SharedServer {
            active_pgids,
            config,
            handler,
            dispatch: Mutex::new(DispatchState::default()),
            in_flight: AtomicUsize::new(0),
        })
    }

    pub(crate) fn dispatch(&self, call_token: u64, line: &[u8]) -> BrokerResponse {
        self.0.dispatch_request(call_token, line)
    }

    pub(crate) fn has_call_entry(&self, call_token: u64) -> bool {
        self.0
            .dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .writes_by_call
            .contains_key(&call_token)
    }
}

#[derive(Default)]
struct DispatchState {
    writes_by_call: BTreeMap<u64, usize>,
    session_writes: usize,
}

struct SharedServer {
    active_pgids: ActivePgidTracker,
    config: BrokerConfig,
    handler: Arc<dyn BrokerHandler>,
    dispatch: Mutex<DispatchState>,
    in_flight: AtomicUsize,
}

impl SharedServer {
    fn dispatch_request(&self, call_token: u64, line: &[u8]) -> BrokerResponse {
        let req = match decode_request_line(line) {
            Ok(req) => req,
            Err(err) => return BrokerResponse::Err(err),
        };

        let mut state = self
            .dispatch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if self.handler.is_write_method(&req.method) {
            if self.config.read_only {
                return BrokerResponse::Err(BrokerRpcError::read_only(
                    "session broker is in read-only mode",
                ));
            }
            // Prune exited call tokens lazily without waiting on spawns so the
            // map stays bounded and recycled OS PGIDs never inherit old counts.
            if state.writes_by_call.len() > 1 || !state.writes_by_call.contains_key(&call_token) {
                state
                    .writes_by_call
                    .retain(|&tok, _| tok == call_token || self.active_pgids.has_token_now(tok));
            }
            let call_writes = state.writes_by_call.get(&call_token).copied().unwrap_or(0);
            if call_writes >= self.config.max_writes_per_call {
                return BrokerResponse::Err(BrokerRpcError::quota_exceeded(format!(
                    "per-call write quota exceeded ({call_writes}/{})",
                    self.config.max_writes_per_call
                )));
            }
            if state.session_writes >= self.config.max_writes_per_session {
                return BrokerResponse::Err(BrokerRpcError::quota_exceeded(format!(
                    "per-session write quota exceeded ({}/{})",
                    state.session_writes, self.config.max_writes_per_session
                )));
            }
            // Increment counters on dispatch before invoking the handler so
            // repeatedly failing write loops remain bounded by policy quotas.
            state
                .writes_by_call
                .insert(call_token, call_writes.saturating_add(1));
            state.session_writes = state.session_writes.saturating_add(1);
        }

        // Hold `state` across `handler.handle` so all handler executions are
        // strictly serialized with zero interleaving.
        let result = match self.handler.handle(req) {
            Ok(val) => BrokerResponse::Ok { result: val },
            Err(err) => BrokerResponse::Err(err),
        };
        drop(state);
        result
    }
}

struct InFlightGuard {
    shared: Arc<SharedServer>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.shared.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Running per-session authenticated Unix-socket broker.
///
/// Automatically signals shutdown, joins the broker thread, and removes
/// `broker.sock` and its runtime directories on [`shutdown`](Self::shutdown) or
/// `Drop`.
pub struct BrokerServer {
    shutdown_tx: Option<std_unix::UnixStream>,
    thread: Option<JoinHandle<()>>,
    runtime_dir: Option<BrokerRuntimeDir>,
    socket_path: std::path::PathBuf,
}

impl BrokerServer {
    /// Create the private runtime socket, start the single-threaded `tokio`
    /// broker loop on a dedicated background thread, and return a handle to the
    /// live server.
    pub fn start(
        active_pgids: ActivePgidTracker,
        config: BrokerConfig,
        handler: Arc<dyn BrokerHandler>,
    ) -> Result<Self, BrokerError> {
        let (runtime_dir, std_listener) = BrokerRuntimeDir::create_and_bind(&config.runtime_dir)
            .map_err(BrokerError::RuntimeDir)?;
        std_listener
            .set_nonblocking(true)
            .map_err(BrokerError::RuntimeInit)?;

        let (shutdown_tx, shutdown_rx) =
            std_unix::UnixStream::pair().map_err(BrokerError::RuntimeInit)?;
        shutdown_rx
            .set_nonblocking(true)
            .map_err(BrokerError::RuntimeInit)?;

        let runtime = RuntimeBuilder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(BrokerError::RuntimeInit)?;

        let shared = Arc::new(SharedServer {
            active_pgids,
            config,
            handler,
            dispatch: Mutex::new(DispatchState::default()),
            in_flight: AtomicUsize::new(0),
        });

        let socket_path = runtime_dir.socket_path().to_path_buf();
        let thread = thread::Builder::new()
            .name("kalita-broker".to_owned())
            .spawn(move || {
                runtime.block_on(run_broker_loop(std_listener, shutdown_rx, shared));
                runtime.shutdown_timeout(SHUTDOWN_GRACE_PERIOD);
            })
            .map_err(BrokerError::ThreadSpawn)?;

        Ok(Self {
            shutdown_tx: Some(shutdown_tx),
            thread: Some(thread),
            runtime_dir: Some(runtime_dir),
            socket_path,
        })
    }

    /// Return the bound `broker.sock` path (guaranteed `<= MAX_SUN_PATH_BYTES`).
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Gracefully stop the broker server, join its thread, and clean up the
    /// socket and runtime directory.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(mut tx) = self.shutdown_tx.take() {
            let _ = tx.write_all(b"q");
            drop(tx);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        // Drop the runtime directory only after the server thread has exited
        // and released the listening socket.
        let _ = self.runtime_dir.take();
    }
}

impl Drop for BrokerServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

enum AcceptEvent {
    Shutdown,
    Connection(io::Result<UnixStream>),
}

async fn run_broker_loop(
    std_listener: std_unix::UnixListener,
    shutdown_rx: std_unix::UnixStream,
    shared: Arc<SharedServer>,
) {
    let Ok(listener) = UnixListener::from_std(std_listener) else {
        return;
    };
    let Ok(shutdown_stream) = UnixStream::from_std(shutdown_rx) else {
        return;
    };

    let mut shutdown_fut = pin!(wait_for_shutdown(&shutdown_stream));
    loop {
        let event = poll_fn(|cx| {
            if shutdown_fut.as_mut().poll(cx).is_ready() {
                return Poll::Ready(AcceptEvent::Shutdown);
            }
            match listener.poll_accept(cx) {
                Poll::Ready(Ok((stream, _addr))) => {
                    Poll::Ready(AcceptEvent::Connection(Ok(stream)))
                }
                Poll::Ready(Err(err)) => Poll::Ready(AcceptEvent::Connection(Err(err))),
                Poll::Pending => Poll::Pending,
            }
        })
        .await;

        let stream = match event {
            AcceptEvent::Shutdown => break,
            AcceptEvent::Connection(Ok(stream)) => stream,
            AcceptEvent::Connection(Err(err)) => {
                if matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                ) {
                    continue;
                }
                // Back off briefly on persistent accept errors (e.g. EMFILE)
                // while keeping shutdown wakeup immediate.
                if wait_or_shutdown(&mut shutdown_fut, ACCEPT_ERROR_BACKOFF).await {
                    break;
                }
                continue;
            }
        };

        let Some(call_token) = authenticate_peer(&stream, &shared.active_pgids) else {
            drop(stream);
            continue;
        };

        let prev = shared.in_flight.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_CONCURRENT_CONNECTIONS {
            shared.in_flight.fetch_sub(1, Ordering::AcqRel);
            drop(stream);
            continue;
        }

        let guard = InFlightGuard {
            shared: Arc::clone(&shared),
        };
        tokio::spawn(async move {
            handle_connection(stream, call_token, Arc::clone(&guard.shared)).await;
            drop(guard);
        });
    }
}

async fn wait_or_shutdown(
    shutdown_fut: &mut std::pin::Pin<&mut impl Future<Output = ()>>,
    duration: Duration,
) -> bool {
    let mut timer = pin!(tokio::time::sleep(duration));
    poll_fn(|cx| {
        if shutdown_fut.as_mut().poll(cx).is_ready() {
            return Poll::Ready(true);
        }
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(false);
        }
        Poll::Pending
    })
    .await
}

async fn wait_for_shutdown(stream: &UnixStream) {
    let _ = stream.readable().await;
}

async fn handle_connection(stream: UnixStream, call_token: u64, shared: Arc<SharedServer>) {
    let io_timeout = shared.config.io_timeout;
    let response = match timeout(io_timeout, read_request_line(&stream)).await {
        Ok(Ok(line)) => spawn_blocking(move || shared.dispatch_request(call_token, &line))
            .await
            .unwrap_or_else(|_| BrokerResponse::Err(BrokerRpcError::internal("handler panicked"))),
        Ok(Err(ReadLineError::TooLarge)) => BrokerResponse::Err(BrokerRpcError::limit_exceeded(
            format!("broker request exceeds maximum size of {MAX_BROKER_MESSAGE_BYTES} bytes"),
        )),
        Ok(Err(ReadLineError::TruncatedEof)) => BrokerResponse::Err(
            BrokerRpcError::invalid_request("request missing trailing newline"),
        ),
        Ok(Err(ReadLineError::EmptyEof | ReadLineError::Io)) | Err(_) => return,
    };

    let wire = encode_response_line(&response);
    let _ = timeout(io_timeout, write_all_bytes(&stream, &wire)).await;
}

enum ReadLineError {
    EmptyEof,
    TruncatedEof,
    TooLarge,
    Io,
}

async fn read_request_line(stream: &UnixStream) -> Result<Vec<u8>, ReadLineError> {
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    loop {
        stream.readable().await.map_err(|_| ReadLineError::Io)?;
        match stream.try_read(&mut chunk) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err(ReadLineError::EmptyEof);
                }
                return Err(ReadLineError::TruncatedEof);
            }
            Ok(n) => {
                let data = &chunk[..n];
                if let Some(nl_pos) = data.iter().position(|&b| b == b'\n') {
                    let line_len = buf.len().saturating_add(nl_pos + 1);
                    if line_len > MAX_BROKER_MESSAGE_BYTES {
                        return Err(ReadLineError::TooLarge);
                    }
                    buf.extend_from_slice(&data[..=nl_pos]);
                    return Ok(buf);
                }
                if buf.len().saturating_add(n) >= MAX_BROKER_MESSAGE_BYTES {
                    return Err(ReadLineError::TooLarge);
                }
                buf.extend_from_slice(data);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return Err(ReadLineError::Io),
        }
    }
}

async fn write_all_bytes(stream: &UnixStream, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        stream.writable().await?;
        match stream.try_write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "broker failed to write response bytes",
                ));
            }
            Ok(n) => data = &data[n..],
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}
