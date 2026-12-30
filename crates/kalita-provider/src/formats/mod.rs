/*!
 * Model API format adapters (`AnthropicFormat`, `ResponsesFormat`, `ChatFormat`),
 * shared tool-call and error helpers, and cross-format `portable()` conversion.
 */
mod anthropic;
mod chat;
pub(crate) mod common;
pub(crate) mod portable;
mod responses;

use crate::contract::Format;
use std::sync::Arc;

pub use anthropic::AnthropicFormat;
pub use chat::ChatFormat;
pub use responses::ResponsesFormat;

/// Resolve a built-in [`Format`] adapter by its canonical name
/// (`"anthropic"`, `"responses"`, or `"chat"`).
#[must_use]
pub fn format_by_name(name: &str) -> Option<Arc<dyn Format>> {
    match name {
        "anthropic" => Some(Arc::new(AnthropicFormat)),
        "responses" => Some(Arc::new(ResponsesFormat)),
        "chat" => Some(Arc::new(ChatFormat)),
        _ => None,
    }
}
