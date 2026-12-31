/*!
 * Crash-safe bounded JSONL parser and validator for event shards and
 * `snapshot.jsonl`, enforcing schema versions and line byte caps.
 */
use crate::{
    error::MemoryError,
    schema::{
        EventLine, MAX_EVENT_LINE_BYTES, MEMORY_SCHEMA_VERSION, MemoryEvent, validate_edge,
        validate_node,
    },
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
};

/// Result of reading a JSONL shard or snapshot file with bounded line checks.
pub(crate) struct ParsedJsonl {
    pub(crate) events: Vec<MemoryEvent>,
    pub(crate) valid_end: u64,
    pub(crate) truncated_tail: bool,
    pub(crate) content_sha256: [u8; 32],
}

/// Parse bounded JSONL lines from `file`, optionally dropping an incomplete trailing line.
pub(crate) fn read_jsonl_events(
    file: &File,
    file_label: &str,
    allow_torn_tail: bool,
) -> Result<ParsedJsonl, MemoryError> {
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();
    let mut events = Vec::new();
    let mut hasher = Sha256::new();
    let mut line_no: usize = 0;
    let mut valid_end: u64 = 0;
    let mut truncated_tail = false;

    loop {
        line_buf.clear();
        let cap = (MAX_EVENT_LINE_BYTES as u64).saturating_add(1);
        let read = (&mut reader).take(cap).read_until(b'\n', &mut line_buf)?;
        if read == 0 {
            break;
        }
        line_no += 1;

        if line_buf.len() > MAX_EVENT_LINE_BYTES {
            return Err(MemoryError::CorruptShard {
                file: file_label.to_owned(),
                line: line_no,
                reason: format!("line exceeds maximum size of {MAX_EVENT_LINE_BYTES} bytes"),
            });
        }

        if !line_buf.ends_with(b"\n") {
            if allow_torn_tail {
                truncated_tail = true;
                break;
            }
            return Err(MemoryError::CorruptShard {
                file: file_label.to_owned(),
                line: line_no,
                reason: "unterminated trailing line in snapshot".to_owned(),
            });
        }

        let trimmed = trim_line_end(&line_buf);
        let text = std::str::from_utf8(trimmed).map_err(|err| MemoryError::CorruptShard {
            file: file_label.to_owned(),
            line: line_no,
            reason: format!("invalid UTF-8: {err}"),
        })?;

        let event = parse_and_validate_line(text, file_label, line_no)?;
        hasher.update(&line_buf);
        valid_end += line_buf.len() as u64;
        events.push(event);
    }

    let content_sha256: [u8; 32] = hasher.finalize().into();
    Ok(ParsedJsonl {
        events,
        valid_end,
        truncated_tail,
        content_sha256,
    })
}

fn trim_line_end(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    if end > 0 && line[end - 1] == b'\n' {
        end -= 1;
    }
    if end > 0 && line[end - 1] == b'\r' {
        end -= 1;
    }
    &line[..end]
}

fn parse_and_validate_line(
    text: &str,
    file_label: &str,
    line_no: usize,
) -> Result<MemoryEvent, MemoryError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|err| MemoryError::CorruptShard {
            file: file_label.to_owned(),
            line: line_no,
            reason: format!("invalid JSON: {err}"),
        })?;

    let Some(schema_val) = value.get("schema").and_then(serde_json::Value::as_u64) else {
        return Err(MemoryError::CorruptShard {
            file: file_label.to_owned(),
            line: line_no,
            reason: "missing or invalid integer 'schema' field".to_owned(),
        });
    };

    let found = u32::try_from(schema_val).unwrap_or(u32::MAX);
    if found == 0 || found > MEMORY_SCHEMA_VERSION {
        return Err(MemoryError::UnsupportedSchema {
            file: file_label.to_owned(),
            line: line_no,
            found,
            max: MEMORY_SCHEMA_VERSION,
        });
    }

    let parsed: EventLine =
        serde_json::from_value(value).map_err(|err| MemoryError::CorruptShard {
            file: file_label.to_owned(),
            line: line_no,
            reason: format!("invalid event payload: {err}"),
        })?;

    validate_event(&parsed.event, file_label, line_no)?;
    Ok(parsed.event)
}

fn validate_event(
    event: &MemoryEvent,
    file_label: &str,
    line_no: usize,
) -> Result<(), MemoryError> {
    let map_err = |err: MemoryError| match err {
        MemoryError::NodeTooLarge { .. } => err,
        other => MemoryError::CorruptShard {
            file: file_label.to_owned(),
            line: line_no,
            reason: other.to_string(),
        },
    };
    match event {
        MemoryEvent::UpsertNode { node } => validate_node(node).map_err(map_err)?,
        MemoryEvent::AddEdge { edge } => validate_edge(edge).map_err(map_err)?,
        MemoryEvent::Batch { nodes, edges } => {
            for node in nodes {
                validate_node(node).map_err(map_err)?;
            }
            for edge in edges {
                validate_edge(edge).map_err(map_err)?;
            }
        }
    }
    Ok(())
}
