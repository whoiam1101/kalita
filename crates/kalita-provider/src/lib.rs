/*!
 * Provider contracts (`Format`, `Decoder`, `Endpoint`, `Http`, `Failure`) and
 * shared HTTP/SSE `Model` transport for Kalita.
 */
pub mod contract;
pub(crate) mod http_util;
pub(crate) mod sse;
mod stream;
pub mod transport;

pub use contract::{Decoder, Endpoint, Failure, Format, Http, compute_cost};
pub use http_util::PREFLIGHT_BYTES_PER_TOKEN;
pub use sse::{DEFAULT_MAX_EVENT_BYTES, DEFAULT_MAX_LINE_BYTES};
pub use transport::{KeyResolver, Transport, TransportConfig, TransportError};
