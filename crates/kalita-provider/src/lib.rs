/*!
 * Provider contracts (`Format`, `Decoder`, `Endpoint`, `Http`, `Failure`),
 * static system prompt and `bash` tool schema, API format adapters
 * (`AnthropicFormat`, `ResponsesFormat`, `ChatFormat`), and shared HTTP/SSE
 * `Model` transport for Kalita.
 */
pub mod contract;
pub mod formats;
pub(crate) mod http_util;
pub mod prompt;
pub(crate) mod sse;
mod stream;
pub mod transport;

pub use contract::{Decoder, Endpoint, Failure, Format, FormatWire, Http, compute_cost};
pub use formats::{AnthropicFormat, ChatFormat, ResponsesFormat, format_by_name};
pub use http_util::PREFLIGHT_BYTES_PER_TOKEN;
pub use prompt::{BASH_TOOL_NAME, DEFAULT_SYSTEM_PROMPT, bash_tool_schema};
pub use sse::{DEFAULT_MAX_EVENT_BYTES, DEFAULT_MAX_LINE_BYTES};
pub use transport::{KeyResolver, Transport, TransportConfig, TransportError};
