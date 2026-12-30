/*!
 * Pure WHATWG Server-Sent Events (`text/event-stream`) incremental parser with
 * bounded line and event buffers, split-chunk UTF-8/CRLF handling, and
 * WHATWG §9.2.6 EOF discard semantics.
 */
use std::{error::Error, fmt};

/// Default upper bound for a single SSE line before rejecting the stream (16 MiB).
pub const DEFAULT_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Default upper bound for the accumulated `data` payload of one SSE event (16 MiB).
pub const DEFAULT_MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Bounded-buffer violation raised by [`SseParser`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SseError {
    LineTooLarge { max_bytes: usize },
    EventTooLarge { max_bytes: usize },
}

impl fmt::Display for SseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineTooLarge { max_bytes } => {
                write!(f, "SSE line exceeded maximum size of {max_bytes} bytes")
            }
            Self::EventTooLarge { max_bytes } => {
                write!(f, "SSE event exceeded maximum size of {max_bytes} bytes")
            }
        }
    }
}

impl Error for SseError {}

/// Combined error returned while feeding bytes to [`SseParser`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SseFeedError<E> {
    /// Stream violated a parser safety cap.
    Sse(SseError),
    /// Event callback rejected the dispatched event.
    Callback(E),
}

/// Incremental WHATWG `text/event-stream` state machine.
///
/// Raw bytes are buffered per line until `\r` or `\n` (both ASCII `< 0x80`), so
/// multi-byte UTF-8 sequences split across arbitrary TCP chunks decode intact.
#[derive(Debug)]
pub(crate) struct SseParser {
    max_line_bytes: usize,
    max_event_bytes: usize,
    line_buf: Vec<u8>,
    event_type: Option<String>,
    data_buf: String,
    has_data: bool,
    pending_cr: bool,
    bom_checked: bool,
    bom_buf: [u8; 3],
    bom_len: usize,
}

impl SseParser {
    /// Create a parser with explicit line and event byte caps.
    #[must_use]
    pub(crate) fn with_limits(max_line_bytes: usize, max_event_bytes: usize) -> Self {
        Self {
            max_line_bytes,
            max_event_bytes,
            line_buf: Vec::new(),
            event_type: None,
            data_buf: String::new(),
            has_data: false,
            pending_cr: false,
            bom_checked: false,
            bom_buf: [0; 3],
            bom_len: 0,
        }
    }

    /// Feed a chunk of raw bytes into the parser, invoking `on_event` for each
    /// complete SSE event terminated by a blank line.
    pub(crate) fn feed<E, F>(
        &mut self,
        chunk: &[u8],
        on_event: &mut F,
    ) -> Result<(), SseFeedError<E>>
    where
        F: FnMut(Option<&str>, &str) -> Result<(), E>,
    {
        let mut idx = 0;
        if !self.bom_checked {
            while idx < chunk.len() && self.bom_len < UTF8_BOM.len() {
                let byte = chunk[idx];
                if byte == UTF8_BOM[self.bom_len] {
                    self.bom_buf[self.bom_len] = byte;
                    self.bom_len += 1;
                    idx += 1;
                    if self.bom_len == UTF8_BOM.len() {
                        // Complete leading UTF-8 BOM: strip per WHATWG SSE spec.
                        self.bom_checked = true;
                        self.bom_len = 0;
                        break;
                    }
                } else {
                    self.bom_checked = true;
                    let prefix_len = self.bom_len;
                    let prefix = self.bom_buf;
                    self.bom_len = 0;
                    self.feed_bytes(&prefix[..prefix_len], on_event)?;
                    break;
                }
            }
        }
        self.feed_bytes(&chunk[idx..], on_event)
    }

    /// Discard any unterminated line or pending event at EOF per WHATWG HTML §9.2.6.
    ///
    /// Events without a terminating blank line are never dispatched so truncated
    /// streams surface cleanly through `Decoder::finish()`.
    pub(crate) fn finish(&mut self) {
        self.bom_checked = true;
        self.bom_len = 0;
        self.pending_cr = false;
        self.line_buf.clear();
        self.event_type = None;
        self.data_buf.clear();
        self.has_data = false;
    }

    fn feed_bytes<E, F>(&mut self, bytes: &[u8], on_event: &mut F) -> Result<(), SseFeedError<E>>
    where
        F: FnMut(Option<&str>, &str) -> Result<(), E>,
    {
        for &byte in bytes {
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.pending_cr = true;
                    self.process_line(on_event)?;
                }
                b'\n' => {
                    self.process_line(on_event)?;
                }
                other => {
                    if self.line_buf.len() >= self.max_line_bytes {
                        return Err(SseFeedError::Sse(SseError::LineTooLarge {
                            max_bytes: self.max_line_bytes,
                        }));
                    }
                    self.line_buf.push(other);
                }
            }
        }
        Ok(())
    }

    fn process_line<E, F>(&mut self, on_event: &mut F) -> Result<(), SseFeedError<E>>
    where
        F: FnMut(Option<&str>, &str) -> Result<(), E>,
    {
        if self.line_buf.is_empty() {
            return self.dispatch_event(on_event);
        }

        let line = String::from_utf8_lossy(&self.line_buf);
        let result = parse_field(
            &line,
            self.max_event_bytes,
            &mut self.event_type,
            &mut self.data_buf,
            &mut self.has_data,
        );
        self.line_buf.clear();
        result.map_err(SseFeedError::Sse)
    }

    fn dispatch_event<E, F>(&mut self, on_event: &mut F) -> Result<(), SseFeedError<E>>
    where
        F: FnMut(Option<&str>, &str) -> Result<(), E>,
    {
        if !self.has_data {
            self.event_type = None;
            return Ok(());
        }
        let event_type = self.event_type.take();
        let res = on_event(event_type.as_deref(), &self.data_buf);
        self.data_buf.clear();
        self.has_data = false;
        res.map_err(SseFeedError::Callback)
    }
}

fn parse_field(
    line: &str,
    max_event_bytes: usize,
    event_type: &mut Option<String>,
    data_buf: &mut String,
    has_data: &mut bool,
) -> Result<(), SseError> {
    if line.starts_with(':') {
        return Ok(());
    }
    let (field, value) = match line.split_once(':') {
        Some((name, raw_val)) => (name, raw_val.strip_prefix(' ').unwrap_or(raw_val)),
        None => (line, ""),
    };

    match field {
        "event" => {
            if value.is_empty() {
                *event_type = None;
            } else {
                *event_type = Some(value.to_owned());
            }
        }
        "data" => {
            let extra = usize::from(*has_data) + value.len();
            if data_buf.len().saturating_add(extra) > max_event_bytes {
                return Err(SseError::EventTooLarge {
                    max_bytes: max_event_bytes,
                });
            }
            if *has_data {
                data_buf.push('\n');
            }
            data_buf.push_str(value);
            *has_data = true;
        }
        // Per WHATWG SSE, `id`, `retry`, and unknown fields are ignored here.
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests;
