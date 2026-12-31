/*!
 * Single-line NDJSON wire protocol, message-size bounds, and typed RPC error
 * helpers shared by [`BrokerServer`](super::BrokerServer) and
 * [`BrokerClient`](super::BrokerClient).
 */
use kalita_core::sanitize::sanitize_single_line;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{error::Error, fmt, time::Duration};

/// Maximum wire size (in bytes, including trailing newline) of a single broker
/// request or response line (64 KiB).
pub const MAX_BROKER_MESSAGE_BYTES: usize = 64 * 1024;

/// Default per-connection I/O timeout applied to broker socket reads and writes.
pub const DEFAULT_BROKER_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Single authenticated RPC request serialized as one NDJSON line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerRequest {
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// Structured RPC error returned in `{"ok":false,"code":"...","error":"..."}\n`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerRpcError {
    pub code: String,
    pub message: String,
}

impl BrokerRpcError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    #[must_use]
    pub fn read_only(message: impl Into<String>) -> Self {
        Self::new("read_only", message)
    }

    #[must_use]
    pub fn quota_exceeded(message: impl Into<String>) -> Self {
        Self::new("quota_exceeded", message)
    }

    #[must_use]
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message)
    }

    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }

    #[must_use]
    pub fn limit_exceeded(message: impl Into<String>) -> Self {
        Self::new("limit_exceeded", message)
    }

    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
}

impl fmt::Display for BrokerRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}",
            sanitize_single_line(&self.code),
            sanitize_single_line(&self.message)
        )
    }
}

impl Error for BrokerRpcError {}

/// Single RPC response serialized as `{"ok":true,"result":...}\n` or
/// `{"ok":false,"code":"...","error":"..."}\n`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrokerResponse {
    Ok { result: serde_json::Value },
    Err(BrokerRpcError),
}

#[derive(Serialize)]
struct OkWire<'a> {
    ok: bool,
    result: &'a serde_json::Value,
}

#[derive(Serialize)]
struct ErrWire<'a> {
    ok: bool,
    code: &'a str,
    error: &'a str,
}

impl Serialize for BrokerResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Ok { result } => OkWire { ok: true, result }.serialize(serializer),
            Self::Err(err) => ErrWire {
                ok: false,
                code: &err.code,
                error: &err.message,
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for BrokerResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let Some(serde_json::Value::Bool(ok)) = map.remove("ok") else {
            return Err(de::Error::missing_field("ok"));
        };
        if ok {
            let result = map
                .remove("result")
                .ok_or_else(|| de::Error::missing_field("result"))?;
            Ok(Self::Ok { result })
        } else {
            let code = match map.remove("code") {
                Some(serde_json::Value::String(s)) => s,
                Some(_) => return Err(de::Error::custom("field 'code' must be a string")),
                None => return Err(de::Error::missing_field("code")),
            };
            let message = match map.remove("error") {
                Some(serde_json::Value::String(s)) => s,
                Some(_) => return Err(de::Error::custom("field 'error' must be a string")),
                None => return Err(de::Error::missing_field("error")),
            };
            Ok(Self::Err(BrokerRpcError { code, message }))
        }
    }
}

pub(crate) fn encode_request_line(req: &BrokerRequest) -> Result<Vec<u8>, EncodeLimitError> {
    let mut bytes =
        serde_json::to_vec(req).map_err(|err| EncodeLimitError::Serialize(err.to_string()))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_BROKER_MESSAGE_BYTES {
        return Err(EncodeLimitError::TooLarge {
            actual: bytes.len(),
        });
    }
    Ok(bytes)
}

pub(crate) enum EncodeLimitError {
    TooLarge { actual: usize },
    Serialize(String),
}

pub(crate) fn decode_request_line(line: &[u8]) -> Result<BrokerRequest, BrokerRpcError> {
    let body = line.strip_suffix(b"\n").unwrap_or(line);
    if body.contains(&b'\n') {
        return Err(BrokerRpcError::invalid_request(
            "request must be a single NDJSON line",
        ));
    }
    let req: BrokerRequest = serde_json::from_slice(body)
        .map_err(|err| BrokerRpcError::invalid_request(format!("malformed request JSON: {err}")))?;
    if req.method.is_empty() || req.method.chars().any(char::is_control) {
        return Err(BrokerRpcError::invalid_request(
            "request method must be non-empty without control characters",
        ));
    }
    Ok(req)
}

/// Serialize `resp` as a single NDJSON line guaranteed to stay within
/// [`MAX_BROKER_MESSAGE_BYTES`]. Oversized responses are replaced with a compact
/// `limit_exceeded` error frame.
pub(crate) fn encode_response_line(resp: &BrokerResponse) -> Vec<u8> {
    if let Ok(mut bytes) = serde_json::to_vec(resp) {
        bytes.push(b'\n');
        if bytes.len() <= MAX_BROKER_MESSAGE_BYTES {
            return bytes;
        }
    }
    // Static fallback frame guaranteed well under `MAX_BROKER_MESSAGE_BYTES`.
    let fallback = BrokerResponse::Err(BrokerRpcError::limit_exceeded(format!(
        "broker response exceeds maximum size of {MAX_BROKER_MESSAGE_BYTES} bytes"
    )));
    serde_json::to_vec(&fallback).map_or_else(
        |_| {
            b"{\"ok\":false,\"code\":\"limit_exceeded\",\"error\":\"response too large\"}\n"
                .to_vec()
        },
        |mut bytes| {
            bytes.push(b'\n');
            bytes
        },
    )
}

pub(crate) fn decode_response_line(line: &[u8]) -> Result<BrokerResponse, String> {
    let Some(body) = line.strip_suffix(b"\n") else {
        return Err("response line missing trailing newline".to_owned());
    };
    if body.contains(&b'\n') {
        return Err("response contained embedded newline".to_owned());
    }
    serde_json::from_slice(body).map_err(|err| format!("malformed response JSON: {err}"))
}
