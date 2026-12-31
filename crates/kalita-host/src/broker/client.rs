/*!
 * Blocking Unix-socket client for talking to [`BrokerServer`](super::BrokerServer)
 * from short-lived child helper CLIs such as `kalita-mem`, enforcing a single
 * end-to-end I/O deadline and the 64 KiB NDJSON message cap.
 */
use crate::broker::protocol::{
    BrokerRequest, BrokerResponse, BrokerRpcError, DEFAULT_BROKER_IO_TIMEOUT, EncodeLimitError,
    MAX_BROKER_MESSAGE_BYTES, decode_response_line, encode_request_line,
};
use kalita_core::sanitize::sanitize_single_line;
use std::{
    error::Error,
    fmt,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

const CLIENT_READ_CHUNK_BYTES: usize = 4096;

/// Errors returned by [`BrokerClient::call`] and [`BrokerClient::call_with_timeout`].
#[derive(Debug)]
pub enum BrokerClientError {
    /// Serialized request exceeded [`MAX_BROKER_MESSAGE_BYTES`].
    RequestTooLarge { max: usize, actual: usize },
    /// Server response exceeded [`MAX_BROKER_MESSAGE_BYTES`].
    ResponseTooLarge { max: usize },
    /// Broker closed the connection without returning a response (for example,
    /// after rejecting peer UID/PGID authentication).
    ConnectionClosed,
    /// Response frame could not be decoded as a valid NDJSON [`BrokerResponse`].
    InvalidResponse(String),
    /// Broker accepted the request and returned a structured RPC error.
    Rpc(BrokerRpcError),
    /// Underlying Unix-socket or timeout I/O error.
    Io(io::Error),
}

impl fmt::Display for BrokerClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequestTooLarge { max, actual } => write!(
                f,
                "broker request exceeds maximum size of {max} bytes ({actual} bytes)"
            ),
            Self::ResponseTooLarge { max } => {
                write!(f, "broker response exceeds maximum size of {max} bytes")
            }
            Self::ConnectionClosed => write!(f, "broker closed connection without response"),
            Self::InvalidResponse(msg) => {
                write!(f, "invalid broker response: {}", sanitize_single_line(msg))
            }
            Self::Rpc(err) => write!(f, "broker RPC error: {err}"),
            Self::Io(err) => write!(f, "broker socket I/O error: {err}"),
        }
    }
}

impl Error for BrokerClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Rpc(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::RequestTooLarge { .. }
            | Self::ResponseTooLarge { .. }
            | Self::ConnectionClosed
            | Self::InvalidResponse(_) => None,
        }
    }
}

/// Blocking Unix-socket RPC client for [`BrokerServer`](super::BrokerServer).
pub struct BrokerClient;

impl BrokerClient {
    /// Send one RPC request to `socket_path` using [`DEFAULT_BROKER_IO_TIMEOUT`].
    pub fn call(
        socket_path: &Path,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, BrokerClientError> {
        Self::call_with_timeout(socket_path, method, params, DEFAULT_BROKER_IO_TIMEOUT)
    }

    /// Send one RPC request to `socket_path` with a single total deadline
    /// enforced across writing the request and reading the response.
    pub fn call_with_timeout(
        socket_path: &Path,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, BrokerClientError> {
        let req = BrokerRequest {
            method: method.to_owned(),
            params,
        };
        let wire = encode_request_line(&req).map_err(|err| match err {
            EncodeLimitError::TooLarge { actual } => BrokerClientError::RequestTooLarge {
                max: MAX_BROKER_MESSAGE_BYTES,
                actual,
            },
            EncodeLimitError::Serialize(msg) => {
                BrokerClientError::Io(io::Error::new(io::ErrorKind::InvalidInput, msg))
            }
        })?;

        let deadline = Instant::now().checked_add(timeout);
        let mut stream = connect_retry_intr(socket_path).map_err(BrokerClientError::Io)?;

        // Tolerate BrokenPipe/ConnectionReset while writing: the broker may
        // have already queued a structured error frame (e.g. `limit_exceeded`)
        // or closed the socket on auth failure; reading next surfaces that
        // frame or maps EOF to `ConnectionClosed`.
        match write_all_with_deadline(&mut stream, &wire, deadline) {
            Ok(()) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) => {}
            Err(err) => return Err(BrokerClientError::Io(err)),
        }

        let line = read_response_line(&mut stream, deadline)?;
        match decode_response_line(&line).map_err(BrokerClientError::InvalidResponse)? {
            BrokerResponse::Ok { result } => Ok(result),
            BrokerResponse::Err(err) => Err(BrokerClientError::Rpc(err)),
        }
    }
}

fn connect_retry_intr(socket_path: &Path) -> io::Result<UnixStream> {
    loop {
        match UnixStream::connect(socket_path) {
            Ok(stream) => return Ok(stream),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

fn remaining_timeout(deadline: Option<Instant>) -> io::Result<Option<Duration>> {
    let Some(dl) = deadline else {
        return Ok(None);
    };
    let remaining = dl.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "broker I/O deadline exceeded",
        ));
    }
    Ok(Some(remaining))
}

fn write_all_with_deadline(
    stream: &mut UnixStream,
    mut data: &[u8],
    deadline: Option<Instant>,
) -> io::Result<()> {
    while !data.is_empty() {
        let rem = remaining_timeout(deadline)?;
        stream.set_write_timeout(rem)?;
        match stream.write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "broker client failed to write request bytes",
                ));
            }
            Ok(n) => data = &data[n..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "broker write timed out",
                ));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn read_response_line(
    stream: &mut UnixStream,
    deadline: Option<Instant>,
) -> Result<Vec<u8>, BrokerClientError> {
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; CLIENT_READ_CHUNK_BYTES];
    loop {
        let rem = remaining_timeout(deadline).map_err(BrokerClientError::Io)?;
        stream
            .set_read_timeout(rem)
            .map_err(BrokerClientError::Io)?;
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buf.is_empty() {
                    return Err(BrokerClientError::ConnectionClosed);
                }
                return Err(BrokerClientError::InvalidResponse(
                    "response closed before trailing newline".to_owned(),
                ));
            }
            Ok(n) => {
                let data = &chunk[..n];
                if let Some(nl_pos) = data.iter().position(|&b| b == b'\n') {
                    let line_len = buf.len().saturating_add(nl_pos + 1);
                    if line_len > MAX_BROKER_MESSAGE_BYTES {
                        return Err(BrokerClientError::ResponseTooLarge {
                            max: MAX_BROKER_MESSAGE_BYTES,
                        });
                    }
                    buf.extend_from_slice(&data[..=nl_pos]);
                    return Ok(buf);
                }
                if buf.len().saturating_add(n) >= MAX_BROKER_MESSAGE_BYTES {
                    return Err(BrokerClientError::ResponseTooLarge {
                        max: MAX_BROKER_MESSAGE_BYTES,
                    });
                }
                buf.extend_from_slice(data);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                return Err(BrokerClientError::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "broker read timed out",
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset && buf.is_empty() => {
                return Err(BrokerClientError::ConnectionClosed);
            }
            Err(err) => return Err(BrokerClientError::Io(err)),
        }
    }
}
