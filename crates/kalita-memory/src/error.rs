/*!
 * Error types for `kalita-memory` schema validation, sharded storage,
 * security checks, and graph queries.
 */
use kalita_core::sanitize::sanitize_single_line;
use std::{error::Error, fmt, io};

/// Errors returned by `kalita-memory` storage, validation, and query operations.
#[derive(Debug)]
pub enum MemoryError {
    /// A node exceeds its kind's serialized byte budget.
    NodeTooLarge {
        id: String,
        size: usize,
        max_bytes: usize,
    },
    /// Caller-supplied input failed validation (IDs, caps, self-loops, etc.).
    InvalidInput(String),
    /// Referenced node or file target does not exist in the graph.
    NotFound(String),
    /// An event shard or snapshot declared a schema version newer than supported.
    UnsupportedSchema {
        file: String,
        line: usize,
        found: u32,
        max: u32,
    },
    /// A complete line in a shard or snapshot failed framing, JSON, or schema checks.
    CorruptShard {
        file: String,
        line: usize,
        reason: String,
    },
    /// A filesystem security check failed (symlink, non-regular file, invalid name).
    SecurityViolation(String),
    /// Underlying filesystem or I/O failure.
    Io(io::Error),
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NodeTooLarge {
                id,
                size,
                max_bytes,
            } => write!(
                f,
                "memory node '{}' is {size} bytes, exceeding cap of {max_bytes} bytes",
                sanitize_single_line(id)
            ),
            Self::InvalidInput(msg) => {
                write!(f, "invalid memory input: {}", sanitize_single_line(msg))
            }
            Self::NotFound(target) => {
                write!(
                    f,
                    "memory target not found: {}",
                    sanitize_single_line(target)
                )
            }
            Self::UnsupportedSchema {
                file,
                line,
                found,
                max,
            } => write!(
                f,
                "unsupported memory schema version {found} (max {max}) in {} at line {line}",
                sanitize_single_line(file)
            ),
            Self::CorruptShard { file, line, reason } => write!(
                f,
                "corrupt memory file {} at line {line}: {}",
                sanitize_single_line(file),
                sanitize_single_line(reason)
            ),
            Self::SecurityViolation(msg) => {
                write!(
                    f,
                    "memory security violation: {}",
                    sanitize_single_line(msg)
                )
            }
            Self::Io(err) => write!(f, "memory I/O error: {err}"),
        }
    }
}

impl Error for MemoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for MemoryError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
