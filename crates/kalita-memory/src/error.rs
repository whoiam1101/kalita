/*!
 * Error types for `kalita-memory` schema validation, sharded storage,
 * security checks, and graph queries.
 */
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
                "memory node '{id}' is {size} bytes, exceeding cap of {max_bytes} bytes"
            ),
            Self::InvalidInput(msg) => write!(f, "invalid memory input: {msg}"),
            Self::NotFound(target) => write!(f, "memory target not found: {target}"),
            Self::UnsupportedSchema {
                file,
                line,
                found,
                max,
            } => write!(
                f,
                "unsupported memory schema version {found} (max {max}) in {file} at line {line}"
            ),
            Self::CorruptShard { file, line, reason } => {
                write!(f, "corrupt memory file {file} at line {line}: {reason}")
            }
            Self::SecurityViolation(msg) => write!(f, "memory security violation: {msg}"),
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
